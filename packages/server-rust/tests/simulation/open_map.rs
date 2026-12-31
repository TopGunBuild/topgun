//! A client that opens a map while others write to it ends with the stored
//! records, under a partition of the other nodes and after its node was killed
//! and started again (TG-SYNC-006).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use tokio::sync::mpsc;
use topgun_core::messages::base::ClientOp;
use topgun_core::messages::sync::ClientOpMessage;
use topgun_core::messages::{
    MerkleReqBucketMessage, MerkleReqBucketPayload, Message, ORMapMerkleReqBucket,
    ORMapMerkleReqBucketPayload, ORMapSyncInit, ServerEventPayload, ServerEventType,
    SyncInitMessage,
};
use topgun_core::types::Value;
use topgun_core::{LWWRecord, ORMapRecord, Timestamp};
use topgun_server::network::{ConnectionConfig, ConnectionId, ConnectionKind, OutboundMessage};
use topgun_server::service::domain::CrdtService;
use topgun_server::service::operation::{
    service_names, CallerOrigin, Operation, OperationContext, OperationResponse,
};
use topgun_server::sim::cluster::{SimCluster, SimNode};
use topgun_server::storage::record::RecordValue;
use tower::Service;

const ITERATIONS: usize = 24;
const SEEDED: usize = 20;
const WRITES: usize = 60;

#[derive(Clone, Copy, Debug)]
enum Kind {
    Lww,
    Or,
}

fn stamp(node_id: &str) -> Timestamp {
    Timestamp {
        millis: 0,
        counter: 0,
        node_id: node_id.to_string(),
    }
}

/// Every record of a map by key: an LWW key's one value, an OR key's live values
/// by tag.
type Records = BTreeMap<String, BTreeMap<String, i64>>;

/// The one entry of an LWW key.
const LWW_TAG: &str = "";

fn or_tag(key: &str, n: i64) -> String {
    format!("{n}:0:{key}")
}

