//! Producer properties for TG-WAL-012: every OR snapshot frame the write path
//! appends holds the whole slot it stands for.
//!
//! Recovery writes a snapshot frame's `records` and `tombstones` as an absolute
//! set (TG-OR-003), so a frame that left out a tombstone would bring a deleted
//! tag back on replay. The payload type only guarantees that both fields exist,
//! not that they are complete, so completeness is checked here behaviourally,
//! on each production path that reaches the one snapshot site
//! (`WriteBehindDataStore::add_marked`'s fallback arm):
//!
//! - P1, push-diff (`SyncService` OR ingest), which never carries a witness;
//! - P2, an OR op that changed nothing and so carries no witness, under armed
//!   delta framing (re-delivery, remove-wins-suppressed add, duplicate remove);
//! - P3, every OR op and the tombstone prune under the kill-switch
//!   (`or_delta_wal = false`);
//! - P4, a plain `RecordStore::put` of an OR value.
//!
//! The WAL under the store is a capturing double. Its `append` reads the key's
//! resident slot at that instant, before the producer's call returns, and the
//! properties compare that frame with that slot. Reading the slot afterwards
//! would compare a different moment.
//!
//! Timestamps the generators draw are not what the slot holds: a client-origin
//! OR add takes a server stamp and push-diff mints one for a new tag. Nothing
//! here compares generated values with the slot; only frame against slot.

use std::future::Future;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use proptest::prelude::*;
use tokio::runtime::Handle;
use tokio::task::block_in_place;
use topgun_core::hlc::Timestamp;
use topgun_core::messages::base::ClientOp;
use topgun_core::messages::{ClientOpMessage, ORMapEntry, ORMapPushDiff, ORMapPushDiffPayload};
use topgun_core::{hash_to_partition, ORMapRecord};
use tower::ServiceExt;

use crate::network::connection::{ConnectionId, ConnectionRegistry};
use crate::service::domain::crdt::{prune_epoch_tombstones, rmpv_to_value};
use crate::service::domain::query::QueryRegistry;
use crate::service::domain::schema::SchemaService;
use crate::service::domain::sync::SyncService;
use crate::service::domain::CrdtService;
use crate::service::operation::{service_names, CallerOrigin, Operation, OperationContext};
use crate::service::security::{SecurityConfig, WriteAdmission};
use crate::storage::datastores::{
    NullDataStore, WalBootstrap, WriteBehindConfig, WriteBehindDataStore,
};
use crate::storage::factory::RecordStoreFactory;
use crate::storage::impls::StorageConfig;
use crate::storage::key_writer::KeyWriterRegistry;
use crate::storage::map_data_store::{MapDataStore, WatermarkKeeping};
use crate::storage::merkle_sync::MerkleSyncManager;
use crate::storage::record::{OrMapEntry, RecordValue};
use crate::storage::record_store::CallerProvenance;
use crate::storage::wal::{Wal, WalEntry, WalOp, WalStorePayload};
use crate::tombstone_frontier_impl::TombstoneFrontier;

const MAP: &str = "omap";
const KEY: &str = "k";

/// Tags every property draws from. Small, so generated sets collide; every one
/// is non-empty and holds neither `|` nor `#`, so no OR add takes the minted
/// fallback tag and push-diff's tag admission accepts all of them (TG-OR-009).
const ALPHABET: [&str; 10] = [
    "tag-0", "tag-1", "tag-2", "tag-3", "tag-4", "tag-5", "tag-6", "tag-7", "tag-8", "tag-9",
];

// ---------------------------------------------------------------------------
// Async bridge (CLAUDE.md § Proptest Async Bridge)
// ---------------------------------------------------------------------------

static PROPTEST_RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> =
    std::sync::LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build multi-thread runtime for proptest async bridge")
    });

fn block_on_async<F: Future>(fut: F) -> F::Output {
    let handle = PROPTEST_RUNTIME.handle().clone();
    let _guard = handle.enter();
    block_in_place(|| Handle::current().block_on(fut))
}

// ---------------------------------------------------------------------------
// Capturing WAL
// ---------------------------------------------------------------------------

/// Whether a frame came from the pre-state a property builds or from the call
/// under test. A mutant's red only counts on a `Trigger` pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Seed,
    Trigger,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Seed => "seed",
            Self::Trigger => "trigger",
        }
    }
}

