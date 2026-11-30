//! TG-EPH-008: an ephemeral map over a real RocksDB store, with the WAL and the
//! write-behind store stacked as in the binary, across a drained stop.

use std::path::Path;
use std::sync::Arc;

use topgun_core::hlc::Timestamp;
use topgun_core::types::Value;

use crate::storage::datastores::rocks_engine::{OpenMode, RocksConfig, RocksKvEngine};
use crate::storage::datastores::{
    EngineMapDataStore, WalBootstrap, WriteBehindConfig, WriteBehindDataStore,
};
use crate::storage::ephemeral::{EphemeralConfig, StorageClassResolver};
use crate::storage::factory::RecordStoreFactory;
use crate::storage::impls::StorageConfig;
use crate::storage::key_writer::KeyWriteToken;
use crate::storage::map_data_store::MapDataStore;
use crate::storage::record::RecordValue;
use crate::storage::record_store::CallerProvenance;
use crate::storage::tombstone_gauge::with_isolated_gauge;
use crate::storage::wal::segment::inspect;
use crate::storage::wal::WalFsyncPolicy;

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
        let engine = Arc::new(
            RocksKvEngine::open(
                &root.join("engine.rocksdb"),
                OpenMode::CreateNew,
                &RocksConfig::production(64 * 1024 * 1024, -1),
            )
            .expect("engine open"),
        );
        let inner: Arc<dyn MapDataStore> =
            Arc::new(EngineMapDataStore::open(Arc::clone(&engine)).expect("store open"));
        // The bootstrap seeds the tombstone gauge, which the process gauge
        // refuses once any other test in this process has added to it.
        let (bootstrap, _) = with_isolated_gauge(WalBootstrap::open_over_store(
            root.join("wal"),
            WalFsyncPolicy::PerOp,
            Arc::clone(&inner),
        ))
        .await;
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
        let engine = Arc::downgrade(&self.engine);
        drop(self);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while engine.upgrade().is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "the engine was never released"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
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
