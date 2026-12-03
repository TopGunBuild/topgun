//! TG-EPH-002 through the binary's own start-up code: each test runs `serve` in
//! a child process — this test executable re-run on [`child_entry`] — so the
//! environment, the store open, the migrations, the exit and the signal stop
//! are the real ones.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use clap::Parser as _;
use parking_lot::Mutex;
use topgun_core::hlc::Timestamp;
use topgun_core::messages::{ClientOp, HttpQueryRequest, HttpSyncRequest, HttpSyncResponse};
use topgun_core::types::Value;
use topgun_core::vector::DistanceMetric;
use topgun_core::LWWRecord;
use topgun_server::network::handlers::admin::save_vector_descriptors;
use topgun_server::network::handlers::admin_types::VectorIndexDescriptor;
use topgun_server::storage::datastores::engine_store::{KS_BACKUP, KS_PRIMARY};
use topgun_server::storage::datastores::kv_engine::KvEngine;
use topgun_server::storage::datastores::rocks_engine::{OpenMode, RocksConfig, RocksKvEngine};
use topgun_server::storage::datastores::{
    EngineMapDataStore, RedbDataStore, WalBootstrap, WriteBehindConfig, WriteBehindDataStore,
};
use topgun_server::storage::ephemeral::StorageClassResolver;
use topgun_server::storage::map_data_store::MapDataStore;
use topgun_server::storage::record::RecordValue;
use topgun_server::storage::wal::segment::inspect;

/// What the child does; unset in the parent.
const CHILD: &str = "TOPGUN_TEST_BOOT_CHILD";
/// The class list a `serve` child is given; no list when unset.
const LIST: &str = "TOPGUN_TEST_CLASS_LIST";
/// Printed by a child whose `serve` returned `Ok`.
const STOPPED: &str = "SERVE-RETURNED";
const JWT_SECRET: &str = "boot-test-secret";
/// For a child to refuse, listen or exit, in a debug build on a busy machine.
const PATIENCE: Duration = Duration::from_secs(180);

const PRESENCE: &str = "presence";
const USERS: &str = "users";

// --- The child ---------------------------------------------------------------

/// What a child process runs; nothing in the parent.
#[test]
fn child_entry() {
    let Ok(role) = std::env::var(CHILD) else {
        return;
    };
    // A debug `serve` future may not fit a test thread's stack.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            match role.as_str() {
                "serve" => runtime.block_on(serve_child()),
                "seed-wal" => runtime.block_on(seed_wal_child()),
                other => panic!("no such child: {other}"),
            }
        })
        .expect("a thread")
        .join()
        .expect("the child's thread");
}

async fn serve_child() {
    let args = super::Args::parse_from(["topgun-server", "--port", "0"]);
    match super::serve(args, std::env::var(LIST).ok()).await {
        Ok(()) => println!("\n{STOPPED}"),
        Err(error) => {
            eprintln!("Error: {error:?}");
            std::process::exit(1);
        }
    }
}

/// Writes one record of each map through the write-behind store with the flush
/// held, and aborts: the frames are in the WAL and nothing is in the store.
async fn seed_wal_child() {
    let settings = super::EngineSettings::resolve(None).expect("settings");
    let (inner, _, _, _) = super::select_datastore(&settings).expect("the store");
    let config = WriteBehindConfig {
        flush_interval_ms: 600_000,
        ..WriteBehindConfig::from_env()
    };
    let bootstrap = WalBootstrap::open_over_store(
        config.wal_dir.clone(),
        config.wal_fsync_policy,
        Arc::clone(&inner),
        &StorageClassResolver::default(),
    )
    .await
    .expect("the WAL");
    let store = WriteBehindDataStore::new_with_wal(inner, config, Some(bootstrap));
    for map in [USERS, PRESENCE] {
        store
            .add(map, "w", &lww("replayed"), 0)
            .await
            .expect("an acknowledged write");
    }
    std::process::abort();
}

