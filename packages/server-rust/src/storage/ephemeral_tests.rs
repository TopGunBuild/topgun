//! TG-EPH-008: an ephemeral map over a real RocksDB store, with the WAL and the
//! write-behind store stacked as in the binary, across a drained stop. And
//! TG-EPH-002 over the same stack: a start whose class list names a map with
//! durable state left by a node that had none.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use topgun_core::hlc::Timestamp;
use topgun_core::types::Value;

use crate::storage::datastores::engine_store::{
    KS_BACKUP, KS_MAP_BY_ID, KS_MAP_BY_NAME, KS_PARTITION_META, KS_PRIMARY, KS_RECORD_VERSION,
};
use crate::storage::datastores::kv_engine::KvEngine;
use crate::storage::datastores::rocks_engine::{OpenMode, RocksConfig, RocksKvEngine};
use crate::storage::datastores::{
    EngineMapDataStore, WalBootstrap, WriteBehindConfig, WriteBehindDataStore,
};
use crate::storage::ephemeral::{EphemeralConfig, StorageClassRefusal, StorageClassResolver};
use crate::storage::factory::RecordStoreFactory;
use crate::storage::impls::StorageConfig;
use crate::storage::key_writer::KeyWriteToken;
use crate::storage::map_data_store::{
    wal_partition, FlushCommit, MapDataStore, PutValue, StoreWrite, WriteSource,
};
use crate::storage::record::{OrMapEntry, RecordValue};
use crate::storage::record_store::CallerProvenance;
use crate::storage::tombstone_gauge::with_isolated_gauge;
use crate::storage::wal::segment::inspect;
use crate::storage::wal::{OrDelta, WalEntry, WalFsyncPolicy, WalOp, WalStorePayload};

const EPHEMERAL: &str = "presence";
const DURABLE: &str = "users";

fn value() -> RecordValue {
    RecordValue::Lww {
        value: Value::String("v".to_string()),
        timestamp: Timestamp {
            millis: 1_000_000,
            counter: 0,
            node_id: "n".to_string(),
        },
        ttl_ms: None,
    }
}

/// Opens the store under `root` as the binary does.
fn open_store(root: &Path) -> (Arc<RocksKvEngine>, Arc<dyn MapDataStore>) {
    let engine = Arc::new(
        RocksKvEngine::open(
            &root.join("engine.rocksdb"),
            OpenMode::CreateNew,
            &RocksConfig::production(64 * 1024 * 1024, -1),
        )
        .expect("engine open"),
    );
    let store = Arc::new(EngineMapDataStore::open(Arc::clone(&engine)).expect("store open"));
    (engine, store)
}

/// The WAL bootstrap of a start over `root` with the maps of `list` ephemeral.
async fn bootstrap(
    root: &Path,
    inner: &Arc<dyn MapDataStore>,
    list: Option<&str>,
) -> Result<WalBootstrap, Box<dyn std::error::Error>> {
    let classes = list.map_or_else(StorageClassResolver::default, |list| {
        StorageClassResolver::parse(list, false).expect("a valid list")
    });
    // The bootstrap seeds the tombstone gauge, which the process gauge
    // refuses once any other test in this process has added to it.
    let (bootstrap, _) = with_isolated_gauge(WalBootstrap::open_over_store(
        root.join("wal"),
        WalFsyncPolicy::PerOp,
        Arc::clone(inner),
        &classes,
    ))
    .await;
    bootstrap.map_err(Into::into)
}