/// One OR snapshot frame and the key's resident slot read inside the `append`
/// that carried it. `slot` is an error when the harness could not find exactly
/// one store holding the key, which is a harness failure, never a verdict on
/// completeness.
#[derive(Debug, Clone)]
struct CapturedPair {
    phase: Phase,
    map: String,
    key: String,
    sequence: u64,
    frame: RecordValue,
    slot: Result<RecordValue, String>,
}

/// A WAL that keeps every frame in memory and, for each OR snapshot frame,
/// the resident slot of its key at append time.
struct CapturingWal {
    phase: AtomicU8,
    /// Installed after construction: the factory owns the write-behind store,
    /// which owns this WAL.
    factory: OnceLock<Arc<RecordStoreFactory>>,
    appended: Mutex<Vec<(Phase, WalEntry)>>,
    pairs: Mutex<Vec<CapturedPair>>,
    applied: Mutex<Vec<u64>>,
}

impl CapturingWal {
    fn new() -> Self {
        Self {
            phase: AtomicU8::new(0),
            factory: OnceLock::new(),
            appended: Mutex::new(Vec::new()),
            pairs: Mutex::new(Vec::new()),
            applied: Mutex::new(vec![0; topgun_core::PARTITION_COUNT as usize]),
        }
    }

    fn set_phase(&self, phase: Phase) {
        self.phase
            .store(u8::from(phase == Phase::Trigger), Ordering::SeqCst);
    }

    fn phase(&self) -> Phase {
        if self.phase.load(Ordering::SeqCst) == 0 {
            Phase::Seed
        } else {
            Phase::Trigger
        }
    }

    fn appended_len(&self) -> usize {
        self.appended.lock().unwrap().len()
    }

    fn appended_since(&self, from: usize) -> Vec<WalEntry> {
        self.appended.lock().unwrap()[from..]
            .iter()
            .map(|(_, e)| e.clone())
            .collect()
    }

    fn pairs(&self) -> Vec<CapturedPair> {
        self.pairs.lock().unwrap().clone()
    }

    /// The key's resident slot, from the record store that holds it.
    ///
    /// Found by map across every partition rather than through `append`'s
    /// `partition` argument: that is the WAL partition (`wal_partition`), while
    /// the record store sits on `hash_to_partition(key)`, and creating a store
    /// on the WAL partition would read an empty slot.
    fn resident_slot(&self, map: &str, key: &str) -> Result<RecordValue, String> {
        let factory = self
            .factory
            .get()
            .ok_or_else(|| "harness: factory not installed".to_string())?;
        let holders: Vec<RecordValue> = factory
            .get_all_for_map(map)
            .iter()
            .filter_map(|store| store.storage().get(key))
            .map(|record| record.value)
            .collect();
        match holders.len() {
            1 => Ok(holders.into_iter().next().expect("one holder")),
            n => Err(format!(
                "harness: {n} record stores hold {map}/{key}, expected exactly one"
            )),
        }
    }
}

#[async_trait]
impl Wal for CapturingWal {
    async fn append(&self, _partition: u32, entry: &WalEntry) -> anyhow::Result<()> {
        let phase = self.phase();
        if let WalOp::Store {
            value: WalStorePayload::Record(frame @ RecordValue::OrMap { .. }),
        } = &entry.op
        {
            let slot = self.resident_slot(&entry.map, &entry.key);
            self.pairs.lock().unwrap().push(CapturedPair {
                phase,
                map: entry.map.clone(),
                key: entry.key.clone(),
                sequence: entry.sequence,
                frame: frame.clone(),
                slot,
            });
        }
        self.appended.lock().unwrap().push((phase, entry.clone()));
        Ok(())
    }

    async fn mark_applied(&self, partition: u32, sequence: u64) -> anyhow::Result<()> {
        let mut applied = self.applied.lock().unwrap();
        let slot = &mut applied[partition as usize];
        *slot = (*slot).max(sequence);
        Ok(())
    }

    async fn unapplied(&self, partition: u32) -> anyhow::Result<Vec<WalEntry>> {
        let floor = self.applied.lock().unwrap()[partition as usize];
        Ok(self
            .appended
            .lock()
            .unwrap()
            .iter()
            .map(|(_, e)| e)
            .filter(|e| {
                crate::storage::map_data_store::wal_partition(&e.map, &e.key) == partition
                    && e.sequence > floor
            })
            .cloned()
            .collect())
    }