/// Reads `from` line by line into the returned text until it ends.
fn collect(from: impl Read + Send + 'static) -> (Arc<Mutex<String>>, JoinHandle<()>) {
    let text = Arc::new(Mutex::new(String::new()));
    let into = Arc::clone(&text);
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(from).lines().map_while(Result::ok) {
            let mut text = into.lock();
            text.push_str(&line);
            text.push('\n');
        }
    });
    (text, reader)
}

struct Child {
    process: std::process::Child,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
    readers: Vec<JoinHandle<()>>,
}

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Child {
    fn port(&self) -> Option<u16> {
        // A substring: libtest's `test …` prefix stands on the same line.
        let stdout = self.stdout.lock();
        let (_, rest) = stdout.split_once("PORT=")?;
        rest.lines().next()?.trim().parse().ok()
    }

    /// Polls until `ready` answers, and panics with the child's output when it
    /// never does.
    fn wait_for<T>(
        &mut self,
        what: &str,
        mut ready: impl FnMut(&mut std::process::Child, Option<u16>) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let port = self.port();
            if let Some(answer) = ready(&mut self.process, port) {
                return answer;
            }
            assert!(Instant::now() < deadline, "{what}: {}", self.output());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn output(&self) -> String {
        format!(
            "stdout:\n{}\nstderr:\n{}",
            self.stdout.lock(),
            self.stderr.lock()
        )
    }

    /// The exit code and the whole output, once the child has ended by itself
    /// or has begun to listen, which ends it.
    fn ended(&mut self) -> (Option<i32>, String, String) {
        let status = self.wait_for("the child neither ended nor listened", |process, port| {
            if port.is_some() {
                let _ = process.kill();
            }
            process.try_wait().expect("try_wait")
        });
        for reader in self.readers.drain(..) {
            reader.join().expect("a reader");
        }
        let stdout = self.stdout.lock().clone();
        let stderr = self.stderr.lock().clone();
        (status.code(), stdout, stderr)
    }
}

// --- The parent ----------------------------------------------------------------

/// A node's directories and the variables every one of its starts is given.
struct Node {
    root: tempfile::TempDir,
    vars: BTreeMap<String, String>,
    tenant: Option<&'static str>,
}

impl Node {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let path = |name: &str| root.path().join(name).display().to_string();
        let vars = [
            ("JWT_SECRET", JWT_SECRET.to_string()),
            ("NO_COLOR", "1".to_string()),
            ("TOPGUN_BIND_ADDR", "127.0.0.1".to_string()),
            ("TOPGUN_DATA_DIR", path("data")),
            ("TOPGUN_ENGINE_CACHE_MB", "64".to_string()),
            ("TOPGUN_INDEX_PATH", path("scalar_indexes.json")),
            ("TOPGUN_REDB_PATH", path("topgun.redb")),
            ("TOPGUN_VECTOR_INDEX_PATH", path("vector_indexes.json")),
            ("TOPGUN_WAL_DIR", path("wal")),
            ("TOPGUN_WAL_FSYNC_POLICY", "per_op".to_string()),
        ]
        .map(|(name, value)| (name.to_string(), value))
        .into();
        Self {
            root,
            vars,
            tenant: None,
        }
    }

    fn set(&mut self, name: &str, value: &str) {
        self.vars.insert(name.to_string(), value.to_string());
    }

    fn with_tenant(mut self, tenant: &'static str) -> Self {
        self.set("TOPGUN_TENANT_CLAIM", "org");
        self.tenant = Some(tenant);
        self
    }

    fn with_encryption(mut self) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let key = self.path("master.key");
        std::fs::write(&key, "ab".repeat(32)).expect("the key file");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        self.set("TOPGUN_ENCRYPTION_AT_REST", "on");
        self.set("TOPGUN_MASTER_KEY_PROVIDER", "file");
        self.set("TOPGUN_MASTER_KEY_FILE", &key.display().to_string());
        self
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn spawn(&self, role: &str, list: Option<&str>) -> Child {
        let mut command = Command::new(std::env::current_exe().expect("test binary"));
        command
            // Nothing of the test process's environment decides what the child
            // does, its log filter and format included.
            .env_clear()
            .envs(&self.vars)
            .env(CHILD, role)
            .current_dir(self.root.path())
            .args([
                "storage_class_boot_tests::child_entry",
                "--exact",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(list) = list {
            command.env(LIST, list);
        }
        let mut process = command.spawn().expect("the child starts");
        let (stdout, out) = collect(process.stdout.take().expect("stdout"));
        let (stderr, err) = collect(process.stderr.take().expect("stderr"));
        Child {
            process,
            stdout,
            stderr,
            readers: vec![out, err],
        }
    }

    /// Leaves one un-applied WAL frame of `users` and one of `presence`.
    fn seed_wal(&self) {
        let before = self.primary_rows();
        let mut child = self.spawn("seed-wal", None);
        let (code, _, _) = child.ended();
        assert_eq!(code, None, "the child aborts: {}", child.output());
        assert_eq!(self.primary_rows(), before, "nothing is stored");
    }

    /// Opens the engine with no server running over it.
    fn engine(&self) -> Arc<RocksKvEngine> {
        std::fs::create_dir_all(self.path("data")).expect("the data directory");
        Arc::new(
            RocksKvEngine::open(
                &self.path("data").join("engine.rocksdb"),
                OpenMode::CreateNew,
                &RocksConfig::production(64 * 1024 * 1024, -1),
            )
            .expect("the engine"),
        )
    }

    /// Runs `with` over the plaintext store with no server running over it.
    fn over_store<F: std::future::Future<Output = R>, R>(
        &self,
        with: impl FnOnce(EngineMapDataStore<RocksKvEngine>) -> F,
    ) -> R {
        let store = EngineMapDataStore::open(self.engine()).expect("the store");
        block_on(with(store))
    }

    /// Stores `text` under the key `k` of `map`.
    fn store(&self, map: &str, text: &str) {
        self.over_store(|store| async move {
            store.add(map, "k", &lww(text), 0).await.expect("a row");
        });
    }

    fn stored(&self, map: &str, key: &str) -> Option<RecordValue> {
        self.over_store(|store| async move { store.load(map, key).await.expect("load") })
    }

    fn rows_in(&self, keyspace: u8) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.engine()
            .scan_prefix(&[keyspace], None, 1_000)
            .expect("a scan")
            .entries
    }

    fn primary_rows(&self) -> usize {
        self.rows_in(KS_PRIMARY).len()
    }

    /// Starts with `list` and asserts that the start is refused with `line`.
    fn refused(&self, list: &str, line: &str) {
        let mut child = self.spawn("serve", Some(list));
        let (code, stdout, stderr) = child.ended();
        let whole = child.output();
        assert_eq!(code, Some(1), "{whole}");
        let printed = stderr.lines().filter(|l| *l == format!("Error: {line}"));
        assert_eq!(printed.count(), 1, "{whole}");
        assert_eq!(stderr.matches(line).count(), 1, "{whole}");
        let logged: Vec<&str> = stdout.lines().filter(|l| l.contains(line)).collect();
        assert!(
            matches!(logged[..], [one] if one.contains(" ERROR ") && one.ends_with(line)),
            "{whole}"
        );
        assert!(!stdout.contains("PORT="), "{whole}");
        assert!(!stdout.contains(STOPPED), "{whole}");
    }

    /// Starts with `list`, asserts that `/sync` queries return `rows` — the
    /// values of each map, in key order — makes `write`, and stops the node
    /// with `SIGTERM`, which must end it with 0.
    fn serves_and(&self, list: Option<&str>, rows: &[(&str, &[&str])], write: Option<ClientOp>) {
        let mut child = self.spawn("serve", list);
        let port = child.wait_for("the child did not listen", |process, port| {
            if port.is_none() && process.try_wait().expect("try_wait").is_some() {
                return Some(None);
            }
            port.map(Some)
        });
        let Some(port) = port else {
            panic!("the start ended: {}", child.output());
        };
        let queries = rows
            .iter()
            .map(|(map, _)| HttpQueryRequest {
                query_id: (*map).to_string(),
                map_name: (*map).to_string(),
                filter: rmpv::Value::Nil,
                limit: None,
                offset: None,
                cursor: None,
            })
            .collect();
        let answer = self.sync(
            port,
            &HttpSyncRequest {
                queries: Some(queries),
                ..HttpSyncRequest::default()
            },
        );
        assert_eq!(answer.errors, None, "{}", child.output());
        let served: Vec<(String, Vec<rmpv::Value>)> = answer
            .query_results
            .unwrap_or_default()
            .into_iter()
            .map(|result| (result.query_id, result.results))
            .collect();
        let expected: Vec<(String, Vec<rmpv::Value>)> = rows
            .iter()
            .map(|(map, values)| {
                let values = values.iter().map(|v| rmpv::Value::from(*v)).collect();
                ((*map).to_string(), values)
            })
            .collect();
        assert_eq!(served, expected, "{}", child.output());
        if let Some(op) = write {
            let answer = self.sync(
                port,
                &HttpSyncRequest {
                    operations: Some(vec![op]),
                    ..HttpSyncRequest::default()
                },
            );
            assert_eq!(answer.errors, None, "{}", child.output());
            assert!(answer.ack.is_some(), "{}", child.output());
        }

        let signalled = Command::new("kill")
            .args(["-TERM", &child.process.id().to_string()])
            .status()
            .expect("kill");
        assert!(signalled.success());
        let status = child.wait_for("the child did not stop", |process, _| {
            process.try_wait().expect("try_wait")
        });
        for reader in child.readers.drain(..) {
            reader.join().expect("a reader");
        }
        assert_eq!(status.code(), Some(0), "{}", child.output());
        assert!(child.stdout.lock().contains(STOPPED), "{}", child.output());
    }

    fn serves(&self, list: Option<&str>, rows: &[(&str, &[&str])]) {
        self.serves_and(list, rows, None);
    }

    fn sync(&self, port: u16, request: &HttpSyncRequest) -> HttpSyncResponse {
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs()
            + 3_600;
        let mut claims = serde_json::json!({ "sub": "boot", "exp": exp });
        if let Some(tenant) = self.tenant {
            claims["org"] = tenant.into();
        }
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(JWT_SECRET.as_bytes()),
        )
        .expect("a token");
        let body = rmp_serde::to_vec_named(request).expect("a request");
        let (status, body) = block_on(async {
            let response = reqwest::Client::new()
                .post(format!("http://127.0.0.1:{port}/sync"))
                .bearer_auth(token)
                .body(body)
                .send()
                .await
                .expect("an answer");
            let status = response.status();
            (status, response.bytes().await.expect("a body"))
        });
        assert!(status.is_success(), "{status}");
        rmp_serde::from_slice(&body).expect("a sync response")
    }
}