/// Returns once nothing holds the engine, so the next start over its
/// directory is a restart.
async fn released(engine: Arc<RocksKvEngine>) {
    let engine = {
        let weak = Arc::downgrade(&engine);
        drop(engine);
        weak
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while engine.upgrade().is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "the engine was never released"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Every row of the record, registry, version and watermark keyspaces.
fn rows(engine: &RocksKvEngine) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut rows = BTreeMap::new();
    for keyspace in [
        KS_MAP_BY_NAME,
        KS_MAP_BY_ID,
        KS_PRIMARY,
        KS_BACKUP,
        KS_RECORD_VERSION,
        KS_PARTITION_META,
    ] {
        let page = engine
            .scan_prefix(&[keyspace], None, 10_000)
            .expect("a scan");
        assert_eq!(page.resume_after, None, "more rows than one page");
        rows.extend(page.entries);
    }
    rows
}

/// One process lifetime over the directories under `root`.
struct Node {
    factory: RecordStoreFactory,
    store: Arc<WriteBehindDataStore>,
    engine: Arc<RocksKvEngine>,
}

impl Node {
    /// Starts over `root` with the maps of `list` ephemeral, under `per_op`
    /// fsync and with no pass that drains a write before the stop.
    async fn start(root: &Path, list: Option<&str>) -> Self {
        let (engine, inner) = open_store(root);
        let bootstrap = bootstrap(root, &inner, list).await;
        let store = WriteBehindDataStore::new_with_wal(
            inner,
            WriteBehindConfig {
                write_delay_ms: 600_000,
                flush_interval_ms: 600_000,
                wal_dir: root.join("wal"),
                wal_fsync_policy: WalFsyncPolicy::PerOp,
                ..WriteBehindConfig::default()
            },
            Some(bootstrap.expect("WAL bootstrap")),
        );
        let mut factory =
            RecordStoreFactory::new(StorageConfig::default(), store.clone(), Vec::new());
        if let Some(list) = list {
            let classes = StorageClassResolver::parse(list, false).expect("a valid list");
            factory = factory.with_ephemeral(EphemeralConfig { classes }, Vec::new());
        }
        Self {
            factory,
            store,
            engine,
        }
    }

    async fn put(&self, map: &str) {
        let store = self.factory.get_or_create(map, 0);
        store
            .put(
                &KeyWriteToken::for_test(map, "k"),
                "k",
                value(),
                CallerProvenance::Client,
            )
            .await
            .expect("put");
    }

    async fn get(&self, map: &str) -> Option<RecordValue> {
        let store = self.factory.get_or_create(map, 0);
        store
            .get("k", true)
            .await
            .expect("get")
            .map(|record| record.value)
    }

    async fn drain(&self) {
        self.store.hard_flush().await.expect("drain");
        assert_eq!(self.store.pending_operation_count(), 0, "drained");
    }

    /// Drains, and returns once nothing holds the engine, so the next start
    /// over its directory is a restart.
    async fn stop(self) {
        self.drain().await;
        let Self {
            factory,
            store,
            engine,
        } = self;
        drop((factory, store));
        released(engine).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tg_eph_008_nothing_in_wal_or_store() {
    let root = tempfile::tempdir().expect("tempdir");
    let node = Node::start(root.path(), Some(EPHEMERAL)).await;
    node.put(EPHEMERAL).await;
    node.put(DURABLE).await;

    let frames = inspect::frames_on_disk(&root.path().join("wal")).expect("frames");
    let written: Vec<&str> = frames
        .iter()
        .map(|frame| frame.entry.map.as_str())
        .collect();
    assert_eq!(
        written,
        [DURABLE],
        "the maps of the frames before the drain"
    );

    node.drain().await;
    let maps = node.store.list_maps().await.expect("list_maps");
    assert_eq!(maps, [DURABLE], "the stored maps");
}

#[tokio::test(flavor = "multi_thread")]
async fn tg_eph_008_empty_after_restart() {
    let root = tempfile::tempdir().expect("tempdir");
    let node = Node::start(root.path(), Some(EPHEMERAL)).await;
    node.put(EPHEMERAL).await;
    node.put(DURABLE).await;
    assert_eq!(node.get(EPHEMERAL).await, Some(value()), "held in memory");
    node.stop().await;

    let node = Node::start(root.path(), Some(EPHEMERAL)).await;
    assert_eq!(node.get(DURABLE).await, Some(value()));
    assert_eq!(node.get(EPHEMERAL).await, None);
    assert!(node.factory.get_or_create(EPHEMERAL, 0).is_empty());
    node.stop().await;

    // The map is durable now, so a row or frame left under its name would show.
    let node = Node::start(root.path(), None).await;
    assert_eq!(node.get(DURABLE).await, Some(value()));
    assert_eq!(node.get(EPHEMERAL).await, None);
    node.stop().await;
}

/// An un-applied frame of the map that becomes ephemeral.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frame {
    Put,
    /// Of a map that was never stored, so nothing but this frame names it.
    Remove,
    OrDelta,
}

fn or_value() -> (RecordValue, OrMapEntry) {
    let entry = OrMapEntry {
        value: Value::String("v".to_string()),
        tag: "tag".to_string(),
        timestamp: Timestamp {
            millis: 1_000_000,
            counter: 0,
            node_id: "n".to_string(),
        },
        ttl_ms: None,
    };
    let value = RecordValue::OrMap {
        records: vec![entry.clone()],
        tombstones: Vec::new(),
    };
    (value, entry)
}

/// One lifetime that leaves one frame of `users` and `frame` of `presence`
/// un-applied. It runs on a runtime of its own, whose end is the only thing
/// that stops a flush task without a drain.
async fn leave_frames(root: &Path, users_key: &str, presence_key: &str, frame: Frame) {
    let (root, users_key) = (root.to_path_buf(), users_key.to_string());
    let presence_key = presence_key.to_string();
    let engine = std::thread::spawn(move || {
        let lifetime = tokio::runtime::Runtime::new().expect("a runtime");
        let engine = lifetime.block_on(async {
            let node = Node::start(&root, None).await;
            let (or, entry) = or_value();
            node.store
                .add(DURABLE, &users_key, &value(), 0)
                .await
                .expect("a durable write");
            match frame {
                Frame::Put => node.store.add(EPHEMERAL, &presence_key, &value(), 0).await,
                Frame::Remove => node.store.remove(EPHEMERAL, &presence_key, 0).await,
                Frame::OrDelta => {
                    node.store
                        .add_with_witness(
                            EPHEMERAL,
                            &presence_key,
                            WriteSource::Value(&or),
                            0,
                            Some(&OrDelta::Add { entry }),
                        )
                        .await
                }
            }
            .expect("a write of the map that becomes ephemeral");
            Arc::clone(&node.engine)
        });
        lifetime.shutdown_background();
        engine
    })
    .join()
    .expect("the lifetime");
    released(engine).await;
}

/// Two keys, the first of `first` and the second of `second`, in two WAL
/// partitions of that order.
fn keys_in_partition_order(first: &str, second: &str) -> (String, String) {
    let a = "k".to_string();
    let at = wal_partition(first, &a);
    let b = (0..10_000)
        .map(|i| format!("k{i}"))
        .find(|key| wal_partition(second, key) > at)
        .expect("a key in a later partition");
    (a, b)
}

#[tokio::test(flavor = "multi_thread")]
async fn tg_eph_002_refuses_wal_frame_before_replay() {
    for frame in [Frame::Put, Frame::Remove, Frame::OrDelta] {
        for durable_first in [true, false] {
            let arm = format!("{frame:?}, durable frame first: {durable_first}");
            let (users_key, presence_key) = if durable_first {
                keys_in_partition_order(DURABLE, EPHEMERAL)
            } else {
                let (presence, users) = keys_in_partition_order(EPHEMERAL, DURABLE);
                (users, presence)
            };

            let root = tempfile::tempdir().expect("tempdir");
            leave_frames(root.path(), &users_key, &presence_key, frame).await;

            let frames = inspect::frames_on_disk(&root.path().join("wal")).expect("frames");
            // Named by what it is not: the delta variant may be named only in its home
            // (TG-OR-003), and no write path produces the test-only `WalOp` variant.
            let is_delta = frames
                .iter()
                .any(|frame| !matches!(frame.entry.op, WalOp::Store { .. } | WalOp::Remove));
            assert_eq!(
                (frames.len(), is_delta),
                (2, frame == Frame::OrDelta),
                "{arm}"
            );

            let (engine, inner) = open_store(root.path());
            let before = rows(&engine);
            assert!(
                !before.keys().any(|key| key[0] == KS_PRIMARY),
                "{arm}: nothing is stored before the start"
            );
            let Err(error) = bootstrap(root.path(), &inner, Some("presence,cursors")).await else {
                panic!("{arm}: the start is accepted");
            };
            assert_eq!(
                error
                    .source()
                    .and_then(|source| source.downcast_ref::<StorageClassRefusal>()),
                Some(&StorageClassRefusal::WalFrame {
                    map: EPHEMERAL.to_string(),
                    pattern: EPHEMERAL.to_string(),
                }),
                "{arm}: {error}"
            );
            assert_eq!(rows(&engine), before, "{arm}: the rows after the refusal");
            drop((inner, error));
            released(engine).await;

            let node = Node::start(root.path(), None).await;
            let load = |map, key| node.store.load(map, key);
            assert_eq!(
                load(DURABLE, &users_key).await.expect("load"),
                Some(value()),
                "{arm}"
            );
            assert_eq!(
                load(EPHEMERAL, &presence_key).await.expect("load"),
                match frame {
                    Frame::Put => Some(value()),
                    Frame::Remove => None,
                    Frame::OrDelta => Some(or_value().0),
                },
                "{arm}"
            );
            node.stop().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tg_eph_002_a_covered_frame_is_not_refused() {
    let root = tempfile::tempdir().expect("tempdir");
    let wal_dir = root.path().join("wal");
    let (users_key, presence_key) = keys_in_partition_order(DURABLE, EPHEMERAL);
    let (engine, inner) = open_store(root.path());
    let wal = bootstrap(root.path(), &inner, None)
        .await
        .expect("a first start")
        .wal;
    // The users frame stays un-applied: it keeps the one segment on disk when
    // the next open collects what the watermarks cover.
    for (map, key, sequence) in [(EPHEMERAL, &presence_key, 1), (DURABLE, &users_key, 2)] {
        let entry = WalEntry {
            map: map.to_string(),
            key: key.clone(),
            op: WalOp::Store {
                value: WalStorePayload::Record(value()),
            },
            timestamp: None,
            sequence,
        };
        wal.append(wal_partition(map, key), &entry)
            .await
            .expect("append");
    }
    inner
        .commit(&FlushCommit {
            writes: vec![StoreWrite::Put {
                map: EPHEMERAL,
                key: &presence_key,
                value: PutValue::Value(&value()),
                store_time: 0,
                seq: 1,
            }],
            applied: vec![(wal_partition(EPHEMERAL, &presence_key), 1)],
        })
        .await
        .expect("the presence frame is applied");
    drop((wal, inner));
    released(engine).await;

    let (engine, inner) = open_store(root.path());
    let on_disk: Vec<String> = inspect::frames_on_disk(&wal_dir)
        .expect("frames")
        .into_iter()
        .map(|frame| frame.entry.map)
        .collect();
    assert_eq!(on_disk, [EPHEMERAL, DURABLE]);
    let bootstrap = bootstrap(root.path(), &inner, Some(EPHEMERAL))
        .await
        .expect("a covered frame does not refuse the start");
    assert_eq!(
        inner.load(DURABLE, &users_key).await.expect("load"),
        Some(value()),
        "the un-applied frame of the durable map is replayed"
    );
    drop((bootstrap, inner));
    released(engine).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tg_eph_002_backup_rows_are_left_alone() {
    let root = tempfile::tempdir().expect("tempdir");
    let (engine, inner) = open_store(root.path());
    inner
        .add_backup(EPHEMERAL, "k", &value(), 0)
        .await
        .expect("a backup row");
    let before = rows(&engine);
    assert!(before.keys().any(|key| key[0] == KS_BACKUP));
    let classes = StorageClassResolver::parse(EPHEMERAL, false).expect("a valid list");
    assert_eq!(classes.refuse_durable_maps(&*inner).await, Ok(()));
    drop(inner);
    released(engine).await;

    let node = Node::start(root.path(), Some(EPHEMERAL)).await;
    assert_eq!(node.get(EPHEMERAL).await, None);
    node.put(EPHEMERAL).await;
    assert_eq!(node.get(EPHEMERAL).await, Some(value()));
    assert_eq!(rows(&node.engine), before);
    node.stop().await;
}