/// A trusted write: `Some(n)` puts `n` (an OR add under a tag of `n`), `None`
/// removes the key, on an OR-Map the value `removed` of it.
async fn apply(crdt: &Arc<CrdtService>, kind: Kind, map: &str, key: &str, value: Write) {
    let mut ctx = OperationContext::new(0, service_names::CRDT, stamp(""), 5000);
    ctx.partition_id = Some(topgun_core::hash_to_partition(key));
    ctx.caller_origin = CallerOrigin::System;
    let mut op = ClientOp {
        map_name: map.to_string(),
        key: key.to_string(),
        ..ClientOp::default()
    };
    match (kind, value) {
        (Kind::Lww, Write::Put(n)) => {
            op.record = Some(Some(LWWRecord {
                value: Some(rmpv::Value::from(n)),
                timestamp: stamp("writer"),
                ttl_ms: None,
            }));
        }
        (Kind::Lww, Write::Remove(_)) => op.record = Some(None),
        (Kind::Or, Write::Put(n)) => {
            op.or_record = Some(Some(ORMapRecord {
                value: rmpv::Value::from(n),
                timestamp: stamp("writer"),
                tag: or_tag(key, n),
                ttl_ms: None,
            }));
        }
        (Kind::Or, Write::Remove(n)) => op.or_tag = Some(Some(or_tag(key, n))),
    }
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

#[derive(Clone, Copy)]
enum Write {
    Put(i64),
    /// Removes the key; on an OR-Map this one of its values.
    Remove(i64),
}

/// Sends one sync request on `conn`; `None` for a path without a node.
async fn request(node: &mut SimNode, conn: ConnectionId, ask: Ask<'_>) -> Option<Message> {
    let mut ctx = OperationContext::new(0, service_names::SYNC, stamp(""), 5000);
    ctx.connection_id = Some(conn);
    let op = match ask {
        Ask::Init(Kind::Lww, map) => Operation::SyncInit {
            ctx,
            payload: SyncInitMessage {
                map_name: map.to_string(),
                last_sync_timestamp: None,
            },
        },
        Ask::Init(Kind::Or, map) => Operation::ORMapSyncInit {
            ctx,
            payload: ORMapSyncInit {
                map_name: map.to_string(),
                root_hash: 0,
                bucket_hashes: HashMap::new(),
                last_sync_timestamp: None,
                claimed_epoch: None,
            },
        },
        Ask::Bucket(Kind::Lww, map, path) => Operation::MerkleReqBucket {
            ctx,
            payload: MerkleReqBucketMessage {
                payload: MerkleReqBucketPayload {
                    map_name: map.to_string(),
                    path,
                },
            },
        },
        Ask::Bucket(Kind::Or, map, path) => Operation::ORMapMerkleReqBucket {
            ctx,
            payload: ORMapMerkleReqBucket {
                payload: ORMapMerkleReqBucketPayload {
                    map_name: map.to_string(),
                    path,
                },
            },
        },
    };
    match Service::call(&mut node.operation_router, op)
        .await
        .expect("sync request")
    {
        OperationResponse::Message(message) => Some(*message),
        OperationResponse::Empty => None,
        other => panic!("a sync message, got {other:?}"),
    }
}

enum Ask<'a> {
    Init(Kind, &'a str),
    Bucket(Kind, &'a str, String),
}

/// What a client that holds nothing has of a map.
#[derive(Default)]
struct ClientMap {
    records: BTreeMap<String, BTreeMap<String, (Timestamp, i64)>>,
    tombstones: BTreeSet<String>,
}

fn int(value: &rmpv::Value) -> i64 {
    value.as_i64().expect("an integer value")
}

impl ClientMap {
    fn put(&mut self, key: &str, tag: &str, at: Timestamp, n: i64) {
        if self.tombstones.contains(tag) {
            return;
        }
        let of_key = self.records.entry(key.to_string()).or_default();
        if of_key.get(tag).is_none_or(|(had, _)| *had < at) {
            of_key.insert(tag.to_string(), (at, n));
        }
    }

    fn remove(&mut self, key: &str, tag: &str) {
        if !tag.is_empty() {
            self.tombstones.insert(tag.to_string());
        }
        if let Some(of_key) = self.records.get_mut(key) {
            of_key.remove(tag);
            if of_key.is_empty() {
                self.records.remove(key);
            }
        }
    }

    /// Opens `map`: the sync init, then the whole walk below its root.
    async fn open(&mut self, node: &mut SimNode, conn: ConnectionId, kind: Kind, map: &str) {
        request(node, conn, Ask::Init(kind, map))
            .await
            .expect("a root");
        let mut paths = vec![String::new()];
        while let Some(path) = paths.pop() {
            let below =
                |buckets: HashMap<String, u32>| buckets.into_keys().map(|c| format!("{path}{c}"));
            match request(node, conn, Ask::Bucket(kind, map, path.clone())).await {
                None => {}
                Some(Message::SyncRespBuckets(m)) => paths.extend(below(m.payload.buckets)),
                Some(Message::ORMapSyncRespBuckets(m)) => paths.extend(below(m.payload.buckets)),
                Some(Message::SyncRespLeaf(m)) => {
                    for leaf in m.payload.records {
                        let value = leaf.record.value.as_ref().expect("a value");
                        self.put(&leaf.key, LWW_TAG, leaf.record.timestamp, int(value));
                    }
                }
                Some(Message::ORMapSyncRespLeaf(m)) => {
                    for entry in m.payload.entries {
                        for tag in &entry.tombstones {
                            self.remove(&entry.key, tag);
                        }
                        for r in entry.records {
                            self.put(&entry.key, &r.tag, r.timestamp, int(&r.value));
                        }
                    }
                }
                Some(other) => panic!("an answer of a walk, got {other:?}"),
            }
        }
    }

    fn event(&mut self, event: ServerEventPayload) {
        match (event.event_type, event.record, event.or_record) {
            (ServerEventType::PUT, Some(r), _) => {
                let n = int(r.value.as_ref().expect("a value"));
                self.put(&event.key, LWW_TAG, r.timestamp, n);
            }
            (ServerEventType::REMOVE, _, _) => self.remove(&event.key, LWW_TAG),
            (ServerEventType::OR_ADD, _, Some(r)) => {
                self.put(&event.key, &r.tag, r.timestamp, int(&r.value));
            }
            (ServerEventType::OR_REMOVE, _, _) => {
                self.remove(&event.key, &event.or_tag.expect("a tag"));
            }
            other => panic!("an event of a write, got {other:?}"),
        }
    }

    /// Applies the events of `map` waiting on `rx`.
    fn events(&mut self, rx: &mut mpsc::Receiver<OutboundMessage>, map: &str) {
        while let Ok(frame) = rx.try_recv() {
            let Some(bytes) = frame.payload() else { break };
            if let Message::ServerEvent { payload } = rmp_serde::from_slice(bytes).expect("decodes")
            {
                if payload.map_name == map {
                    self.event(payload);
                }
            }
        }
    }

    fn records(&self) -> Records {
        let of_key = |entries: &BTreeMap<String, (Timestamp, i64)>| {
            entries.iter().map(|(t, (_, n))| (t.clone(), *n)).collect()
        };
        let entries = self.records.iter();
        entries.map(|(k, e)| (k.clone(), of_key(e))).collect()
    }
}

/// The records node 0 stores of `map`.
async fn stored(cluster: &SimCluster, map: &str) -> Records {
    let mut records = Records::new();
    for key in (0..SEEDED + WRITES).map(|i| format!("k{i}")) {
        let of_key: BTreeMap<String, i64> = match cluster.read(0, map, &key).await.expect("read") {
            Some(RecordValue::Lww {
                value: Value::Int(n),
                ..
            }) => BTreeMap::from([(LWW_TAG.to_string(), n)]),
            Some(RecordValue::OrMap { records, .. }) => records
                .into_iter()
                .map(|r| match r.value {
                    Value::Int(n) => (r.tag, n),
                    other => panic!("an integer value, got {other:?}"),
                })
                .collect(),
            None => BTreeMap::new(),
            other => panic!("{key}: {other:?}"),
        };
        if !of_key.is_empty() {
            records.insert(key, of_key);
        }
    }
    records
}

fn small(n: usize) -> i64 {
    i64::try_from(n).expect("small")
}

/// New keys, updates and removes of the seeded keys, one third each.
fn writes(crdt: &Arc<CrdtService>, kind: Kind, map: &str) -> tokio::task::JoinHandle<()> {
    let (crdt, map) = (Arc::clone(crdt), map.to_string());
    tokio::spawn(async move {
        for w in 0..WRITES {
            let (key, write) = match w % 3 {
                0 => (SEEDED + w, Write::Put(small(1000 + w))),
                1 => (w % SEEDED, Write::Put(small(1000 + w))),
                _ => (w % SEEDED, Write::Remove(small(w % SEEDED))),
            };
            apply(&crdt, kind, &map, &format!("k{key}"), write).await;
            tokio::task::yield_now().await;
        }
    })
}

/// A client on node 0 opens a map while others write to it, with nodes 1 and 2
/// partitioned; what its walk and its events brought are the stored records. The
/// events are applied after the walk, so an answer read before a remove and
/// delivered after its event is not covered. Then node 0 is killed and started
/// again empty: the client opens the map anew and gets what is written there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_map_opened_under_writes_and_faults_ends_as_stored() {
    for kind in [Kind::Lww, Kind::Or] {
        let mut cluster = SimCluster::new(3, 42);
        cluster.start().expect("cluster starts");
        for iteration in 0..ITERATIONS {
            let map = format!("open-{iteration}");
            let crdt = Arc::clone(&cluster.nodes[0].crdt_service);
            for i in 0..SEEDED {
                apply(&crdt, kind, &map, &format!("k{i}"), Write::Put(small(i))).await;
            }
            let (handle, mut rx) = cluster.nodes[0]
                .connection_registry
                .register(ConnectionKind::Client, &ConnectionConfig::default());

            cluster.inject_partition(&[1], &[2]);
            let writer = writes(&crdt, kind, &map);
            for _ in 0..iteration {
                tokio::task::yield_now().await;
            }
            let mut client = ClientMap::default();
            client
                .open(&mut cluster.nodes[0], handle.id, kind, &map)
                .await;
            writer.await.expect("writer");
            cluster.heal_partition();
            crdt.query_registry().fence_lanes().await;
            client.events(&mut rx, &map);

            assert_eq!(
                client.records(),
                stored(&cluster, &map).await,
                "{kind:?}, iteration {iteration}"
            );
        }

        cluster.kill_node(0);
        cluster.restart_node(0).expect("node 0 starts again");
        let crdt = Arc::clone(&cluster.nodes[0].crdt_service);
        let (handle, mut rx) = cluster.nodes[0]
            .connection_registry
            .register(ConnectionKind::Client, &ConnectionConfig::default());
        let mut client = ClientMap::default();
        apply(&crdt, kind, "open-0", "k0", Write::Put(7)).await;
        client
            .open(&mut cluster.nodes[0], handle.id, kind, "open-0")
            .await;
        apply(&crdt, kind, "open-0", "k1", Write::Put(8)).await;
        crdt.query_registry().fence_lanes().await;
        client.events(&mut rx, "open-0");
        let records = client.records();
        assert_eq!(
            records.keys().collect::<Vec<_>>(),
            ["k0", "k1"],
            "{kind:?}: the restarted node's records"
        );
        assert_eq!(records, stored(&cluster, "open-0").await, "{kind:?}");
    }
}