fn block_on<R>(future: impl std::future::Future<Output = R>) -> R {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(future)
}

fn lww(text: &str) -> RecordValue {
    RecordValue::Lww {
        value: Value::String(text.to_string()),
        timestamp: Timestamp {
            millis: 1_000_000,
            counter: 0,
            node_id: "n".to_string(),
        },
        ttl_ms: None,
    }
}

/// A client's put of the string `text` under `key` of `map`.
fn put(map: &str, key: &str, text: &str) -> ClientOp {
    ClientOp {
        id: Some("op".to_string()),
        map_name: map.to_string(),
        key: key.to_string(),
        record: Some(Some(LWWRecord {
            value: Some(rmpv::Value::from(text)),
            timestamp: Timestamp {
                millis: 2_000_000,
                counter: 0,
                node_id: "client".to_string(),
            },
            ttl_ms: None,
        })),
        ..ClientOp::default()
    }
}

/// Every file of `dir` with its bytes; `None` when there is no such directory.
fn files(dir: &Path) -> Option<BTreeMap<PathBuf, Vec<u8>>> {
    let entries = std::fs::read_dir(dir).ok()?;
    Some(
        entries
            .map(|entry| {
                let path = entry.expect("an entry").path();
                let bytes = std::fs::read(&path).expect("a file");
                (path, bytes)
            })
            .collect(),
    )
}

