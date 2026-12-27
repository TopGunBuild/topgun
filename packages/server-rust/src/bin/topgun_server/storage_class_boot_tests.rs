//! TG-EPH-002 and the place of the two index lists through the binary's own
//! start-up code: each test runs `serve` in a child process — this test
//! executable re-run on [`child_entry`] — so the environment, the working
//! directory, the store open, the migrations, the exit and the signal stop are
//! the real ones.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use clap::Parser as _;
use parking_lot::Mutex;
use topgun_core::hlc::Timestamp;
use topgun_core::messages::{ClientOp, HttpSyncRequest, HttpSyncResponse};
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
/// When set, a `serve` child closes this directory, its working directory.
const CLOSED_CWD: &str = "TOPGUN_TEST_CLOSED_CWD";
/// Printed by a child whose `serve` returned `Ok`.
const STOPPED: &str = "SERVE-RETURNED";
const JWT_SECRET: &str = "boot-test-secret";
/// For a child to refuse, listen or exit, in a debug build on a busy machine.
const PATIENCE: Duration = Duration::from_secs(180);

const PRESENCE: &str = "presence";
const USERS: &str = "users";
const SCALAR_LIST: &str = "scalar_indexes.json";
const VECTOR_LIST: &str = "vector_indexes.json";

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
    if let Ok(cwd) = std::env::var(CLOSED_CWD) {
        set_mode(Path::new(&cwd), 0o000);
        // Root is not stopped by a mode, and then this start shows nothing.
        for name in [SCALAR_LIST, VECTOR_LIST] {
            let error = std::fs::symlink_metadata(name).expect_err("the lookup must fail");
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        }
    }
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

    /// Waits for the port of a child that must listen.
    fn listening(&mut self) -> u16 {
        let port = self.wait_for("the child did not listen", |process, port| {
            if port.is_none() && process.try_wait().expect("try_wait").is_some() {
                return Some(None);
            }
            port.map(Some)
        });
        port.unwrap_or_else(|| panic!("the start ended: {}", self.output()))
    }

    /// Stops the node with `SIGTERM`, which must end it with 0, and returns
    /// what it wrote to stdout.
    fn stop(mut self) -> String {
        let signalled = Command::new("kill")
            .args(["-TERM", &self.process.id().to_string()])
            .status()
            .expect("kill");
        assert!(signalled.success());
        let status = self.wait_for("the child did not stop", |process, _| {
            process.try_wait().expect("try_wait")
        });
        for reader in self.readers.drain(..) {
            reader.join().expect("a reader");
        }
        assert_eq!(status.code(), Some(0), "{}", self.output());
        let stdout = self.stdout.lock().clone();
        assert!(stdout.contains(STOPPED), "{}", self.output());
        stdout
    }
}

// --- The parent ----------------------------------------------------------------

/// A node's directories and the variables every one of its starts is given.
struct Node {
    _root: tempfile::TempDir,
    /// The root with its symlinks resolved, as a child sees its own directory.
    at: PathBuf,
    /// The working directory of the next start.
    cwd: PathBuf,
    vars: BTreeMap<String, String>,
    tenant: Option<&'static str>,
}