    fn durable_applied(&self, partition: u32) -> Option<u64> {
        self.applied
            .lock()
            .unwrap()
            .get(partition as usize)
            .copied()
    }
}

// ---------------------------------------------------------------------------
// Store stack under test
// ---------------------------------------------------------------------------

struct Harness {
    wal: Arc<CapturingWal>,
    write_behind: Arc<WriteBehindDataStore>,
    factory: Arc<RecordStoreFactory>,
    crdt: Arc<CrdtService>,
    key_writer: Arc<KeyWriterRegistry>,
    frontier: Arc<TombstoneFrontier>,
}

impl Harness {
    fn new(or_delta_wal: bool) -> Self {
        let wal = Arc::new(CapturingWal::new());
        let inner: Arc<dyn MapDataStore> = Arc::new(WatermarkKeeping::new(NullDataStore));
        // Nothing flushes during a case, so every frame stays un-applied and
        // the store is drained only by the shutdown at the end of the case.
        let write_behind = WriteBehindDataStore::new_with_wal(
            inner,
            WriteBehindConfig {
                write_delay_ms: 3_600_000,
                flush_interval_ms: 3_600_000,
                shutdown_timeout_ms: 5_000,
                or_delta_wal,
                ..WriteBehindConfig::default()
            },
            Some(WalBootstrap {
                wal: Arc::clone(&wal) as Arc<dyn Wal>,
                sequence_start: 1,
            }),
        );
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&write_behind) as Arc<dyn MapDataStore>,
            Vec::new(),
        ));
        assert!(
            wal.factory.set(Arc::clone(&factory)).is_ok(),
            "factory installed once"
        );
        let hlc = Arc::new(parking_lot::Mutex::new(topgun_core::HLC::new(
            "test-node".to_string(),
            Box::new(topgun_core::SystemClock),
        )));
        let frontier = Arc::new(TombstoneFrontier::new(None));
        // One epoch per stamped tombstone, so the prune can be licensed past
        // every tombstone a case wrote.
        frontier.set_epoch_width(1);
        let key_writer = Arc::new(KeyWriterRegistry::new());
        let crdt = Arc::new(
            CrdtService::new(
                Arc::clone(&factory),
                Arc::new(ConnectionRegistry::new()),
                Arc::new(WriteAdmission::new(
                    Arc::new(SecurityConfig::default()),
                    hlc,
                )),
                Arc::new(QueryRegistry::new()),
                Arc::new(SchemaService::new()),
            )
            .with_frontier(Arc::clone(&frontier))
            .with_key_writer(Arc::clone(&key_writer)),
        );
        Self {
            wal,
            write_behind,
            factory,
            crdt,
            key_writer,
            frontier,
        }
    }

    /// Runs `body` over a fresh stack and always shuts the write-behind store
    /// down afterwards, so hundreds of cases do not leak flush tasks.
    async fn run<F, Fut>(or_delta_wal: bool, body: F) -> Result<(), String>
    where
        F: FnOnce(Arc<Harness>) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let harness = Arc::new(Self::new(or_delta_wal));
        let outcome = body(Arc::clone(&harness)).await;
        let shutdown = harness.write_behind.hard_flush().await;
        match (outcome, shutdown) {
            (Ok(()), Ok(())) => Ok(()),
            (Ok(()), Err(e)) => Err(format!("harness: write-behind shutdown failed: {e}")),
            (Err(body), Ok(())) => Err(body),
            (Err(body), Err(e)) => {
                Err(format!("{body}; and the write-behind shutdown failed: {e}"))
            }
        }
    }

    async fn crdt_op(&self, op: Operation) -> Result<(), String> {
        Arc::clone(&self.crdt)
            .oneshot(op)
            .await
            .map(|_| ())
            .map_err(|e| format!("harness: the CRDT op was refused: {e:?}"))
    }

    /// The seed route of P1, P2 and P4: one OR add per live entry, then one OR
    /// remove per tombstone tag. Each of them changes the slot, so under armed
    /// framing none frames a snapshot; any that does is still compared.
    async fn seed(&self, slot: &Slot) -> Result<(), String> {
        for entry in &slot.live {
            self.crdt_op(or_add(entry)).await?;
        }
        for tag in &slot.tombstones {
            self.crdt_op(or_remove(tag)).await?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Operations
// ---------------------------------------------------------------------------

/// A client-origin context with no connection: the op takes a server stamp
/// (`StampPolicy::Mint`), which is what enables the re-delivery branch of an
/// OR add, and it has no replay scope, so a re-delivery is applied rather
/// than skipped as a replay (TG-SYNC-005). Routed to the key's hash partition,
/// the store push-diff, `put` and the prune also use.
fn client_ctx() -> OperationContext {
    let mut ctx = OperationContext::new(1, service_names::CRDT, base_stamp(), 5000);
    ctx.partition_id = Some(hash_to_partition(KEY));
    ctx.caller_origin = CallerOrigin::Anonymous;
    ctx
}

fn base_stamp() -> Timestamp {
    Timestamp {
        millis: 1_700_000_000_000,
        counter: 1,
        node_id: "client".to_string(),
    }
}

fn client_op(op: ClientOp) -> Operation {
    Operation::ClientOp {
        ctx: client_ctx(),
        payload: ClientOpMessage { payload: op },
    }
}

fn or_add(entry: &GenEntry) -> Operation {
    client_op(ClientOp {
        id: Some(format!("add-{}", entry.tag)),
        map_name: MAP.to_string(),
        key: KEY.to_string(),
        or_record: Some(Some(entry.wire())),
        ..Default::default()
    })
}

fn or_remove(tag: &str) -> Operation {
    client_op(ClientOp {
        id: Some(format!("rm-{tag}")),
        map_name: MAP.to_string(),
        key: KEY.to_string(),
        or_tag: Some(Some(tag.to_string())),
        ..Default::default()
    })
}

// ---------------------------------------------------------------------------
// Generators
// ---------------------------------------------------------------------------

/// A value kind that comes back unchanged through the wire conversion, so an
/// OR add re-sent with it is a re-delivery. No floats: a `NaN` or a signed
/// zero would make the comparison depend on the encoding instead of the slot.
fn wire_value() -> impl Strategy<Value = rmpv::Value> {
    prop_oneof![
        3 => wire_scalar(),
        1 => prop::collection::vec(wire_scalar(), 0..3).prop_map(rmpv::Value::Array),
    ]
}

fn wire_scalar() -> impl Strategy<Value = rmpv::Value> {
    prop_oneof![
        Just(rmpv::Value::Nil),
        any::<bool>().prop_map(rmpv::Value::Boolean),
        any::<i64>().prop_map(rmpv::Value::from),
        "[a-z]{0,6}".prop_map(rmpv::Value::from),
    ]
}

#[derive(Debug, Clone)]
struct GenEntry {
    tag: String,
    value: rmpv::Value,
    timestamp: Timestamp,
    ttl_ms: Option<u64>,
}

impl GenEntry {
    fn wire(&self) -> ORMapRecord<rmpv::Value> {
        ORMapRecord {
            value: self.value.clone(),
            timestamp: self.timestamp.clone(),
            tag: self.tag.clone(),
            ttl_ms: self.ttl_ms,
        }
    }

    fn stored(&self) -> OrMapEntry {
        OrMapEntry {
            value: rmpv_to_value(&self.value),
            tag: self.tag.clone(),
            timestamp: self.timestamp.clone(),
            ttl_ms: self.ttl_ms,
        }
    }
}

fn entry_for(tag: String) -> impl Strategy<Value = GenEntry> {
    (
        wire_value(),
        0u64..1_000_000,
        0u32..4,
        prop::bool::ANY,
        // At least an hour, so nothing a case writes is past its TTL.
        prop::option::of(3_600_000u64..86_400_000),
    )
        .prop_map(
            move |(value, millis, counter, other_node, ttl_ms)| GenEntry {
                tag: tag.clone(),
                value,
                timestamp: Timestamp {
                    millis: 1_700_000_000_000 + millis,
                    counter,
                    node_id: if other_node { "n2" } else { "n1" }.to_string(),
                },
                ttl_ms,
            },
        )
}

/// 0..8 distinct tags of the alphabet.
fn tag_set() -> impl Strategy<Value = Vec<String>> {
    prop::sample::subsequence(ALPHABET.to_vec(), 0..8)
        .prop_shuffle()
        .prop_map(|tags| tags.into_iter().map(str::to_string).collect())
}

fn entries_for(tags: Vec<String>) -> BoxedStrategy<Vec<GenEntry>> {
    tags.into_iter().map(entry_for).collect::<Vec<_>>().boxed()
}

/// A valid OR slot: live entries with distinct tags and a tombstone set, with
/// every live tag that is also tombstoned dropped (remove-wins).
#[derive(Debug, Clone)]
struct Slot {
    live: Vec<GenEntry>,
    tombstones: Vec<String>,
}

impl Slot {
    fn record_value(&self) -> RecordValue {
        RecordValue::OrMap {
            records: self.live.iter().map(GenEntry::stored).collect(),
            tombstones: self.tombstones.clone(),
        }
    }
}

fn slot() -> impl Strategy<Value = Slot> {
    (tag_set().prop_flat_map(entries_for), tag_set()).prop_map(|(live, tombstones)| Slot {
        live: live
            .into_iter()
            .filter(|entry| !tombstones.contains(&entry.tag))
            .collect(),
        tombstones,
    })
}

// ---------------------------------------------------------------------------
// The comparison
// ---------------------------------------------------------------------------

/// The records and tombstones of an OR value as multisets: both sides sorted by
/// a total key, duplicates kept. A canonical reordering, which replay and the
/// set-canonical Merkle leaf cannot observe (TG-MRK-001), compares equal; a
/// dropped duplicate does not.
fn multisets(value: &RecordValue) -> Option<(Vec<OrMapEntry>, Vec<String>)> {
    match value {
        RecordValue::OrMap {
            records,
            tombstones,
        } => {
            let mut records = records.clone();
            records.sort_by_cached_key(|entry| format!("{entry:?}"));
            let mut tombstones = tombstones.clone();
            tombstones.sort();
            Some((records, tombstones))
        }
        _ => None,
    }
}

/// TG-WAL-012 on every captured pair, every `Trigger` pair before any `Seed`
/// pair, so the first failure reported is the path's own when it has one.
fn check_complete(path: &str, pairs: &[CapturedPair]) -> Result<(), String> {
    let ordered = pairs
        .iter()
        .filter(|p| p.phase == Phase::Trigger)
        .chain(pairs.iter().filter(|p| p.phase == Phase::Seed));
    for pair in ordered {
        let where_ = format!(
            "phase={} path={path} map={} key={} seq={}",
            pair.phase.name(),
            pair.map,
            pair.key,
            pair.sequence
        );
        let slot = match &pair.slot {
            Ok(slot) => slot,
            Err(harness) => return Err(format!("harness failure at {where_}: {harness}")),
        };
        let frame_sets = multisets(&pair.frame);
        let slot_sets = multisets(slot);
        if slot_sets.is_none() {
            return Err(format!(
                "harness failure at {where_}: the resident slot is not an OR value: {slot:?}"
            ));
        }
        if frame_sets.as_ref().map(|s| &s.1) != slot_sets.as_ref().map(|s| &s.1) {
            return Err(format!(
                "TG-WAL-012 violated (tombstones differ) at {where_}\n  frame: {:?}\n  slot:  {:?}",
                pair.frame, slot
            ));
        }
        if frame_sets.as_ref().map(|s| &s.0) != slot_sets.as_ref().map(|s| &s.0) {
            return Err(format!(
                "TG-WAL-012 violated (records differ) at {where_}\n  frame: {:?}\n  slot:  {:?}",
                pair.frame, slot
            ));
        }
    }
    Ok(())
}

/// Non-vacuity: `frames` (what one call appended) is not empty and every frame
/// of it is an OR snapshot of the key. A path that stopped producing snapshots
/// fails here instead of passing with nothing to compare.
fn check_snapshot_frames(path: &str, what: &str, frames: &[WalEntry]) -> Result<(), String> {
    if frames.is_empty() {
        return Err(format!("non-vacuity: {path} {what} appended no frame"));
    }
    for frame in frames {
        let is_or_snapshot = frame.map == MAP
            && frame.key == KEY
            && matches!(
                frame.op,
                WalOp::Store {
                    value: WalStorePayload::Record(RecordValue::OrMap { .. })
                }
            );
        if !is_or_snapshot {
            return Err(format!(
                "non-vacuity: {path} {what} appended a frame that is not an OR snapshot of \
                 {MAP}/{KEY} at seq={}: {:?}",
                frame.sequence, frame.op
            ));
        }
    }
    Ok(())
}

/// Runs `call` as the path's trigger and checks what it appended.
async fn trigger<Fut>(h: &Harness, path: &str, what: &str, call: Fut) -> Result<(), String>
where
    Fut: Future<Output = Result<(), String>>,
{
    h.wal.set_phase(Phase::Trigger);
    let before = h.wal.appended_len();
    call.await?;
    check_snapshot_frames(path, what, &h.wal.appended_since(before))
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

/// P2's three no-witness OR ops.
#[derive(Debug, Clone, Copy)]
enum NoWitnessOp {
    /// An OR add of a live tag with its held value: a re-delivery.
    Redelivery,
    /// An OR add of a tombstoned tag, which remove-wins suppresses.
    SuppressedAdd,
    /// An OR remove of a tag that is already tombstoned.
    DuplicateRemove,
}

/// P3's ops after the pre-state: an add of a fresh tag, or a remove of a live
/// tag (by index) or of an alphabet tag that may or may not be held.
#[derive(Debug, Clone)]
enum KillSwitchOp {
    Add(GenEntry),
    RemoveLive(prop::sample::Index),
    RemoveAny(String),
}

fn kill_switch_ops() -> impl Strategy<Value = Vec<KillSwitchOp>> {
    let op = prop_oneof![
        (0u32..1_000)
            .prop_flat_map(|n| entry_for(format!("fresh-{n}")))
            .prop_map(KillSwitchOp::Add),
        any::<prop::sample::Index>().prop_map(KillSwitchOp::RemoveLive),
        prop::sample::select(ALPHABET.to_vec())
            .prop_map(|tag| KillSwitchOp::RemoveAny(tag.to_string())),
    ];
    prop::collection::vec(op, 1..6)
}

proptest! {
    /// P1: push-diff merges the inbound difference into the resident cell and
    /// frames it with no witness, so every push is a snapshot.
    #[test]
    fn tg_wal_012_push_diff_snapshot_frames_the_whole_slot(
        pre in slot(),
        inbound in tag_set().prop_flat_map(entries_for),
        inbound_tombstones in tag_set(),
    ) {
        let outcome = block_on_async(Harness::run(true, |h| async move {
            h.seed(&pre).await?;
            // Drawn from the same alphabet as the pre-state, so inbound records
            // and tombstones collide with the seeded tags.
            let records: Vec<ORMapRecord<rmpv::Value>> =
                inbound.iter().map(GenEntry::wire).collect();
            let sync = Arc::new(SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                Arc::clone(&h.factory),
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            ));
            let push = Operation::ORMapPushDiff {
                // No partition or caller origin on this context: push-diff picks each
                // entry's store by `hash_to_partition(&entry.key)` itself.
                ctx: OperationContext::new(1, service_names::SYNC, base_stamp(), 5000),
                payload: ORMapPushDiff {
                    payload: ORMapPushDiffPayload {
                        map_name: MAP.to_string(),
                        entries: vec![ORMapEntry {
                            key: KEY.to_string(),
                            records,
                            tombstones: inbound_tombstones,
                        }],
                    },
                },
            };
            trigger(&h, "P1", "push-diff", async {
                sync.oneshot(push)
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("harness: the push was refused: {e:?}"))
            })
            .await?;
            check_complete("P1", &h.wal.pairs())
        }));
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }

    /// P2: an OR op that changed nothing carries no witness, so under armed
    /// delta framing it falls back to a snapshot of the resident cell.
    #[test]
    fn tg_wal_012_no_witness_or_op_snapshot_frames_the_whole_slot(
        (pre, op, pick) in (
            slot(),
            prop_oneof![
                Just(NoWitnessOp::Redelivery),
                Just(NoWitnessOp::SuppressedAdd),
                Just(NoWitnessOp::DuplicateRemove),
            ],
            any::<prop::sample::Index>(),
        ).prop_filter("the op needs a live tag or a tombstone to act on", |(pre, op, _)| {
            match op {
                NoWitnessOp::Redelivery => !pre.live.is_empty(),
                NoWitnessOp::SuppressedAdd | NoWitnessOp::DuplicateRemove => {
                    !pre.tombstones.is_empty()
                }
            }
        }),
        suppressed in entry_for(String::new()),
    ) {
        let outcome = block_on_async(Harness::run(true, |h| async move {
            h.seed(&pre).await?;
            let call = match op {
                NoWitnessOp::Redelivery => or_add(pick.get(&pre.live)),
                NoWitnessOp::SuppressedAdd => or_add(&GenEntry {
                    tag: pick.get(&pre.tombstones).clone(),
                    ..suppressed
                }),
                NoWitnessOp::DuplicateRemove => or_remove(pick.get::<String>(&pre.tombstones)),
            };
            trigger(&h, "P2", &format!("{op:?}"), h.crdt_op(call)).await?;
            check_complete("P2", &h.wal.pairs())
        }));
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }

    /// P3: with the kill-switch off no OR write builds a witness, so every OR
    /// op and the tombstone prune frame a snapshot from the first op on.
    #[test]
    fn tg_wal_012_kill_switch_off_snapshot_frames_the_whole_slot(
        pre in slot().prop_filter("the prune needs a tombstone to drop", |s| {
            !s.tombstones.is_empty()
        }),
        ops in kill_switch_ops(),
    ) {
        let outcome = block_on_async(Harness::run(false, |h| async move {
            h.wal.set_phase(Phase::Trigger);
            let mut live: Vec<String> = Vec::new();
            for entry in &pre.live {
                trigger(&h, "P3", "OR add", h.crdt_op(or_add(entry))).await?;
                live.push(entry.tag.clone());
            }
            for tag in &pre.tombstones {
                trigger(&h, "P3", "OR remove", h.crdt_op(or_remove(tag))).await?;
            }
            for op in &ops {
                match op {
                    KillSwitchOp::Add(entry) => {
                        trigger(&h, "P3", "OR add", h.crdt_op(or_add(entry))).await?;
                        live.push(entry.tag.clone());
                    }
                    KillSwitchOp::RemoveLive(index) if !live.is_empty() => {
                        let tag = live.remove(index.index(live.len()));
                        trigger(&h, "P3", "OR remove", h.crdt_op(or_remove(&tag))).await?;
                    }
                    KillSwitchOp::RemoveLive(_) => {}
                    KillSwitchOp::RemoveAny(tag) => {
                        live.retain(|held| held != tag);
                        trigger(&h, "P3", "OR remove", h.crdt_op(or_remove(tag))).await?;
                    }
                }
            }

            // License the prune as the write-path prune test does, with an
            // injected watermark. An acknowledged cursor is clamped to the
            // current epoch, and only epochs strictly below it are prunable, so
            // one more remove stamps a newer epoch that keeps every tombstone
            // above it eligible. The remove is itself a P3 write.
            trigger(&h, "P3", "OR remove", h.crdt_op(or_remove("pin"))).await?;
            let client: String = "a5:alice|dev-1".into();
            h.frontier.set_delivered(ConnectionId(1), u64::MAX / 2);
            let past = h.frontier.current_epoch();
            if !h.frontier.confirm_apply_ack(&client, past, ConnectionId(1)).await {
                return Err("harness: the prune licence did not advance".to_string());
            }
            h.frontier.set_durable_epoch_watermark(u64::MAX / 2);
            let tombstones_before = resident_tombstones(&h)?;
            trigger(&h, "P3", "prune", async {
                prune_epoch_tombstones(&h.frontier, &h.factory, &h.key_writer).await;
                Ok(())
            })
            .await?;
            let tombstones_after = resident_tombstones(&h)?;
            if tombstones_after >= tombstones_before {
                return Err(format!(
                    "harness: the prune dropped no tombstone ({tombstones_before} before, \
                     {tombstones_after} after)"
                ));
            }
            check_complete("P3", &h.wal.pairs())
        }));
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }

    /// P4: a plain `put` of an OR value frames the value it made resident.
    #[test]
    fn tg_wal_012_value_put_snapshot_frames_the_whole_slot(
        pre in slot(),
        next in slot(),
    ) {
        let outcome = block_on_async(Harness::run(true, |h| async move {
            h.seed(&pre).await?;
            let store = h.factory.get_or_create(MAP, hash_to_partition(KEY));
            trigger(&h, "P4", "put", async {
                let writer = h.key_writer.acquire(MAP, KEY).await;
                store
                    .put(&writer, KEY, next.record_value(), CallerProvenance::CrdtMerge)
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("harness: the put was refused: {e}"))
            })
            .await?;
            check_complete("P4", &h.wal.pairs())
        }));
        prop_assert!(outcome.is_ok(), "{}", outcome.unwrap_err());
    }
}

fn resident_tombstones(h: &Harness) -> Result<usize, String> {
    match h.wal.resident_slot(MAP, KEY)? {
        RecordValue::OrMap { tombstones, .. } => Ok(tombstones.len()),
        other => Err(format!("harness: the slot is not an OR value: {other:?}")),
    }
}