/// Persists a vector index descriptor of `map`, as the admin API does.
fn persist_descriptor(node: &Node, map: &str) {
    save_vector_descriptors(
        &node.path("vector_indexes.json"),
        &[VectorIndexDescriptor {
            map_name: map.to_string(),
            attribute: "embedding".to_string(),
            index_name: "embedding_idx".to_string(),
            dimension: 4,
            distance_metric: DistanceMetric::Cosine,
            hnsw_m: 16,
            hnsw_ef_construction: 200,
            dedup_enabled: false,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }],
    );
    assert!(node.path("vector_indexes.json").is_file());
}

fn registry_line(map: &str) -> String {
    format!(
        "storage class: refusing to start: the durable map {map} matches the ephemeral pattern \
         presence"
    )
}

// --- The tests -------------------------------------------------------------------

#[test]
fn tg_eph_002_boot_refuses_a_registry_map() {
    // The WAL directory of an earlier start is left as it was.
    let node = Node::new();
    node.store(PRESENCE, "p");
    node.store(USERS, "u");
    let rows: &[(&str, &[&str])] = &[(PRESENCE, &["p"]), (USERS, &["u"])];
    node.serves(None, rows);
    let wal = files(&node.path("wal"));
    assert!(wal.as_ref().is_some_and(|files| !files.is_empty()));
    node.refused(PRESENCE, &registry_line(PRESENCE));
    assert_eq!(files(&node.path("wal")), wal);
    node.serves(None, rows);

    // Tenancy on: the pattern matches the name after the tenant.
    let node = Node::new().with_tenant("acme");
    node.store("acme.presence", "p");
    node.refused(PRESENCE, &registry_line("acme.presence"));
    assert_eq!(files(&node.path("wal")), None);
    node.serves(None, &[("acme.presence", &["p"])]);

    // Encryption turned on at the refused start, whose store open seals.
    let node = Node::new();
    node.store(PRESENCE, "p");
    let plain = node.rows_in(KS_PRIMARY);
    let node = node.with_encryption();
    node.refused(PRESENCE, &registry_line(PRESENCE));
    assert_eq!(files(&node.path("wal")), None);
    let sealed = node.rows_in(KS_PRIMARY);
    assert_eq!(sealed.len(), 1);
    assert_ne!(sealed, plain, "the store open sealed the row");
    node.serves(None, &[(PRESENCE, &["p"])]);
}