impl Node {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let at = root.path().canonicalize().expect("the root");
        let path = |name: &str| at.join(name).display().to_string();
        let vars = [
            ("JWT_SECRET", JWT_SECRET.to_string()),
            ("NO_COLOR", "1".to_string()),
            ("TOPGUN_BIND_ADDR", "127.0.0.1".to_string()),
            ("TOPGUN_DATA_DIR", path("data")),
            ("TOPGUN_ENGINE_CACHE_MB", "64".to_string()),
            ("TOPGUN_INDEX_PATH", path(SCALAR_LIST)),
            ("TOPGUN_REDB_PATH", path("topgun.redb")),
            ("TOPGUN_VECTOR_INDEX_PATH", path(VECTOR_LIST)),
            ("TOPGUN_WAL_DIR", path("wal")),
            ("TOPGUN_WAL_FSYNC_POLICY", "per_op".to_string()),
        ]
        .map(|(name, value)| (name.to_string(), value))
        .into();
        Self {
            _root: root,
            cwd: at.clone(),
            at,
            vars,
            tenant: None,
        }
    }

    fn set(&mut self, name: &str, value: &str) {
        self.vars.insert(name.to_string(), value.to_string());
    }

    /// A node that is not told where its index lists are.
    fn without_index_paths() -> Self {
        let mut node = Self::new();
        node.vars.remove("TOPGUN_INDEX_PATH");
        node.vars.remove("TOPGUN_VECTOR_INDEX_PATH");
        node
    }

    /// Makes `name` the working directory of the starts from now on.
    fn start_from(&mut self, name: &str) -> PathBuf {
        self.cwd = self.path(name);
        std::fs::create_dir_all(&self.cwd).expect("a working directory");
        self.cwd.clone()
    }

    fn with_tenant(mut self, tenant: &'static str) -> Self {
        self.set("TOPGUN_TENANT_CLAIM", "org");
        self.tenant = Some(tenant);
        self
    }

    fn with_encryption(mut self) -> Self {
        let key = self.path("master.key");
        std::fs::write(&key, "ab".repeat(32)).expect("the key file");
        set_mode(&key, 0o600);
        self.set("TOPGUN_ENCRYPTION_AT_REST", "on");
        self.set("TOPGUN_MASTER_KEY_PROVIDER", "file");
        self.set("TOPGUN_MASTER_KEY_FILE", &key.display().to_string());
        self
    }

    fn path(&self, name: &str) -> PathBuf {
        self.at.join(name)
    }

    fn spawn(&self, role: &str, list: Option<&str>) -> Child {
        let mut command = Command::new(std::env::current_exe().expect("test binary"));
        command
            // Nothing of the test process's environment decides what the child
            // does, its log filter and format included.
            .env_clear()
            .envs(&self.vars)
            .env(CHILD, role)
            .current_dir(&self.cwd)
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

    /// Starts with `list`, asserts that the start is refused with `line` and
    /// returns what it wrote to stdout.
    fn refused(&self, list: &str, line: &str) -> String {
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
        stdout
    }

    /// Starts the node, which must listen.
    fn listens(&self) -> (Child, u16) {
        let mut child = self.spawn("serve", None);
        let port = child.listening();
        (child, port)
    }

    /// Starts with `list`, asserts that `/sync` queries return `rows` — the
    /// values of each map, in key order — makes `write`, and stops the node
    /// with `SIGTERM`, which must end it with 0.
    fn serves_and(&self, list: Option<&str>, rows: &[(&str, &[&str])], write: Option<ClientOp>) {
        let mut child = self.spawn("serve", list);
        let port = child.listening();
        let queries = rows
            .iter()
            .map(|(map, _)| {
                rmpv::Value::Map(vec![
                    ("queryId".into(), (*map).into()),
                    ("mapName".into(), (*map).into()),
                    ("query".into(), rmpv::Value::Map(Vec::new())),
                ])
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
            .map(|mut result| {
                assert_eq!(result.error, None, "{}", child.output());
                result.results.sort_by(|a, b| a.key.cmp(&b.key));
                let values = result.results.into_iter().map(|row| row.value);
                (result.query_id, values.collect())
            })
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

        child.stop();
    }

    fn serves(&self, list: Option<&str>, rows: &[(&str, &[&str])]) {
        self.serves_and(list, rows, None);
    }

    /// A bearer token of `sub`, valid for an hour, with `claims` beside it.
    fn token(sub: &str, more: &[(&str, serde_json::Value)]) -> String {
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs()
            + 3_600;
        let mut claims = serde_json::json!({ "sub": sub, "exp": exp });
        for (name, value) in more {
            claims[*name] = value.clone();
        }
        jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(JWT_SECRET.as_bytes()),
        )
        .expect("a token")
    }

    /// One admin API request, answered with `status`; its body, if it has one.
    fn admin(
        port: u16,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
        status: u16,
    ) -> serde_json::Value {
        let token = Self::token("operator", &[("roles", serde_json::json!(["admin"]))]);
        let (answered, text) = block_on(async {
            let mut request = reqwest::Client::new()
                .request(method, format!("http://127.0.0.1:{port}/api/admin{path}"))
                .bearer_auth(token);
            if let Some(body) = body {
                request = request
                    .header("content-type", "application/json")
                    .body(body.to_string());
            }
            let response = request.send().await.expect("an answer");
            let answered = response.status().as_u16();
            (answered, response.text().await.expect("a body"))
        });
        assert_eq!(answered, status, "{path}: {text}");
        serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
    }

    /// Creates a hash index on `attribute` of `users`.
    fn create_scalar(port: u16, attribute: &str) {
        let body =
            serde_json::json!({ "mapName": USERS, "attribute": attribute, "indexType": "hash" });
        Self::admin(port, reqwest::Method::POST, "/indexes", Some(&body), 201);
    }

    /// Creates a vector index on `attribute` of `users`.
    fn create_vector(port: u16, attribute: &str) {
        let body = serde_json::json!({
            "mapName": USERS,
            "attribute": attribute,
            "indexName": attribute,
            "dimension": 4,
            "distanceMetric": "cosine",
        });
        Self::admin(
            port,
            reqwest::Method::POST,
            "/indexes/vector",
            Some(&body),
            201,
        );
    }

    /// The attributes the served indexes cover, sorted.
    fn indexed(port: u16) -> Vec<String> {
        let answer = Self::admin(port, reqwest::Method::GET, "/indexes", None, 200);
        let mut attributes: Vec<String> = answer["indexes"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|index| index["attribute"].as_str().expect("a name").to_string())
            .collect();
        attributes.sort();
        attributes
    }

    fn sync(&self, port: u16, request: &HttpSyncRequest) -> HttpSyncResponse {
        let org = self.tenant.map(|tenant| ("org", tenant.into()));
        let token = Self::token("boot", org.as_slice());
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

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

fn mode(path: &Path) -> u32 {
    let meta = std::fs::symlink_metadata(path).expect("a file");
    meta.permissions().mode() & 0o777
}

/// The names `dir` holds, sorted; empty when there is no such directory.
fn names(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten();
    let mut names: Vec<String> = entries
        .map(|entry| entry.expect("an entry").file_name())
        .map(|name| name.into_string().expect("a name"))
        .collect();
    names.sort();
    names
}

/// Persists the vector index list of `node`, as the admin API does.
fn persist_descriptor(node: &Node, map: &str) {
    write_vector_list(&node.path(VECTOR_LIST), map, "embedding");
}

/// Writes a list of one vector index: `attribute` of `map`.
fn write_vector_list(path: &Path, map: &str, attribute: &str) {
    save_vector_descriptors(
        path,
        &[VectorIndexDescriptor {
            map_name: map.to_string(),
            attribute: attribute.to_string(),
            index_name: attribute.to_string(),
            dimension: 4,
            distance_metric: DistanceMetric::Cosine,
            hnsw_m: 16,
            hnsw_ef_construction: 200,
            dedup_enabled: false,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }],
    );
    assert!(path.is_file());
}

/// Writes a list of one hash index: `attribute` of `users`. The spacing is one
/// the server does not write, so a list it wrote anew is told from a copy.
fn write_scalar_list(path: &Path, attribute: &str) {
    let list = format!(
        "[ {{\"mapName\":\"{USERS}\",  \"attribute\":\"{attribute}\",\"indexType\":\"hash\",\
         \"createdAt\":\"2026-01-01T00:00:00Z\"}} ]\n\n"
    );
    std::fs::write(path, list).expect("a list");
}

/// The one line that says where the lists are: each path, and whether a file
/// is there.
fn assert_places(stdout: &str, scalar: (&Path, bool), vector: (&Path, bool)) {
    let is = |there| if there { "present" } else { "absent" };
    let line = format!(
        "index lists: scalar {} ({}), vector {} ({})",
        scalar.0.display(),
        is(scalar.1),
        vector.0.display(),
        is(vector.1)
    );
    let logged: Vec<&str> = stdout
        .lines()
        .filter(|l| l.contains("index lists: scalar "))
        .collect();
    assert!(
        matches!(logged[..], [one] if one.contains(" INFO ") && one.ends_with(&line)),
        "not once {line:?} in {stdout}"
    );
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

/// The lists are where the store is, not where the server was started.
#[test]
fn the_index_lists_are_found_from_another_working_directory() {
    let mut node = Node::without_index_paths();
    let (scalar, vector) = (
        node.path("data").join(SCALAR_LIST),
        node.path("data").join(VECTOR_LIST),
    );
    let mut stdouts = Vec::new();
    for (start, from) in ["one", "two", "three"].into_iter().enumerate() {
        let cwd = node.start_from(from);
        let (child, port) = node.listens();
        if start == 0 {
            Node::create_scalar(port, "email");
            Node::create_vector(port, "embedding");
        }
        assert_eq!(Node::indexed(port), ["email", "embedding"], "{from}");
        stdouts.push(child.stop());
        assert_eq!(names(&cwd), [""; 0], "{from}");
    }
    for (start, stdout) in stdouts.iter().enumerate() {
        assert_places(stdout, (&scalar, start > 0), (&vector, start > 0));
    }
}

/// The lists an earlier version kept in the working directory are taken over
/// once, and stay where they are. The server may read and write its copy also
/// where it could only read the old file.
#[test]
fn old_index_lists_are_copied_once_byte_for_byte() {
    // The second mode is more than a usual umask leaves to a new file.
    for (torn, modes, copied) in [
        (false, [0o600, 0o666], [0o600, 0o666]),
        (true, [0o440, 0o666], [0o640, 0o666]),
    ] {
        let mut node = Node::without_index_paths();
        let cwd = node.start_from("old");
        let olds = [cwd.join(SCALAR_LIST), cwd.join(VECTOR_LIST)];
        write_scalar_list(&olds[0], "email");
        set_mode(&olds[0], modes[0]);
        write_vector_list(&olds[1], USERS, "embedding");
        set_mode(&olds[1], modes[1]);
        let bytes = olds.each_ref().map(|old| std::fs::read(old).expect("old"));
        if torn {
            // A leftover stands beside a store only: the copy follows its open.
            node.store(USERS, "u");
            let leftover = node.path("data").join(format!("{SCALAR_LIST}.tmp"));
            std::fs::write(&leftover, "[ {\"mapN").expect("a torn copy");
            set_mode(&leftover, 0o400);
        }

        let (child, port) = node.listens();
        for ((old, bytes), copied) in olds.iter().zip(&bytes).zip(copied) {
            let new = node.path("data").join(old.file_name().expect("a name"));
            assert_eq!(std::fs::read(&new).ok().as_ref(), Some(bytes), "the copy");
            assert_eq!(mode(&new), copied, "{}", new.display());
            assert_eq!(std::fs::read(old).ok().as_ref(), Some(bytes), "the old");
        }
        assert_eq!(olds.each_ref().map(|old| mode(old)), modes);
        let left: Vec<String> = names(&node.path("data"))
            .into_iter()
            .filter(|name| Path::new(name).extension().is_some_and(|e| e == "tmp"))
            .collect();
        assert_eq!(left, [""; 0]);
        assert_eq!(Node::indexed(port), ["email", "embedding"]);
        let path = format!("/indexes/{USERS}/email");
        Node::admin(port, reqwest::Method::DELETE, &path, None, 204);
        let first = child.stop();

        let (child, port) = node.listens();
        assert_eq!(
            Node::indexed(port),
            ["embedding"],
            "a dropped index is back"
        );
        let second = child.stop();
        for (old, bytes) in olds.iter().zip(&bytes) {
            assert_eq!(std::fs::read(old).ok().as_ref(), Some(bytes), "the old");
            let new = node.path("data").join(old.file_name().expect("a name"));
            let count = |stdout: &str, what: &str| {
                let lines = stdout.lines().filter(|l| {
                    l.contains(" INFO ")
                        && l.contains(what)
                        && l.contains(&old.display().to_string())
                        && l.contains(&new.display().to_string())
                });
                lines.count()
            };
            assert_eq!(count(&first, "index lists: copied "), 1, "{first}");
            assert_eq!(count(&first, "is not read"), 0, "{first}");
            assert_eq!(count(&second, "index lists: copied "), 0, "{second}");
            assert_eq!(count(&second, "is not read"), 1, "{second}");
        }
    }
}

/// Serving without a list that is there would hide it for good, so a list that
/// cannot be copied ends the start — unless it is not needed.
#[test]
fn an_old_index_list_that_cannot_be_copied_ends_the_start() {
    for (name, var) in [
        (SCALAR_LIST, "TOPGUN_INDEX_PATH"),
        (VECTOR_LIST, "TOPGUN_VECTOR_INDEX_PATH"),
    ] {
        let mut node = Node::without_index_paths();
        node.store(USERS, "u");
        let old = node.start_from("old").join(name);
        std::fs::create_dir(&old).expect("a directory in the place of the list");
        let new = node.path("data").join(name);

        let mut child = node.spawn("serve", None);
        let (code, stdout, stderr) = child.ended();
        let whole = child.output();
        assert!(!stdout.contains("PORT="), "{whole}");
        assert_eq!(code, Some(1), "{whole}");
        let fatal: Vec<&str> = stderr.lines().filter(|l| l.contains("FATAL: ")).collect();
        let [line] = fatal[..] else {
            panic!("not one FATAL line: {whole}");
        };
        assert!(line.starts_with("FATAL: "), "{line}");
        for part in [&old.display().to_string(), &new.display().to_string(), var] {
            assert!(line.contains(part), "{line} lacks {part}");
        }
        assert_eq!(names(&node.path("data")), ["engine.rocksdb"]);

        // With a list in the data directory the old one is not needed.
        if name == SCALAR_LIST {
            write_scalar_list(&new, "kept");
        } else {
            write_vector_list(&new, USERS, "kept");
        }
        let (child, port) = node.listens();
        assert_eq!(Node::indexed(port), ["kept"]);
        child.stop();
        assert!(old.is_dir());
    }
}

/// Gives a directory its mode back, so that it can be removed.
struct Reopened(PathBuf);

impl Drop for Reopened {
    fn drop(&mut self) {
        let open = std::fs::Permissions::from_mode(0o755);
        let _ = std::fs::set_permissions(&self.0, open);
    }
}

/// A server whose user may not enter the directory it was started in must not
/// be stopped by lists nobody knows to exist.
#[test]
fn a_closed_working_directory_does_not_end_the_start() {
    let mut node = Node::without_index_paths();
    let cwd = node.start_from("closed");
    node.set(CLOSED_CWD, &cwd.display().to_string());
    let reopened = Reopened(cwd);
    let (child, port) = node.listens();
    assert_eq!(Node::indexed(port), [""; 0]);
    let stdout = child.stop();
    drop(reopened);
    for name in [SCALAR_LIST, VECTOR_LIST] {
        let warned = stdout
            .lines()
            .filter(|l| l.contains(" WARN ") && l.contains(name));
        assert_eq!(warned.count(), 1, "{name}: {stdout}");
    }
}

/// A path of the operator's own is used as it is, and nothing is copied.
#[test]
fn a_configured_index_list_is_used_and_nothing_is_copied() {
    let mut node = Node::without_index_paths();
    let cwd = node.start_from("old");
    write_scalar_list(&cwd.join(SCALAR_LIST), "stray");
    write_vector_list(&cwd.join(VECTOR_LIST), USERS, "stray");
    let own = node.path("own");
    std::fs::create_dir(&own).expect("a directory");
    let (scalar, vector) = (own.join("s.json"), own.join("v.json"));
    node.set("TOPGUN_INDEX_PATH", &scalar.display().to_string());
    node.set("TOPGUN_VECTOR_INDEX_PATH", &vector.display().to_string());
    for start in 0..2 {
        let (child, port) = node.listens();
        if start == 0 {
            Node::create_scalar(port, "email");
            Node::create_vector(port, "embedding");
        }
        assert_eq!(Node::indexed(port), ["email", "embedding"]);
        let stdout = child.stop();
        assert_eq!(names(&own), ["s.json", "v.json"]);
        assert_eq!(names(&node.path("data")), ["engine.rocksdb"]);
        assert!(!stdout.contains("is not read"), "{stdout}");
        assert_places(&stdout, (&scalar, start > 0), (&vector, start > 0));
    }
}

/// An empty variable is no path: creating an index through it could not work.
#[test]
fn an_empty_index_path_counts_as_unset() {
    let mut node = Node::new();
    let cwd = node.start_from("empty");
    node.set("TOPGUN_INDEX_PATH", "");
    node.set("TOPGUN_VECTOR_INDEX_PATH", "");
    let (scalar, vector) = (
        node.path("data").join(SCALAR_LIST),
        node.path("data").join(VECTOR_LIST),
    );
    for start in 0..2 {
        let (child, port) = node.listens();
        if start == 0 {
            Node::create_scalar(port, "email");
            Node::create_vector(port, "embedding");
        }
        assert_eq!(Node::indexed(port), ["email", "embedding"]);
        let stdout = child.stop();
        assert_eq!(names(&cwd), [""; 0]);
        assert_places(&stdout, (&scalar, start > 0), (&vector, start > 0));
    }
}

/// Without a durable store there is no data directory to keep the lists in,
/// and none is made for them.
#[test]
fn the_null_store_keeps_the_index_lists_in_the_working_directory() {
    let mut node = Node::without_index_paths();
    node.set("STORAGE_BACKEND", "null");
    let cwd = node.start_from("null");
    let (scalar, vector) = (cwd.join(SCALAR_LIST), cwd.join(VECTOR_LIST));
    for start in 0..2 {
        let (child, port) = node.listens();
        if start == 0 {
            Node::create_scalar(port, "email");
            Node::create_vector(port, "embedding");
        }
        assert_eq!(Node::indexed(port), ["email", "embedding"]);
        let stdout = child.stop();
        assert_eq!(names(&cwd), [SCALAR_LIST, VECTOR_LIST]);
        assert!(!node.path("data").exists(), "a data directory was made");
        assert_places(&stdout, (&scalar, start > 0), (&vector, start > 0));
    }
}

/// Started inside its own data directory, a node finds its lists there and has
/// nothing to copy or to report as old.
#[test]
fn the_data_directory_may_be_the_working_directory() {
    let mut node = Node::without_index_paths();
    let cwd = node.start_from("data");
    let (scalar, vector) = (cwd.join(SCALAR_LIST), cwd.join(VECTOR_LIST));
    let mut stdouts = Vec::new();
    for start in 0..2 {
        let (child, port) = node.listens();
        if start == 0 {
            Node::create_scalar(port, "email");
            Node::create_vector(port, "embedding");
        }
        assert_eq!(Node::indexed(port), ["email", "embedding"]);
        stdouts.push(child.stop());
    }
    for (start, stdout) in stdouts.iter().enumerate() {
        assert!(!stdout.contains("is not read"), "{stdout}");
        assert!(!stdout.contains("index lists: copied "), "{stdout}");
        assert_places(stdout, (&scalar, start > 0), (&vector, start > 0));
    }
}

/// The start that copies a list with a map the class list names is refused by
/// that list, and has said by then which file to edit.
#[test]
fn a_refused_vector_map_is_named_with_the_list_that_counts() {
    let mut node = Node::without_index_paths();
    node.store(USERS, "u");
    let cwd = node.start_from("old");
    write_vector_list(&cwd.join(VECTOR_LIST), "presence.a", "embedding");
    let line = "storage class: refusing to start: the vector map presence.a matches the \
                ephemeral pattern presence.*";
    let stdout = node.refused("presence.*", line);
    let (scalar, vector) = (
        node.path("data").join(SCALAR_LIST),
        node.path("data").join(VECTOR_LIST),
    );
    assert_places(&stdout, (&scalar, false), (&vector, true));
    let at = |text: &str| stdout.find(text).expect("logged");
    assert!(at("index lists: scalar ") < at(line), "{stdout}");

    std::fs::write(&vector, "[]").expect("the edited copy");
    node.serves(Some("presence.*"), &[(USERS, &["u"])]);
}