#[test]
fn tg_eph_002_boot_refuses_a_wal_frame() {
    for sealed in [false, true] {
        let mut node = Node::new();
        if sealed {
            node = node.with_encryption();
        }
        node.seed_wal();
        assert_eq!(
            inspect::frames_on_disk(&node.path("wal")).is_err(),
            sealed,
            "a sealed segment is unreadable without the keyring"
        );
        node.refused(
            PRESENCE,
            "storage class: refusing to start: the WAL holds a frame of map presence, which \
             matches the ephemeral pattern presence",
        );
        assert_eq!(node.primary_rows(), 0, "no frame of either map is applied");
        node.serves(None, &[(USERS, &["replayed"]), (PRESENCE, &["replayed"])]);
    }

    // Every other bootstrap error keeps its line.
    let node = Node::new();
    std::fs::create_dir_all(node.path("wal")).expect("the WAL directory");
    std::fs::write(
        node.path("wal")
            .join("partition-000-00000000000000000001.log"),
        [0x5a; 64],
    )
    .expect("a segment with a wrong magic");
    let mut child = node.spawn("serve", Some(PRESENCE));
    let (code, stdout, stderr) = child.ended();
    assert_eq!(code, Some(1), "{}", child.output());
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("FATAL: WAL recovery failed: ")),
        "{}",
        child.output()
    );
    assert!(!stdout.contains("PORT="), "{}", child.output());
}

#[test]
fn tg_eph_002_boot_refuses_a_vector_map() {
    let line = |map: &str| {
        format!(
            "storage class: refusing to start: the vector map {map} matches the ephemeral \
             pattern presence.*"
        )
    };
    for null in [false, true] {
        let mut node = Node::new();
        if null {
            node.set("STORAGE_BACKEND", "null");
        } else {
            node.store(USERS, "u");
        }
        node.set("TOPGUN_EMBEDDING_PROVIDER", "deterministic");
        node.set("TOPGUN_EMBEDDING_DIMENSION", "4");
        node.set(
            "TOPGUN_VECTOR_MAPS",
            r#"{"presence.b":{"fields":["t"],"dimension":4},"presence.a":{"fields":["t"],"dimension":4}}"#,
        );
        node.refused("presence.*", &line("presence.a"));
        node.serves(None, &[(USERS, if null { &[] } else { &["u"] })]);
    }

    let node = Node::new();
    node.store(USERS, "u");
    persist_descriptor(&node, "presence.a");
    node.refused("presence.*", &line("presence.a"));
    assert_eq!(files(&node.path("wal")), None);
    node.serves(None, &[(USERS, &["u"])]);
}

#[test]
fn tg_eph_002_boot_refuses_after_the_redb_migration() {
    let migrated = |node: &Node| {
        node.refused(PRESENCE, &registry_line(PRESENCE));
        assert!(node.path("data").join("engine.redb.pre-rocksdb").is_file());
        assert_eq!(node.stored(PRESENCE, "k"), Some(lww("p")));
        node.serves(None, &[(PRESENCE, &["p"])]);
    };

    let node = Node::new();
    let redb = RedbDataStore::new(node.path("data")).expect("a redb store");
    block_on(redb.add(PRESENCE, "k", &lww("p"), 0)).expect("a row");
    drop(redb);
    migrated(&node);

    let node = Node::new();
    let db = redb::Database::create(node.path("topgun.redb")).expect("a table-per-map file");
    let txn = db.begin_write().expect("a transaction");
    {
        let table: redb::TableDefinition<&str, &[u8]> = redb::TableDefinition::new("map__presence");
        let value = rmp_serde::to_vec_named(&lww("p")).expect("a value");
        txn.open_table(table)
            .expect("the table")
            .insert("k", value.as_slice())
            .expect("a row");
    }
    txn.commit().expect("commit");
    drop(db);
    migrated(&node);
    assert!(node.path("topgun.redb.pre-migration").is_file());
}

#[test]
fn tg_eph_002_boot_accepts_what_is_not_durable() {
    // A list that matches nothing stored, then the list removed.
    let node = Node::new();
    node.store(USERS, "u");
    node.serves(Some(PRESENCE), &[(USERS, &["u"])]);
    node.serves(None, &[(USERS, &["u"]), (PRESENCE, &[])]);

    // A fresh directory.
    Node::new().serves(Some(PRESENCE), &[(PRESENCE, &[])]);

    // Tenancy off: the pattern matches the whole name.
    let node = Node::new();
    node.store("acme.presence", "p");
    node.serves(Some(PRESENCE), &[("acme.presence", &["p"])]);

    // Backup rows only.
    let node = Node::new();
    node.over_store(|store| async move {
        store
            .add_backup(PRESENCE, "k", &lww("p"), 0)
            .await
            .expect("a backup row");
    });
    let before = node.rows_in(KS_BACKUP);
    assert_eq!(before.len(), 1);
    node.serves(Some(PRESENCE), &[(PRESENCE, &[])]);
    assert_eq!(node.rows_in(KS_BACKUP), before);

    // No durable backend.
    let mut node = Node::new();
    node.set("STORAGE_BACKEND", "null");
    node.serves(Some(PRESENCE), &[(PRESENCE, &[])]);
}

#[test]
fn tg_eph_002_boot_without_a_list_is_the_base() {
    let node = Node::new();
    node.store(PRESENCE, "stored");
    node.seed_wal();
    persist_descriptor(&node, PRESENCE);
    node.serves_and(
        None,
        &[(PRESENCE, &["stored", "replayed"])],
        Some(put(PRESENCE, "z", "written")),
    );
    for (key, text) in [("k", "stored"), ("w", "replayed"), ("z", "written")] {
        let Some(RecordValue::Lww { value, .. }) = node.stored(PRESENCE, key) else {
            panic!("{key} is not stored");
        };
        assert_eq!(value, Value::String(text.to_string()));
    }
}
