//! External persistence backend trait for the storage layer.
//!
//! Defines [`MapDataStore`], the Layer 3 abstraction over write-through and
//! write-behind persistence strategies. The [`RecordStore`](super::RecordStore)
//! calls `add()` (directly, or as the default body of `add_with_witness()`) /
//! `remove()` on every mutation; the implementation decides when and how to
//! actually persist the data.
//!
//! Also defines [`DurableMerkleIndex`] and [`MerkleSession`]: a residency-
//! independent Merkle computation surface that materialises the full coordinate-
//! trie once from durable storage and serves repeated drill-down calls from that
//! snapshot, so no re-enumeration is needed per query.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;

use super::engine::SlotCell;
use super::key_writer::OpMarkRef;
use super::record::RecordValue;
use super::sealing::Keyring;
use super::wal::{OrDelta, RecoveredOpMark};
use topgun_core::hash::{fnv1a_hash, fnv1a_update, FNV1A_OFFSET_BASIS};
use topgun_core::hlc::Timestamp;

/// Which CRDT-kind tree a durable leaf belongs to.
///
/// The write path keeps a SEPARATE Merkle tree per CRDT kind — LWW leaves in
/// the LWW tree, OR-Map leaves in the OR-Map tree. The rebuild consumer must
/// reproduce that split exactly, but a bare `u32` leaf hash carries no kind
/// information. This discriminator lets the rebuild sink route each enumerated
/// leaf to the same tree the write-path observer would have written, so the
/// rebuilt roots match the pre-crash roots for maps that mix both kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MerkleLeafKind {
    /// Last-Write-Wins record — routes to the LWW tree.
    Lww,
    /// Observed-Remove Map record — routes to the OR-Map tree.
    OrMap,
}

/// A single durable record's Merkle leaf coordinate: its key, CRDT kind, and
/// the `u32` leaf hash computed over the persisted value.
///
/// `leaf_hash` is the same `u32` space as the in-memory Merkle leaf hash
/// (`fnv1a`-derived); enumerating it from the durable store lets the Merkle
/// root be rebuilt from persistence WITHOUT loading full record values into
/// memory. `kind` tells the rebuild consumer which per-CRDT tree to fold the
/// leaf into, mirroring the write-path observer's per-kind tree separation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MerkleLeaf {
    /// Record key within the map.
    pub key: String,
    /// CRDT kind, selecting the LWW vs OR-Map tree on rebuild.
    pub kind: MerkleLeafKind,
    /// `u32` leaf hash over the persisted value (matches in-memory leaf hash).
    pub leaf_hash: u32,
}

/// Compute the Merkle leaf coordinate (CRDT kind + `u32` leaf hash) for a
/// record value — the single source of truth shared by the write-path observer
/// and every durable enumeration backend.
///
/// LWW leaves hash `"{key}:{millis}:{counter}:{node_id}"`; OR-Map leaves hash
/// the sorted active + tombstone tag sets (`"key:{key}|{tags}#{tombs}"`), so a
/// removal still changes the leaf and peers can observe a tombstone-only delta.
///
/// Presence rule (TG-MRK-001): an OR slot contributes a leaf only while it
/// holds at least one live tag or one tombstone. A slot with neither returns
/// `None`, because a peer that never saw the key — or pruned it once it emptied
/// — carries no leaf for it, and a leaf on this side alone would keep the two
/// roots apart forever. Every non-empty slot hashes exactly as before.
///
/// Returns `None` for `OrTombstones`: the write path removes such keys from the
/// OR-Map tree rather than contributing a leaf, so enumeration must likewise
/// emit no leaf to keep a rebuilt root identical to the live one.
///
/// Known gap (tracked by TODO-559): because a legacy `OrTombstones` slot has no
/// leaf, the equal-roots guarantee of TG-MRK-002 does not extend to its tags —
/// two sides can report equal roots while only one of them holds those tags.
/// This is harmless today because such tags are never epoch-stamped, so no
/// covering epoch is ever confirmed on their behalf.
///
/// Keeping this in one place is load-bearing: a Merkle root rebuilt from
/// persistence must be byte-identical to the live root, so this formula must
/// never drift between the observer and the storage backends. Callers that
/// fold leaves into per-CRDT trees route on the returned [`MerkleLeafKind`].
#[must_use]
pub fn merkle_leaf_hash(key: &str, value: &RecordValue) -> Option<(MerkleLeafKind, u32)> {
    match value {
        RecordValue::Lww { timestamp, .. } => Some((
            MerkleLeafKind::Lww,
            fnv1a_hash(&format!(
                "{key}:{}:{}:{}",
                timestamp.millis, timestamp.counter, timestamp.node_id
            )),
        )),
        RecordValue::OrMap {
            records,
            tombstones,
        } => {
            // No live tag and no tombstone means the key is absent from every
            // peer's tree, so it must be absent from this one too (TG-MRK-001
            // presence rule).
            if records.is_empty() && tombstones.is_empty() {
                return None;
            }
            // Streams `"key:{key}|{tags joined by |}#{tombs joined by |}"` into the
            // hash part by part instead of building it: the OR arm runs on every OR
            // write, and the joined and formatted strings were whole-slot copies.
            // Bit-identical by construction — FNV-1a is a left fold and each part
            // is whole code points (TG-MRK-001: a rebuilt root must equal the live
            // one). The sort stays: the leaf must not depend on slot order.
            let mut tags: Vec<&str> = records.iter().map(|r| r.tag.as_str()).collect();
            tags.sort_unstable();
            let mut tomb_tags: Vec<&str> = tombstones.iter().map(String::as_str).collect();
            tomb_tags.sort_unstable();
            let mut hash = fnv1a_update(FNV1A_OFFSET_BASIS, "key:");
            hash = fnv1a_update(hash, key);
            hash = fnv1a_update(hash, "|");
            hash = fnv1a_update_joined(hash, &tags);
            hash = fnv1a_update(hash, "#");
            hash = fnv1a_update_joined(hash, &tomb_tags);
            Some((MerkleLeafKind::OrMap, hash))
        }
        RecordValue::OrTombstones { .. } => None,
    }
}

/// Feeds `parts` separated by `"|"` into a running FNV-1a state — the hash of
/// `parts.join("|")` without allocating the joined string.
fn fnv1a_update_joined(mut hash: u32, parts: &[&str]) -> u32 {
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            hash = fnv1a_update(hash, "|");
        }
        hash = fnv1a_update(hash, part);
    }
    hash
}

/// Longest map name the server admits, in bytes of UTF-8.
pub const MAX_MAP_NAME_BYTES: usize = 512;

/// Suffix a store appends to a map's name to address its backup partition. A
/// map name ending in it would be indistinguishable from another map's backup.
const RESERVED_BACKUP_SUFFIX: &str = "__backup";

/// Why a map name is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapNameViolation {
    /// The name is the empty string.
    Empty,
    /// The name ends in the suffix reserved for backup partitions.
    ReservedBackupSuffix,
    /// The name contains U+0000.
    ContainsNul,
    /// The name is longer than [`MAX_MAP_NAME_BYTES`].
    TooLong,
}

impl MapNameViolation {
    /// Whether a store must refuse the name too (every clause except the length bound).
    ///
    /// The length bound is an ingress rule only: a store has to keep reading
    /// every table that already exists, whatever the length of its name, so it
    /// never applies the bound itself.
    #[must_use]
    pub fn refused_by_store(self) -> bool {
        match self {
            Self::Empty | Self::ReservedBackupSuffix | Self::ContainsNul => true,
            Self::TooLong => false,
        }
    }
}

impl std::fmt::Display for MapNameViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("the name is empty"),
            Self::ReservedBackupSuffix => {
                write!(f, "the suffix `{RESERVED_BACKUP_SUFFIX}` is reserved")
            }
            Self::ContainsNul => f.write_str("the name contains U+0000"),
            Self::TooLong => write!(f, "the name is longer than {MAX_MAP_NAME_BYTES} bytes"),
        }
    }
}

/// The one map-name rule the ingress and every backend share.
///
/// Nothing but the four clauses is refused: there is no character class, and
/// no prefix is reserved.
///
/// The clause order is load-bearing (TG-NAME-001): the three clauses a store
/// must enforce are evaluated before the length bound, so a name that is both
/// too long and store-refused reports the store-refused clause. Were the length
/// bound first, a store — which lets [`MapNameViolation::TooLong`] through —
/// would accept an over-long name ending in the reserved suffix and write it
/// into another map's backup table.
///
/// # Errors
///
/// Returns the first clause the name violates, in the order `Empty`,
/// `ReservedBackupSuffix`, `ContainsNul`, `TooLong`.
pub fn check_map_name(name: &str) -> Result<(), MapNameViolation> {
    if name.is_empty() {
        return Err(MapNameViolation::Empty);
    }
    if name.ends_with(RESERVED_BACKUP_SUFFIX) {
        return Err(MapNameViolation::ReservedBackupSuffix);
    }
    if name.contains('\0') {
        return Err(MapNameViolation::ContainsNul);
    }
    if name.len() > MAX_MAP_NAME_BYTES {
        return Err(MapNameViolation::TooLong);
    }
    Ok(())
}

/// Longest tenant id, in bytes.
const MAX_TENANT_BYTES: usize = 128;

/// The one tenant-id rule: 1 to 128 bytes of `[A-Za-z0-9_-]` — so it holds no
/// `.`, glob character, `/` or anything a URL path must encode — and not
/// starting, ASCII case-insensitively, with `_topgun_` or `__topgun_`, so no
/// map a tenant owns is a reserved map. The token check and every
/// `drop_tenant` call it, so the two cannot drift.
///
/// # Errors
///
/// When `tenant` breaks the rule; the message names the tenant.
pub fn check_tenant(tenant: &str) -> anyhow::Result<()> {
    let bytes = tenant.as_bytes();
    let reserved = |prefix: &[u8]| {
        bytes
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    if (1..=MAX_TENANT_BYTES).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
        && !reserved(b"_topgun_")
        && !reserved(b"__topgun_")
    {
        Ok(())
    } else {
        anyhow::bail!(
            "invalid tenant {tenant:?}: a tenant is 1 to {MAX_TENANT_BYTES} bytes of \
             [A-Za-z0-9_-] and does not start with `_topgun_` or `__topgun_`"
        )
    }
}

/// What [`MapDataStore::drop_tenant`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropOutcome {
    /// This store cannot drop a tenant; nothing was changed.
    Unsupported,
    /// Another drop is running on this store; nothing was changed.
    Busy,
    /// The drop ran. `dropped` are the maps removed, `failed` the maps whose
    /// removal failed, each with its error; a re-run drops those.
    Done {
        /// The maps removed, in name order.
        dropped: Vec<String>,
        /// The maps not removed, with the error each met.
        failed: Vec<(String, String)>,
    },
}

/// A bounded batch of fully-loaded durable records produced by a value-streamed
/// scan.
///
/// Batches are sized so that the resident cost of `records` stays under the
/// `TOPGUN_MAX_RAM_MB` ceiling; the scan never materializes the whole map at
/// once. `next_cursor` is `None` once enumeration is exhausted.
#[derive(Debug, Default)]
pub struct ScanBatch {
    /// The records in this batch, as `(key, value)` pairs.
    pub records: Vec<(String, RecordValue)>,
    /// Opaque resume token for the next batch, or `None` when exhausted.
    pub next_cursor: Option<ScanCursor>,
}

/// Opaque, backend-defined resume token for a value-streamed scan.
///
/// The byte payload is interpreted only by the producing backend (e.g. a redb
/// last-key marker). Callers treat it as opaque and
/// pass it back unchanged to fetch the next [`ScanBatch`].
///
/// One narrowing: a store that declares a scan order
/// ([`scan_order()`](MapDataStore::scan_order)) promises that every cursor it
/// returns is accepted by that order's
/// [`cursor_position`](ScanOrder::cursor_position). The payload stays opaque
/// for every other caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanCursor(pub Vec<u8>);

/// The order in which a store's value scan walks one map and one `is_backup`,
/// and how a key and a cursor are placed in it. Positions are compared as
/// byte strings; rows of a scan ascend strictly by the positions of their keys.
///
/// A store declares it through [`scan_order()`](MapDataStore::scan_order). The
/// functions are plain `fn` pointers so the order is `Copy` and a wrapper can
/// hold it across an `await` without borrowing the store.
#[derive(Clone, Copy, Debug)]
pub struct ScanOrder {
    /// Names the order in logs and tests; callers never branch on it.
    pub name: &'static str,
    /// The position of a key. Injective: distinct keys have distinct positions.
    pub key_position: fn(key: &str) -> Vec<u8>,
    /// The position a cursor this store returned stands for — the position of
    /// the key of the last row of its batch. An error when the bytes cannot be
    /// such a cursor.
    pub cursor_position: fn(cursor: &ScanCursor) -> anyhow::Result<Vec<u8>>,
}

impl ScanOrder {
    /// Rust `str` order: a key's position is its UTF-8 bytes, and so is a cursor's.
    pub const KEY_BYTES: ScanOrder = ScanOrder {
        name: "key-bytes",
        key_position: key_bytes_position,
        cursor_position: key_bytes_cursor_position,
    };
}

fn key_bytes_position(key: &str) -> Vec<u8> {
    key.as_bytes().to_vec()
}

fn key_bytes_cursor_position(cursor: &ScanCursor) -> anyhow::Result<Vec<u8>> {
    std::str::from_utf8(&cursor.0)
        .map(|key| key.as_bytes().to_vec())
        .map_err(|e| anyhow::anyhow!("scan cursor is not valid UTF-8: {e}"))
}

/// Async sink invoked once per bounded batch of Merkle leaves during
/// enumeration.
///
/// The enumeration drives paging internally and calls [`consume`](LeafSink::consume)
/// for each batch, so the async caller can `.await` per batch (e.g. fold leaves
/// into a Merkle tree) WITHOUT the producer ever holding the whole key set in
/// memory. Implemented as a trait object rather than an async closure because
/// async closures do not pass cleanly through `#[async_trait]`.
#[async_trait]
pub trait LeafSink: Send {
    /// Consume one bounded batch of leaves. Returning `Err` aborts enumeration.
    async fn consume(&mut self, batch: Vec<MerkleLeaf>) -> anyhow::Result<()>;
}

/// External persistence backend for a `RecordStore`.
///
/// Provides the abstraction over write-through and write-behind strategies.
/// The [`RecordStore`](super::RecordStore) calls [`add()`](MapDataStore::add)
/// / [`remove()`](MapDataStore::remove) on every mutation — with one indirection
/// worth naming, because it is the doc an implementor reads before concluding
/// it need not override anything: the in-place write path calls
/// [`add_with_witness()`](MapDataStore::add_with_witness), whose default body
/// delegates straight to [`add()`](MapDataStore::add) and drops the witness. A
/// store that overrides neither that method nor
/// [`wants_or_witness()`](MapDataStore::wants_or_witness) therefore still sees
/// every mutation arrive through [`add()`](MapDataStore::add), unchanged. The
/// implementation decides when and how to actually persist the data.
///
/// The record a write-through persists: a borrowed value, or the cell the
/// engine mutated in place.
///
/// A store that buffers writes can hold the cell instead of a copy of its
/// value; any other store reads the value under the cell's lock.
#[derive(Clone, Copy)]
pub enum WriteSource<'a> {
    /// A value owned by the caller.
    Value(&'a RecordValue),
    /// The engine's cell for the key, holding the record just written.
    Cell(&'a Arc<SlotCell>),
}

impl WriteSource<'_> {
    /// Runs `f` over the value, under the cell's lock for a cell. The guard
    /// never escapes `f`, so it cannot be held across an `.await`.
    pub fn with_value<R>(&self, f: impl FnOnce(&RecordValue) -> R) -> R {
        match self {
            WriteSource::Value(value) => f(value),
            WriteSource::Cell(cell) => f(&cell.lock().value),
        }
    }

    /// An owned copy of the value.
    #[must_use]
    pub fn to_value(&self) -> RecordValue {
        self.with_value(RecordValue::clone)
    }
}

/// A key's state as the data store answers it for materialization: a decoded
/// value, or the cell a pending write of the key still holds.
#[derive(Debug)]
pub enum Loaded {
    /// A value read (or copied) from the store.
    Value(RecordValue),
    /// The cell of the key's pending write.
    Cell(Arc<SlotCell>),
}

/// What a data store's error says about the store itself.
///
/// Decided by the store that produced the error, from the error's type
/// ([`MapDataStore::classify_error`]); the write-behind store reacts to it on
/// its flush path (`TG-WB-010`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreErrorClass {
    /// Nothing is known about the store from this error: retry as before
    /// (`TG-WB-009`).
    Unknown,
    /// An error the store treats as fatal for this process. It is a decision
    /// of the store, not a proof that every later call would fail: a corrupted
    /// page, for one, can leave other tables readable. A fresh process gets a
    /// fresh handle, which is why the reaction is to stop the node.
    StoreBroken(StoreBrokenCause),
}

/// Why a store reported itself broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreBrokenCause {
    /// An I/O error, with its kind (a full disk is `StorageFull`).
    Io(std::io::ErrorKind),
    /// An I/O error earlier on the same handle.
    PreviousIo,
    /// The database file is corrupted.
    Corrupted,
    /// A lock inside the store was poisoned by a panic.
    LockPoisoned,
    /// The store met rows it wrote itself in a state it never writes (a
    /// malformed version, registry or next-map-id row, a version or applied
    /// watermark regression), or the engine refused an argument the store
    /// built. Nothing outside the store can make the next attempt succeed.
    Inconsistent,
}

impl StoreBrokenCause {
    /// The cause as it appears in log fields and metric labels.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Io(_) => "io",
            Self::PreviousIo => "previous_io",
            Self::Corrupted => "corrupted",
            Self::LockPoisoned => "lock_poisoned",
            Self::Inconsistent => "inconsistent",
        }
    }
}

/// What one [`MapDataStore::commit`] stores: record writes and, beside them,
/// the applied WAL watermark rows they let advance.
///
/// A store that keeps applied watermarks stores both in one engine batch, so a
/// watermark row is never present without the records it covers; the batch is
/// made durable by a `sync: true` write or the engine's sync before any use
/// that needs it (`TG-WAL-003`).
#[derive(Debug, Clone, PartialEq)]
pub struct FlushCommit<'a> {
    /// Record writes, applied in order.
    pub writes: Vec<StoreWrite<'a>>,
    /// `(wal_partition, sequence)`: the applied watermark of that WAL
    /// partition once the commit has returned.
    pub applied: Vec<(u32, u64)>,
}

/// One record write of a [`FlushCommit`], on the primary keyspace.
#[derive(Debug, Clone, PartialEq)]
pub enum StoreWrite<'a> {
    /// Stores a record, as [`MapDataStore::add`] / [`MapDataStore::add_encoded`].
    Put {
        /// The map.
        map: &'a str,
        /// The user key.
        key: &'a str,
        /// The record.
        value: PutValue<'a>,
        /// The `now` the per-entry call would be given.
        store_time: i64,
        /// The WAL sequence this write stores: the frame's on replay, the
        /// highest one the entry resolves on a flush; 0 when no WAL is
        /// attached. A frame's sequence is never 0 (`TG-WAL-015`).
        seq: u64,
    },
    /// Removes a record, as [`MapDataStore::remove`].
    Remove {
        /// The map.
        map: &'a str,
        /// The user key.
        key: &'a str,
        /// The `now` the per-entry call would be given.
        store_time: i64,
        /// The WAL sequence this write stores, as for [`StoreWrite::Put`].
        seq: u64,
        /// The stamp the store keeps for the removed key
        /// ([`MapDataStore::load_removed`]); `None` keeps none.
        removed_at: Option<&'a Timestamp>,
    },
}

/// The version a store keeps for a key: the WAL sequence of the last write
/// committed to it, and whether that write removed the record. Replay
/// discards a frame at or below it (`TG-WAL-015`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyVersion {
    /// The WAL sequence of the key's last committed write.
    pub seq: u64,
    /// That write removed the record.
    pub removed: bool,
}

/// The record of a [`StoreWrite::Put`]: a value, or its msgpack encoding
/// (`rmp_serde::to_vec_named`), as [`MapDataStore::add_encoded`] takes it.
#[derive(Debug, Clone, PartialEq)]
pub enum PutValue<'a> {
    /// A borrowed value.
    Value(&'a RecordValue),
    /// The value's msgpack encoding.
    Encoded(Vec<u8>),
}

/// The applied WAL watermarks a store holds, read from one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedWatermarks {
    /// The `.applied` sidecars of the WAL directory have been imported.
    pub imported: bool,
    /// The store was produced by a migration and no WAL import has run since.
    pub import_pending: bool,
    /// The watermark of every WAL partition, indexed by partition (length
    /// `PARTITION_COUNT`); an absent row is 0.
    pub by_partition: Vec<u64>,
    /// At least every record version the store holds; 0 when it holds none.
    /// The WAL seeds its sequence above it (`TG-WAL-010`).
    pub max_version: u64,
}

/// Longest part of a refused map name or key an admission error repeats, in
/// bytes: the error reaches log lines and a client's error text, so it never
/// carries a whole name or key an attacker chose the size of.
const ADMISSION_ECHO_BYTES: usize = 128;

fn echo(text: &str) -> String {
    let mut end = text.len().min(ADMISSION_ECHO_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// A write refused at admission because its map name is one the store
/// refuses (`TG-WB-012`, `TG-NAME-002`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapNameRefused {
    /// The name, cut to its first 128 bytes.
    pub map: String,
    /// The clause the name violates; always one the store refuses.
    pub violation: MapNameViolation,
}

impl MapNameRefused {
    /// The refusal of `map` for `violation`.
    #[must_use]
    pub fn new(map: &str, violation: MapNameViolation) -> Self {
        Self {
            map: echo(map),
            violation,
        }
    }
}

impl std::fmt::Display for MapNameRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Invalid map name {:?}: {}", self.map, self.violation)
    }
}

impl std::error::Error for MapNameRefused {}

/// A put to a map the store cannot give an id: every id is issued or
/// promised (`TG-WB-012`). Ids are never reissued, so this lasts for the
/// store's life.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapIdSpaceExhausted {
    /// The map left without an id.
    pub map: String,
}

impl std::fmt::Display for MapIdSpaceExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("map id space exhausted: no new map can be created in this store")
    }
}

impl std::error::Error for MapIdSpaceExhausted {}

/// The store found rows it wrote itself in a state it never writes, or the
/// engine refused an argument the store built; classified
/// [`StoreBrokenCause::Inconsistent`] (`TG-WB-010`). `map` and `key` name the
/// record wherever the failing site knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreInconsistent {
    /// The map of the failing record, when the site knows it.
    pub map: Option<String>,
    /// The key of the failing record, when the site knows it.
    pub key: Option<String>,
    /// What is inconsistent.
    pub detail: String,
}

impl std::fmt::Display for StoreInconsistent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for StoreInconsistent {}

/// The largest charge one record may have, its key included, in bytes
/// (`TG-WB-012`): a plain write is checked against it before it changes
/// anything, and an in-place OR write against its key's whole slot. The charge
/// is the structural estimate the byte bound uses; an LWW value encodes below
/// twice it and an OR slot below three times it, so an admitted record encodes
/// below 192 MiB — far below RocksDB's per-entry limit and the WAL frame's
/// `u32` length. One client message (at most 2 MiB) is charged at most about
/// 28 MiB, the estimate counting 14 bytes for an integer of one wire byte, so
/// no single client value reaches it.
pub const MAX_RECORD_CHARGE_BYTES: u64 = 64 * 1024 * 1024;

/// The counter of writes refused at one of the write-behind's bounds, labelled
/// `bound` (`keys`, `bytes`, `record`). Declared here, beside the per-record
/// cap, because both the write-behind and the record store's in-place guard
/// count under `bound="record"`, and the record store cannot name the
/// write-behind's private module (`TG-WB-012`: one series for the record cap).
pub(crate) const CAPACITY_REFUSALS_COUNTER: &str = "topgun_write_behind_capacity_refusals_total";

/// A write refused at admission because one record would exceed
/// [`MAX_RECORD_CHARGE_BYTES`] (`TG-WB-012`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordTooLarge {
    /// The map, cut to its first 128 bytes.
    pub map: String,
    /// The key, cut to its first 128 bytes.
    pub key: String,
    /// The record's charge, or the key's length for a key over the limit.
    pub charge: u64,
    /// The limit.
    pub max: u64,
}

impl RecordTooLarge {
    /// The refusal of `(map, key)` at `charge` over `max`.
    #[must_use]
    pub fn new(map: &str, key: &str, charge: u64, max: u64) -> Self {
        Self {
            map: echo(map),
            key: echo(key),
            charge,
            max,
        }
    }
}

impl std::fmt::Display for RecordTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "record too large: {} bytes would exceed the per-record limit of {} bytes",
            self.charge, self.max
        )
    }
}

impl std::error::Error for RecordTooLarge {}

/// Whether a map a put names has an id, or has been promised one
/// ([`MapDataStore::admit_map`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapAdmission {
    /// The map holds an id.
    HasId,
    /// The map has no id yet; one is reserved for its first commit.
    Promised,
}

/// How far the commits of a store are durable, read without its commit lock.
///
/// Both counters only increase. `returned` counts the commits whose engine
/// write returned; `durable` is the highest `returned` value a completed
/// durable point covers (a `sync: true` commit, or an engine sync that began
/// after that many commits had returned). `durable < returned` means some
/// commit that returned may still be lost to a power cut (`TG-WB-001`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitDurability {
    /// Commits whose engine write returned.
    pub returned: u64,
    /// The highest `returned` value known durable.
    pub durable: u64,
}

/// The engine sync of [`MapDataStore::durable_applied_watermarks`] failed, as
/// opposed to the read of the watermarks: the WAL counts it under its own
/// label (`TG-WAL-003`).
#[derive(Debug)]
pub struct StoreSyncFailed(pub anyhow::Error);

impl std::fmt::Display for StoreSyncFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the store's engine sync failed: {:#}", self.0)
    }
}

impl std::error::Error for StoreSyncFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

/// Used as `Arc<dyn MapDataStore>`.
#[async_trait]
pub trait MapDataStore: Send + Sync {
    /// Persist a record (or queue it for async persistence). A store that
    /// bounds its buffer admits the write here, before it queues it.
    async fn add(&self, map: &str, key: &str, value: &RecordValue, now: i64) -> anyhow::Result<()>;

    /// Persist a record together with the delta that produced it.
    ///
    /// `witness` is the OR delta that was just applied to `value`, so the two
    /// always describe the same op: a store that records deltas durably gets
    /// the one the mutation point already built and never has to re-derive or
    /// diff it. Callers with no per-op delta — every LWW write, bulk and SYNC
    /// ingestion, cross-node merge, rehydration — pass `None`, and so does
    /// every caller whenever [`wants_or_witness()`](MapDataStore::wants_or_witness)
    /// answered `false`.
    ///
    /// `src` is the record: a borrowed value, or the engine's cell for the key
    /// (see [`WriteSource`]).
    ///
    /// It decides no bound: a store that bounds its buffer decides them in
    /// [`admit_value()`](MapDataStore::admit_value) or
    /// [`admit_in_place()`](MapDataStore::admit_in_place), which the caller
    /// calls before its mutation.
    ///
    /// The default body delegates to [`add()`](MapDataStore::add) and IGNORES
    /// the witness, so a backend that consumes no deltas persists exactly what
    /// it persists without this method and needs no override. A cell is read
    /// by copying its value out under the lock, so the lock is never held
    /// across the `add()` await.
    async fn add_with_witness(
        &self,
        map: &str,
        key: &str,
        src: WriteSource<'_>,
        now: i64,
        witness: Option<&OrDelta>,
    ) -> anyhow::Result<()> {
        // Dropped rather than forwarded: a store that has not asked for a
        // witness has nowhere to put one, and the full value below is a
        // complete record of the mutation on its own.
        let _ = witness;
        match src {
            WriteSource::Value(value) => self.add(map, key, value, now).await,
            WriteSource::Cell(cell) => {
                let value = cell.lock().value.clone();
                self.add(map, key, &value, now).await
            }
        }
    }

    /// [`add_with_witness()`](MapDataStore::add_with_witness) for the write of
    /// a client op's apply, with the op's replay mark: a store that frames
    /// its writes into a WAL records the mark in the write's frame, so
    /// recovery can rebuild it (TG-WAL-016). `mark` is the writer token's,
    /// `None` for every write that is not such an apply.
    ///
    /// The default drops the mark and calls `add_with_witness`. Dropping a
    /// mark is always safe: a mark that is not rebuilt only means a re-send of
    /// the op after a restart is applied again, as an op without evidence is.
    async fn add_marked(
        &self,
        map: &str,
        key: &str,
        src: WriteSource<'_>,
        now: i64,
        witness: Option<&OrDelta>,
        mark: Option<OpMarkRef<'_>>,
    ) -> anyhow::Result<()> {
        let _ = mark;
        self.add_with_witness(map, key, src, now, witness).await
    }

    /// [`remove()`](MapDataStore::remove) with the replay mark of the client
    /// op whose apply removes, as [`add_marked()`](MapDataStore::add_marked),
    /// and with `removed_at`, the server's stamp of the remove: a store that
    /// keeps stamps answers it from [`load_removed()`](MapDataStore::load_removed).
    /// The default drops both and calls `remove`; a dropped stamp is safe, it
    /// only means nobody learns of the remove later.
    async fn remove_marked(
        &self,
        map: &str,
        key: &str,
        now: i64,
        removed_at: Option<&Timestamp>,
        mark: Option<OpMarkRef<'_>>,
    ) -> anyhow::Result<()> {
        let _ = (removed_at, mark);
        self.remove(map, key, now).await
    }

    /// The stamp of the last remove of `key` this store remembers, or `None`.
    /// `None` says nothing about the key: the remove may be unknown, stamped
    /// by nobody, or forgotten by [`reclaim_removed()`](MapDataStore::reclaim_removed).
    /// The key may hold a record again, written after the remove. While a put of
    /// the key is buffered, the answer may leave out a remove that is being
    /// flushed.
    ///
    /// The default is `None`, for a store that keeps no stamp.
    ///
    /// # Errors
    ///
    /// A store error, or a stored stamp that does not decode: never `None`.
    async fn load_removed(&self, map: &str, key: &str) -> anyhow::Result<Option<Timestamp>> {
        let _ = (map, key);
        Ok(None)
    }

    /// The op marks the recovery of this store's WAL rebuilt, once: a second
    /// call returns nothing (TG-WAL-016). The default returns nothing, for a
    /// store with no WAL.
    fn take_recovered_op_marks(&self) -> Vec<RecoveredOpMark> {
        Vec::new()
    }

    /// Whether [`add_encoded()`](MapDataStore::add_encoded) persists a record
    /// from its msgpack encoding. A store answering `true` lets a buffering
    /// caller encode a record under its cell lock instead of copying it out.
    /// Defaulted to `false`.
    fn accepts_encoded(&self) -> bool {
        false
    }

    /// Persist a record from its msgpack encoding (`rmp_serde::to_vec_named` of
    /// the `RecordValue`), storing exactly what [`add()`](MapDataStore::add)
    /// stores for that value. Called only when
    /// [`accepts_encoded()`](MapDataStore::accepts_encoded) is `true`; the
    /// default body refuses.
    async fn add_encoded(
        &self,
        map: &str,
        key: &str,
        bytes: &[u8],
        now: i64,
    ) -> anyhow::Result<()> {
        let _ = (bytes, now);
        anyhow::bail!("this store does not accept encoded records (map={map} key={key})")
    }

    /// Whether this store consumes the `witness` handed to
    /// [`add_with_witness()`](MapDataStore::add_with_witness).
    ///
    /// Read by the write path before it builds a witness, so a store that
    /// ignores deltas costs the mutation path nothing at all rather than a
    /// discarded copy. Defaulted to `false`: only a backend that actually
    /// records deltas overrides it.
    fn wants_or_witness(&self) -> bool {
        false
    }

    /// Whether this store admits a write of `value` to `(map, key)` through
    /// [`add_with_witness()`](MapDataStore::add_with_witness), asked BEFORE
    /// the record store changes the key in memory or notifies anyone.
    ///
    /// Same contract as [`admit_in_place()`](MapDataStore::admit_in_place):
    /// call it before the mutation, do not mutate on `Err`, surface `Err` as a
    /// temporary refusal. [`add()`](MapDataStore::add) admits its own write;
    /// `add_with_witness` admits none, so its caller calls this or
    /// `admit_in_place` first.
    ///
    /// Defaulted to `Ok(())`.
    ///
    /// # Errors
    ///
    /// Returns an error when the store refuses the write for now; the caller
    /// must then leave the key unchanged.
    fn admit_value(&self, _map: &str, _key: &str, _value: &RecordValue) -> anyhow::Result<()> {
        Ok(())
    }

    /// Whether this store admits an in-place write of `(map, key)` whose
    /// write-through will reach it, asked BEFORE the record store mutates the
    /// key in place.
    ///
    /// Contract for the caller: call it before the first engine call of the
    /// mutation, and on `Err` do not mutate. `Err` is a temporary refusal the
    /// caller surfaces as one — an op the client resends, a push diff cut at
    /// that entry (re-pushed at the client's next connection), a prune ref
    /// re-indexed for a later pass. A caller that treats it as permanent turns
    /// a refusal into a lost op (`TG-WB-011`).
    ///
    /// Defaulted to `Ok(())`: only a store that bounds its buffered in-place
    /// writes overrides it, and such a store decides its bounds here, not again
    /// at the write-through, which comes after the mutation.
    ///
    /// # Errors
    ///
    /// Returns an error when the store refuses the write for now; the caller
    /// must then leave the key unchanged.
    fn admit_in_place(&self, _map: &str, _key: &str) -> anyhow::Result<()> {
        Ok(())
    }

    /// The per-record cap this store enforces, in charge bytes (`TG-WB-012`).
    ///
    /// One value for both checks: a plain write is refused against it at
    /// admission, and the record store's in-place guard refuses an in-place
    /// write that would grow a slot past it. Reading it from the store, not a
    /// constant, keeps the two checks on the same value when a store sizes
    /// its cap for tests.
    fn max_record_charge(&self) -> u64 {
        MAX_RECORD_CHARGE_BYTES
    }

    /// Whether a put to `map` can be stored: the map holds an id, or one is
    /// promised to it, reserved against every issuer until its first commit
    /// gives it one (`TG-WB-012`). Asked at admission, before anything is
    /// acknowledged; idempotent. A store that gives maps no ids answers
    /// `HasId`.
    ///
    /// # Errors
    ///
    /// [`MapIdSpaceExhausted`] when no id is left to promise; a store error,
    /// which the caller surfaces as a temporary refusal.
    fn admit_map(&self, _map: &str) -> anyhow::Result<MapAdmission> {
        Ok(MapAdmission::HasId)
    }

    /// The order in which a value scan of this store walks a map, or `None`.
    ///
    /// A store that answers `Some(order)` accepts this contract (`TG-WB-008`),
    /// stated over the positions of `order`, which a buffering wrapper relies on
    /// to place a buffered key in exactly one batch:
    ///
    /// - within one map and one `is_backup`, a scan returns rows in strictly
    ///   ascending `key_position` across all of its batches;
    /// - a returned `next_cursor` `c` satisfies
    ///   `cursor_position(c) == Ok(key_position(k))` for the key `k` of the last
    ///   row of that batch, so a batch with a cursor has a row;
    /// - a batch resumed from `c` holds only rows whose position is greater than
    ///   `cursor_position(c)`;
    /// - a row that is durable for the whole call, whose position is above the
    ///   start cursor's position and not above the returned cursor's (or above
    ///   the start cursor's, when none is returned), is in the batch.
    ///
    /// And `cursor_position` accepts every cursor the store returns.
    ///
    /// Defaulted to `None`: a store that orders rows in any other way, or a
    /// wrapper that does not forward the declaration of what it wraps, keeps
    /// the wrapper on its order-free rule.
    fn scan_order(&self) -> Option<ScanOrder> {
        None
    }

    /// Persist a backup record.
    async fn add_backup(
        &self,
        map: &str,
        key: &str,
        value: &RecordValue,
        now: i64,
    ) -> anyhow::Result<()>;

    /// Remove a record from the backing store (or queue the removal).
    async fn remove(&self, map: &str, key: &str, now: i64) -> anyhow::Result<()>;

    /// Remove a backup record.
    async fn remove_backup(&self, map: &str, key: &str, now: i64) -> anyhow::Result<()>;

    /// Load a single record from the backing store.
    ///
    /// Returns `None` if the key does not exist.
    async fn load(&self, map: &str, key: &str) -> anyhow::Result<Option<RecordValue>>;

    /// Load a single key for materialization into the engine. A store that
    /// buffers writes may answer with the cell its pending write holds, so the
    /// engine can adopt it; the default body wraps [`load()`](MapDataStore::load).
    async fn load_slot(&self, map: &str, key: &str) -> anyhow::Result<Option<Loaded>> {
        Ok(self.load(map, key).await?.map(Loaded::Value))
    }

    /// Load multiple records from the backing store.
    async fn load_all(
        &self,
        map: &str,
        keys: &[String],
    ) -> anyhow::Result<Vec<(String, RecordValue)>>;

    /// Stream the `(key, leaf_hash)` of every durable record of `map`, in
    /// bounded batches, WITHOUT loading full record values.
    ///
    /// This is the Merkle leaf source: it lets the sync layer rebuild a map's
    /// Merkle root from persistence alone, so a record that is persisted but
    /// not resident in memory still contributes its leaf to the root. The
    /// producer pages the durable store internally and invokes `sink` once per
    /// batch, bounding peak memory regardless of map size; only keys and `u32`
    /// hashes cross the boundary, never values.
    ///
    /// Deliberately has NO default body: every backend MUST provide a real
    /// enumeration. A default empty body would silently yield an empty Merkle
    /// root for an un-overridden backend, coupling correctness to residency.
    async fn enumerate_leaves(
        &self,
        map: &str,
        is_backup: bool,
        sink: &mut dyn LeafSink,
    ) -> anyhow::Result<()>;

    /// Begin a value-streamed scan of `map`, returning the first bounded
    /// [`ScanBatch`].
    ///
    /// This is the datastore-aware scan entrypoint consumed by the async query
    /// path: it surfaces persisted-but-non-resident records to full scans
    /// without requiring the whole map to be in memory. `max_batch_cost` caps
    /// the resident byte cost of a single batch so the scan honors the
    /// `TOPGUN_MAX_RAM_MB` ceiling; pass `0` for the backend default.
    ///
    /// Deliberately has NO default body so an un-overridden backend cannot
    /// silently scan only the resident subset.
    async fn scan_values(
        &self,
        map: &str,
        is_backup: bool,
        max_batch_cost: u64,
    ) -> anyhow::Result<ScanBatch>;

    /// Fetch the next bounded [`ScanBatch`] for an in-progress value-streamed
    /// scan, resuming from `cursor`.
    ///
    /// Each call loads at most `max_batch_cost` bytes of records (pass `0` for
    /// the backend default), keeping the scan within the `TOPGUN_MAX_RAM_MB`
    /// ceiling. Enumeration is exhausted when the returned batch carries
    /// `next_cursor == None`.
    ///
    /// Deliberately has NO default body for the same residency-correctness
    /// reason as [`scan_values`](MapDataStore::scan_values).
    async fn scan_values_batched(
        &self,
        map: &str,
        is_backup: bool,
        cursor: ScanCursor,
        max_batch_cost: u64,
    ) -> anyhow::Result<ScanBatch>;

    /// Remove all specified keys from the backing store.
    async fn remove_all(&self, map: &str, keys: &[String]) -> anyhow::Result<()>;

    /// List the names of every map that has durable (primary) records in this
    /// backend, regardless of whether any of those records are currently
    /// resident in memory.
    ///
    /// This is the residency-independent map source the startup Merkle-index
    /// seed iterates: it lets the server rebuild each persisted map's Merkle
    /// root from durable keys+hashes alone, so a map that survived a restart but
    /// has not yet been touched in memory still answers `SYNC_INIT` with the
    /// correct (non-zero, pre-crash-equal) root. Only primary partitions are
    /// listed — backup partitions are not part of the `SYNC_INIT` root path.
    ///
    /// Unlike [`enumerate_leaves`](MapDataStore::enumerate_leaves), this has a
    /// default body returning an empty list: a backend that holds no durable
    /// maps (the null / in-memory test stores) correctly contributes nothing to
    /// seed, and the durable backends (redb / write-behind) override
    /// it. An empty default here cannot couple correctness to residency the way
    /// an empty `enumerate_leaves` would — at worst the seed is a no-op and the
    /// map's trees stay empty (the pre-existing behavior), never wrong leaves.
    async fn list_maps(&self) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Removes every map `tenant` owns (`TG-TEN-002`): each map whose name
    /// starts with `tenant.` and has at least one byte after it.
    ///
    /// The default answers [`DropOutcome::Unsupported`] and changes nothing:
    /// a store that holds no durable maps has nothing to drop.
    ///
    /// # Errors
    ///
    /// A tenant [`check_tenant`] refuses; a temporary refusal (the store
    /// cannot order the drop after every write it accepted); a store error.
    async fn drop_tenant(&self, tenant: &str) -> anyhow::Result<DropOutcome> {
        let _ = tenant;
        Ok(DropOutcome::Unsupported)
    }

    /// Check if a key is safe to load (not queued for write-behind).
    ///
    /// For write-through implementations, always returns `true`.
    fn is_loadable(&self, key: &str) -> bool;

    /// Number of pending (not yet flushed) operations.
    ///
    /// For write-through, always returns 0.
    fn pending_operation_count(&self) -> u64;

    /// Mark the store as flushable. Actual flushing happens on a background task.
    ///
    /// Returns the sequence number of the last queued operation, or 0 if empty.
    async fn soft_flush(&self) -> anyhow::Result<u64>;

    /// The highest write-ordering sequence this store has ASSIGNED so far
    /// (one past the last handed-out value), regardless of whether it has been
    /// flushed to durable storage. This is a cheap synchronous snapshot — the
    /// same value [`soft_flush`](MapDataStore::soft_flush) returns, but without
    /// triggering a flush — used by the tombstone frontier to stamp an
    /// upper-bound sequence onto a genuinely-new tombstone at write time (the
    /// tombstone's own byte-write was enqueued strictly before this is read, so
    /// the returned value is `>=` the tombstone's sequence).
    ///
    /// The default returns 0, correct for write-through backends that never
    /// buffer (their writes are durable on return, so there is nothing to fence).
    fn assigned_write_sequence(&self) -> u64 {
        0
    }

    /// The PREFIX-COMPLETE byte-durability watermark: the largest `W` such that
    /// EVERY write with an assigned sequence `< W` is durable in the inner store
    /// (flushed) or has been superseded by a later coalesced write (retired).
    ///
    /// Prefix-completeness is the load-bearing property: the returned value NEVER
    /// sits above an un-flushed sequence (no mid-range hole), so a consumer that
    /// gates on `stamped_seq <= flushed_watermark()` can be certain the stamped
    /// write's bytes are durable — never a max-with-holes value that would admit
    /// a `kill -9` tombstone resurrection. It advances ONLY on real inner-store
    /// byte durability, never on WAL-fsync alone and never from the last-assigned
    /// sequence.
    ///
    /// The default returns 0, which keeps every tombstone byte-undurable from the
    /// fence's perspective (the safe direction — no prune is ever licensed) for
    /// write-through backends and test doubles that do not buffer writes.
    fn flushed_watermark(&self) -> u64 {
        0
    }

    /// Flush all pending writes immediately in the calling task.
    ///
    /// Called during node shutdown for data safety.
    async fn hard_flush(&self) -> anyhow::Result<()>;

    /// Whether this is a null (no-op) implementation.
    ///
    /// Returns `false` by default. Null implementations override to return `true`.
    fn is_null(&self) -> bool {
        false
    }

    /// What `err`, returned by a call on this store, says about the store.
    ///
    /// `StoreBroken` is returned only for an error the store treats as fatal
    /// for this process. The answer is decided from the error's type, never
    /// from its message. An error the store does not recognise is `Unknown`,
    /// and `Unknown` means "retry as before" (`TG-WB-009`). The contract does
    /// not say that no later call could succeed: a store may treat as fatal an
    /// error after which some calls would still work, because a fresh process
    /// is the only reliable way back to a working handle.
    fn classify_error(&self, _err: &anyhow::Error) -> StoreErrorClass {
        StoreErrorClass::Unknown
    }

    /// Stores the writes of `commit` and its applied watermark rows.
    ///
    /// A store that keeps applied watermarks stores both as one engine batch
    /// (`TG-WAL-003`).
    ///
    /// An error concerns the store, not one of the writes. A store that could
    /// refuse one write while it accepts others must refuse that write at
    /// [`admit_map`](MapDataStore::admit_map) / admission. A store that
    /// returns an untyped error for one write is outside this contract, and
    /// the write-behind treats it as a store that refuses everything.
    ///
    /// The default refuses a commit that carries rows and stores the writes
    /// one at a time, in order, through the per-record methods, so its error
    /// can follow writes it already stored. A re-commit of the same writes
    /// stores the same records again, so a caller that commits a refused
    /// commit again is not harmed by the writes that went before the error.
    ///
    /// # Errors
    ///
    /// Rows on a store that keeps no watermark; a store error.
    async fn commit(&self, commit: &FlushCommit<'_>) -> anyhow::Result<()> {
        // Refused before any write: a row stored nowhere must not look stored.
        if !commit.applied.is_empty() {
            anyhow::bail!("this store keeps no applied watermark");
        }
        // Not atomic: the same per-record calls, in the same order, as a
        // caller storing each write on its own would make.
        for write in &commit.writes {
            match write {
                StoreWrite::Put {
                    map,
                    key,
                    value: PutValue::Encoded(bytes),
                    store_time,
                    ..
                } => {
                    self.add_encoded(map, key, bytes, *store_time).await?;
                }
                StoreWrite::Put {
                    map,
                    key,
                    value: PutValue::Value(value),
                    store_time,
                    ..
                } => {
                    self.add(map, key, value, *store_time).await?;
                }
                StoreWrite::Remove {
                    map,
                    key,
                    store_time,
                    ..
                } => self.remove(map, key, *store_time).await?,
            }
        }
        Ok(())
    }

    /// Whether this store keeps applied WAL watermarks, so a WAL may be
    /// opened over it.
    fn keeps_applied_watermarks(&self) -> bool {
        false
    }

    /// The unwrapped keyring a WAL opened over this store seals its frames
    /// with and opens sealed frames under; `None` for a store that never had
    /// encryption on (`TG-ENC-005`).
    fn wal_keyring(&self) -> Option<Arc<Keyring>> {
        None
    }

    /// The applied WAL watermarks this store holds, or `None` when it keeps
    /// none.
    ///
    /// # Errors
    ///
    /// A store error.
    fn applied_watermarks(&self) -> anyhow::Result<Option<AppliedWatermarks>> {
        Ok(None)
    }

    /// Imports `(wal_partition, sequence)` rows read from the WAL sidecars,
    /// together with the import marker, as one durable batch.
    ///
    /// Synchronous: it is called from the synchronous WAL open.
    ///
    /// # Errors
    ///
    /// A store that keeps no watermark or has imported already; a store error.
    fn import_applied_watermarks(&self, rows: &[(u32, u64)]) -> anyhow::Result<()> {
        let _ = rows;
        anyhow::bail!("this store keeps no applied watermark to import into")
    }

    /// The version this store keeps for `key` of `map`, or `None` when it
    /// keeps none for the key (version 0).
    ///
    /// The default refuses, like
    /// [`import_applied_watermarks`](MapDataStore::import_applied_watermarks):
    /// a WAL is opened only over a store that keeps watermarks, and such a
    /// store must answer this, so replay can never run with its gate silently
    /// off (`TG-WAL-015`).
    ///
    /// # Errors
    ///
    /// A store that keeps no record version; a store error; a malformed
    /// version row.
    async fn load_version(&self, map: &str, key: &str) -> anyhow::Result<Option<KeyVersion>> {
        let _ = (map, key);
        anyhow::bail!("this store keeps no record version")
    }

    /// Drops every record version at or below its WAL partition's applied
    /// watermark in `watermarks` (indexed by partition), and returns how many
    /// it dropped. No frame at or below the watermark is replayed, so such a
    /// version is never read by a decision.
    ///
    /// Synchronous, like
    /// [`durable_applied_watermarks`](MapDataStore::durable_applied_watermarks):
    /// the WAL calls it off the runtime workers. The default drops nothing: a
    /// store keeping no version has none to drop.
    ///
    /// # Errors
    ///
    /// A store error.
    fn reclaim_record_versions(&self, watermarks: &[u64]) -> anyhow::Result<u64> {
        let _ = watermarks;
        Ok(0)
    }

    /// Forgets stamps of removes that are too old, or too many in one map, as
    /// of the wall clock `now_ms`, and returns how many it dropped. One call
    /// does a bounded part of the work and the next one goes on from there.
    ///
    /// Synchronous, and called by the WAL off the runtime workers, as
    /// [`reclaim_record_versions`](MapDataStore::reclaim_record_versions). The
    /// default drops nothing, for a store that keeps no stamp.
    ///
    /// # Errors
    ///
    /// A store error, or a stored stamp that does not decode.
    fn reclaim_removed(&self, now_ms: u64) -> anyhow::Result<u64> {
        let _ = now_ms;
        Ok(0)
    }

    /// The applied WAL watermarks, made durable before they are returned: the
    /// rows are taken first, then the store is synced unless every commit that
    /// had returned at the take is already covered by a durable point, and
    /// only then returned (`TG-WAL-003`). A collection bound or a rollback
    /// hint may rest only on what this returns, never on a read made before a
    /// sync, because a commit could land between such a sync and the read.
    ///
    /// Synchronous and possibly slow (an engine sync): the WAL calls it off
    /// the runtime workers. The default is
    /// [`applied_watermarks`](MapDataStore::applied_watermarks), for a store
    /// whose commits are durable when they return.
    ///
    /// A store that forwards `applied_watermarks` to another store must
    /// forward this method, [`commit_durability`](MapDataStore::commit_durability)
    /// and [`wal_attached`](MapDataStore::wal_attached) too.
    ///
    /// # Errors
    ///
    /// A failed read, as for `applied_watermarks`; a failed sync, wrapped in
    /// [`StoreSyncFailed`].
    fn durable_applied_watermarks(&self) -> anyhow::Result<Option<AppliedWatermarks>> {
        self.applied_watermarks()
    }

    /// How far this store's commits are durable, read without taking its
    /// commit lock, so a caller on the client-sync path never waits on a
    /// pass's engine write (`TG-WB-001`). `None`, the default, means every
    /// commit is durable when it returns.
    fn commit_durability(&self) -> Option<CommitDurability> {
        None
    }

    /// Called once by a WAL opened over this store, after its open checks
    /// succeeded. The default ignores it.
    fn wal_attached(&self) {}

    /// The prune boundary this store holds durably: one past the highest
    /// epoch whose tombstones a prune took, 1 while none did (`TG-OR-010`).
    /// `None` when the store holds none, which is what a store that keeps no
    /// boundary answers.
    ///
    /// # Errors
    ///
    /// A store error.
    fn prune_boundary(&self) -> anyhow::Result<Option<u64>> {
        Ok(None)
    }

    /// Raises the prune boundary to `boundary`; the value is durable once the
    /// call has returned `Ok`. At or below the value the store holds durably
    /// the call writes nothing, so the boundary never goes down.
    ///
    /// Synchronous and possibly slow (an engine sync). The default keeps
    /// nothing: a store that lives in memory loses its records with the
    /// boundary.
    ///
    /// # Errors
    ///
    /// A store error: whether the value is durable is then unknown, and the
    /// caller must not prune under it.
    fn raise_prune_boundary(&self, boundary: u64) -> anyhow::Result<()> {
        let _ = boundary;
        Ok(())
    }
}

/// A test store that keeps applied WAL watermarks over a store `S` that keeps
/// none, so a WAL can be opened over `S` in the store mode the server runs.
///
/// The records of a commit go to `S` through its own `commit`, so whatever `S`
/// refuses, holds or gates behaves as it does without rows. The rows are held
/// only once the records returned `Ok`, and a row below the one held is
/// refused before any record is written, as the engine store does
/// (`TG-WAL-005`). `S` is reached through `Deref`. The witness methods keep
/// their defaults: only the write-behind store and one test spy implement them,
/// and a test guards that count.
///
/// It keeps record versions and `max_version` under the engine store's rules
/// (`TG-WAL-015`), so replay over it runs with its version gate on: a commit
/// writes a key's version only for a write above its WAL partition's watermark
/// after the commit, never below the version the key holds, and raises
/// `max_version` for every record it stores under a WAL — each only once the
/// records returned `Ok`.
#[cfg(test)]
pub(crate) struct WatermarkKeeping<S> {
    inner: S,
    /// Held across a whole commit, so no other commit can store a row
    /// between the check of this commit's rows and their store.
    commits: tokio::sync::Mutex<()>,
    rows: parking_lot::Mutex<AppliedWatermarks>,
    /// The version of each `(map, key)` a commit stored above its partition's
    /// watermark and the reclaim has not dropped yet.
    versions: parking_lot::Mutex<KeyVersions>,
    /// Maps a record was ever stored in: the maps the engine store would
    /// hold a registry id for. A remove of any other map stores nothing, so
    /// it writes no version and leaves `max_version` alone, as on the engine.
    maps: parking_lot::Mutex<std::collections::HashSet<String>>,
}

/// The record version of each `(map, key)`.
#[cfg(test)]
type KeyVersions = HashMap<(String, String), KeyVersion>;

/// The WAL partition the write-behind store frames `(map, key)` under:
/// `fnv1a("{map}:{key}") % 271`. The version row of a key is keyed by it, so a
/// version is reclaimed against the watermark of the partition its frames went to.
#[must_use]
pub fn wal_partition(map: &str, key: &str) -> u32 {
    fnv1a_hash(&format!("{map}:{key}")) % topgun_core::PARTITION_COUNT
}

#[cfg(test)]
impl<S> WatermarkKeeping<S> {
    /// Wraps `inner`, with no watermark imported yet, as a fresh engine store.
    pub(crate) fn new(inner: S) -> Self {
        Self {
            inner,
            commits: tokio::sync::Mutex::new(()),
            rows: parking_lot::Mutex::new(AppliedWatermarks {
                imported: false,
                import_pending: false,
                by_partition: vec![0; topgun_core::PARTITION_COUNT as usize],
                max_version: 0,
            }),
            versions: parking_lot::Mutex::new(HashMap::new()),
            maps: parking_lot::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// The versions `commit` writes, the highest sequence of a record it
    /// stores, and the maps it puts into, given the watermarks `next` it
    /// leaves; refused before anything is written when a version would go
    /// down.
    fn plan_versions<'c>(
        &self,
        commit: &FlushCommit<'c>,
        next: &[u64],
    ) -> anyhow::Result<(KeyVersions, u64, Vec<&'c str>)> {
        // The engine plans the map ids of a whole batch at once, so a remove
        // stores something when its map had an id or a put of the same commit
        // issues one.
        let put_maps: Vec<&str> = commit
            .writes
            .iter()
            .filter_map(|write| match write {
                StoreWrite::Put { map, .. } => Some(*map),
                StoreWrite::Remove { .. } => None,
            })
            .collect();
        let maps_with_id = |map: &str| put_maps.contains(&map) || self.maps.lock().contains(map);
        // The versions this commit writes, checked against what each key
        // holds before anything is written: a commit never lowers a key's
        // version. A write at or below its partition's watermark after this
        // commit writes none (no frame there is replayed) and so is not
        // compared; seq 0 means no WAL and writes none either.
        let mut version_writes = KeyVersions::new();
        let mut max_version = 0;
        {
            let held = self.versions.lock();
            for write in &commit.writes {
                let (map, key, seq, removed) = match write {
                    StoreWrite::Put { map, key, seq, .. } => (*map, *key, *seq, false),
                    StoreWrite::Remove { map, key, seq, .. } => (*map, *key, *seq, true),
                };
                if seq == 0 || (removed && !maps_with_id(map)) {
                    continue;
                }
                max_version = max_version.max(seq);
                if seq <= next[wal_partition(map, key) as usize] {
                    continue;
                }
                let id = (map.to_string(), key.to_string());
                if let Some(current) = version_writes.get(&id).or_else(|| held.get(&id)) {
                    if seq < current.seq {
                        anyhow::bail!(
                            "record version regression refused: {map}/{key} holds {}, the \
                             commit carries {seq}",
                            current.seq
                        );
                    }
                }
                version_writes.insert(id, KeyVersion { seq, removed });
            }
        }
        Ok((version_writes, max_version, put_maps))
    }

    /// Records that `map` holds a record id, once a write of it succeeded.
    fn stored_in(&self, map: &str, result: anyhow::Result<()>) -> anyhow::Result<()> {
        if result.is_ok() {
            self.maps.lock().insert(map.to_string());
        }
        result
    }
}

#[cfg(test)]
impl<S> std::ops::Deref for WatermarkKeeping<S> {
    type Target = S;

    fn deref(&self) -> &S {
        &self.inner
    }
}

#[cfg(test)]
#[async_trait]
impl<S: MapDataStore> MapDataStore for WatermarkKeeping<S> {
    async fn add(&self, map: &str, key: &str, value: &RecordValue, now: i64) -> anyhow::Result<()> {
        let result = self.inner.add(map, key, value, now).await;
        self.stored_in(map, result)
    }

    fn accepts_encoded(&self) -> bool {
        self.inner.accepts_encoded()
    }

    async fn add_encoded(
        &self,
        map: &str,
        key: &str,
        bytes: &[u8],
        now: i64,
    ) -> anyhow::Result<()> {
        let result = self.inner.add_encoded(map, key, bytes, now).await;
        self.stored_in(map, result)
    }

    fn scan_order(&self) -> Option<ScanOrder> {
        self.inner.scan_order()
    }

    async fn add_backup(
        &self,
        map: &str,
        key: &str,
        value: &RecordValue,
        now: i64,
    ) -> anyhow::Result<()> {
        let result = self.inner.add_backup(map, key, value, now).await;
        self.stored_in(map, result)
    }

    async fn remove(&self, map: &str, key: &str, now: i64) -> anyhow::Result<()> {
        self.inner.remove(map, key, now).await
    }

    async fn remove_backup(&self, map: &str, key: &str, now: i64) -> anyhow::Result<()> {
        self.inner.remove_backup(map, key, now).await
    }

    async fn load(&self, map: &str, key: &str) -> anyhow::Result<Option<RecordValue>> {
        self.inner.load(map, key).await
    }

    async fn load_slot(&self, map: &str, key: &str) -> anyhow::Result<Option<Loaded>> {
        self.inner.load_slot(map, key).await
    }

    async fn load_all(
        &self,
        map: &str,
        keys: &[String],
    ) -> anyhow::Result<Vec<(String, RecordValue)>> {
        self.inner.load_all(map, keys).await
    }

    async fn enumerate_leaves(
        &self,
        map: &str,
        is_backup: bool,
        sink: &mut dyn LeafSink,
    ) -> anyhow::Result<()> {
        self.inner.enumerate_leaves(map, is_backup, sink).await
    }

    async fn scan_values(
        &self,
        map: &str,
        is_backup: bool,
        max_batch_cost: u64,
    ) -> anyhow::Result<ScanBatch> {
        self.inner.scan_values(map, is_backup, max_batch_cost).await
    }

    async fn scan_values_batched(
        &self,
        map: &str,
        is_backup: bool,
        cursor: ScanCursor,
        max_batch_cost: u64,
    ) -> anyhow::Result<ScanBatch> {
        self.inner
            .scan_values_batched(map, is_backup, cursor, max_batch_cost)
            .await
    }

    async fn remove_all(&self, map: &str, keys: &[String]) -> anyhow::Result<()> {
        self.inner.remove_all(map, keys).await
    }

    async fn list_maps(&self) -> anyhow::Result<Vec<String>> {
        self.inner.list_maps().await
    }

    fn is_loadable(&self, key: &str) -> bool {
        self.inner.is_loadable(key)
    }

    fn pending_operation_count(&self) -> u64 {
        self.inner.pending_operation_count()
    }

    async fn soft_flush(&self) -> anyhow::Result<u64> {
        self.inner.soft_flush().await
    }

    fn assigned_write_sequence(&self) -> u64 {
        self.inner.assigned_write_sequence()
    }

    fn flushed_watermark(&self) -> u64 {
        self.inner.flushed_watermark()
    }

    async fn hard_flush(&self) -> anyhow::Result<()> {
        self.inner.hard_flush().await
    }

    fn is_null(&self) -> bool {
        self.inner.is_null()
    }

    fn classify_error(&self, err: &anyhow::Error) -> StoreErrorClass {
        self.inner.classify_error(err)
    }

    async fn commit(&self, commit: &FlushCommit<'_>) -> anyhow::Result<()> {
        let _commits = self.commits.lock().await;
        let mut next = self.rows.lock().by_partition.clone();
        for &(partition, sequence) in &commit.applied {
            let Some(slot) = next.get_mut(partition as usize) else {
                anyhow::bail!("applied watermark of WAL partition {partition} refused");
            };
            if sequence < *slot {
                anyhow::bail!(
                    "applied watermark regression refused: WAL partition {partition} holds \
                     {slot}, the commit carries {sequence}"
                );
            }
            *slot = sequence;
        }
        let (version_writes, max_version, put_maps) = self.plan_versions(commit, &next)?;
        // Replay hands its records over encoded whatever the store answers to
        // `accepts_encoded`; a store that does not accept them gets the value,
        // as replay frame by frame gave it.
        let decoded = commit
            .writes
            .iter()
            .map(|write| match write {
                StoreWrite::Put {
                    value: PutValue::Encoded(bytes),
                    ..
                } if !self.inner.accepts_encoded() => {
                    rmp_serde::from_slice::<RecordValue>(bytes).map(Some)
                }
                _ => Ok(None),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let writes = commit
            .writes
            .iter()
            .zip(&decoded)
            .map(|(write, decoded)| match (write, decoded) {
                (
                    StoreWrite::Put {
                        map,
                        key,
                        store_time,
                        seq,
                        ..
                    },
                    Some(value),
                ) => StoreWrite::Put {
                    map,
                    key,
                    value: PutValue::Value(value),
                    store_time: *store_time,
                    seq: *seq,
                },
                _ => write.clone(),
            })
            .collect();
        self.inner
            .commit(&FlushCommit {
                writes,
                applied: Vec::new(),
            })
            .await?;
        // Row by row, not the whole vector: an import that ran during the
        // await keeps every row this commit does not carry.
        let mut held = self.rows.lock();
        for &(partition, sequence) in &commit.applied {
            held.by_partition[partition as usize] = sequence;
        }
        // Raised only once the records returned `Ok`, as the engine store
        // raises it: a commit that failed stored no record, so it must not
        // move what the store reports as its highest version.
        held.max_version = held.max_version.max(max_version);
        drop(held);
        self.versions.lock().extend(version_writes);
        self.maps
            .lock()
            .extend(put_maps.into_iter().map(str::to_string));
        Ok(())
    }

    async fn load_version(&self, map: &str, key: &str) -> anyhow::Result<Option<KeyVersion>> {
        Ok(self
            .versions
            .lock()
            .get(&(map.to_string(), key.to_string()))
            .copied())
    }

    fn reclaim_record_versions(&self, watermarks: &[u64]) -> anyhow::Result<u64> {
        // Decided under the lock a commit stores its versions under, so a
        // version a commit has just raised above the watermark is kept.
        let mut versions = self.versions.lock();
        let before = versions.len();
        versions.retain(|(map, key), version| {
            watermarks
                .get(wal_partition(map, key) as usize)
                .is_none_or(|&watermark| version.seq > watermark)
        });
        Ok((before - versions.len()) as u64)
    }

    fn keeps_applied_watermarks(&self) -> bool {
        true
    }

    fn applied_watermarks(&self) -> anyhow::Result<Option<AppliedWatermarks>> {
        Ok(Some(self.rows.lock().clone()))
    }

    fn import_applied_watermarks(&self, rows: &[(u32, u64)]) -> anyhow::Result<()> {
        let mut held = self.rows.lock();
        if held.imported {
            anyhow::bail!("applied watermarks refused: the store has imported already");
        }
        let mut next = held.by_partition.clone();
        for &(partition, sequence) in rows {
            let Some(slot) = next.get_mut(partition as usize) else {
                anyhow::bail!("applied watermark of WAL partition {partition} refused");
            };
            // An absent row already means 0.
            if sequence > 0 {
                *slot = sequence;
            }
        }
        held.by_partition = next;
        held.imported = true;
        Ok(())
    }
}

/// A point-in-time snapshot of a map's coordinate-trie, held entirely in
/// memory after a single enumeration pass.
///
/// Methods on `MerkleSession` answer root, internal-node bucket, and leaf-key
/// queries from the already-materialised trie — no additional storage round
/// trips are needed per call. This avoids re-enumeration when a sync peer
/// drills down through multiple trie levels in one session.
///
/// Holds two independent trie views, one per CRDT kind (LWW and OR-Map). Each
/// is ONE flat trie over every key of that kind in the map — depth 3, addressed
/// by the lowercase hex of `fnv1a(key)`, whichever partition the key routes to
/// — which is the shape a client keeps, so the roots and buckets reported here
/// are directly comparable with the client's (TG-MRK-002). The per-partition
/// trees `MerkleSyncManager` maintains on the write path are not visible
/// through a session. The `root()` method returns the cross-kind combined root;
/// `buckets()` and `leaf_keys()` merge both tries at the requested path.
///
/// Created by [`DurableMerkleIndex::build_session`]; the caller is responsible
/// for deciding when to discard the snapshot (e.g. after the sync round-trip
/// completes or a write invalidates the root).
///
/// # Consistency contract: pins structure, not values
///
/// A session pins ONLY the trie STRUCTURE captured at build time:
/// - the per-path bucket hashes of each flat trie (`lww_nodes` / `ormap_nodes`),
/// - the leaf-KEY membership (`leaf_keys_by_path`), and
/// - the flat-trie roots (`lww_root` / `ormap_root`).
///
/// It deliberately does NOT pin per-leaf record VALUES. During a sync drill-down
/// the leaf-serving handlers fetch each record's bytes LIVE from the store
/// (a lazy `store.get` keyed by the pinned leaf key), so the value a peer
/// receives is always the newest durable value, not the one that contributed to
/// the pinned bucket hash. Holding only key membership keeps the snapshot's
/// memory cost proportional to the key set rather than the full value set.
///
/// This means a write landing BETWEEN the session build and a leaf fetch yields
/// a wire-level torn read: the bucket hash the peer verifies was folded from the
/// OLD leaf, while the served leaf carries the NEWER live value. The guarantee
/// THIS side provides is narrow and local: the leaf-serving handlers always hand
/// back the live durable value for a pinned key, never the stale value that fed
/// the pinned bucket hash.
///
/// That torn read is self-healing under the reconnect protocol the peer runs: a
/// peer uses the bucket hash only as a drill-down TRIGGER — it descends into the
/// subtree on a hash mismatch but never commits the hash as authoritative state —
/// and folds the served leaf in monotonically (LWW by timestamp; OR-Map by
/// tag/tombstone CRDT merge). Because the served bytes are the live store value,
/// the peer never commits a value the store does not hold, and any residual root
/// divergence is resolved on the next root compare. This convergence is a
/// property of that protocol, NOT an invariant enforced by this struct — a peer
/// that treated the bucket hash as authoritative state would not get it.
///
/// Flat-shape corollary: because the trie has the client's shape, a pinned
/// bucket can MATCH the peer's, and a match lets the peer skip that bucket's
/// whole subtree. A key written after the build under a matching bucket is
/// therefore not served this round either. Whoever conveys a covering epoch
/// alongside a round served from this session must bound that epoch to what
/// the snapshot can vouch for (TG-MRK-002): an epoch newer than the snapshot
/// would claim delivery of a change the peer was just allowed to skip.
///
/// One bounded-staleness corollary: a key created AFTER the build is absent from
/// the pinned `leaf_keys_by_path` and is not served this round; the peer learns
/// it on the next `SYNC_INIT`, whose fresh snapshot includes it. That is delayed
/// visibility, not divergence. Pinning per-leaf values here would buy nothing for
/// correctness while inflating the snapshot to the full value set.
pub struct MerkleSession {
    /// Pre-computed per-path bucket hashes of the flat LWW trie.
    /// `""` maps to the root-level children; each child path maps to its own
    /// children, for every internal node of the trie. A child absent from a
    /// map is absent from the trie: no entry carries a zero hash.
    pub(crate) lww_nodes: HashMap<String, HashMap<char, u32>>,
    /// Pre-computed per-path bucket hashes of the flat OR-Map trie, with the
    /// same layout as `lww_nodes`.
    pub(crate) ormap_nodes: HashMap<String, HashMap<char, u32>>,
    /// Root of the flat LWW trie over every LWW key of the map.
    pub(crate) lww_root: u32,
    /// Root of the flat OR-Map trie over every OR-Map key of the map.
    pub(crate) ormap_root: u32,
    /// Leaf key membership by hex-path prefix (depth-length) for `leaf_keys` queries.
    /// Key: hex-path of length `tree_depth`; value: record keys hashing to that path.
    pub(crate) leaf_keys_by_path: HashMap<String, Vec<String>>,
}

impl MerkleSession {
    /// Return the cross-kind root hash for the map.
    ///
    /// Folds the flat LWW root and the flat OR-Map root with `combine_hashes`
    /// into a single hash. Clients compare per kind, against `lww_root()` or
    /// `ormap_root()`; this combined value is a server-side summary of both.
    #[must_use]
    pub fn root(&self) -> u32 {
        topgun_core::hash::combine_hashes(&[self.lww_root, self.ormap_root])
    }

    /// Return the per-hex-bucket child hashes for the internal trie node at
    /// `path`.
    ///
    /// `path` encodes the route from the root to this node as a sequence of
    /// hex nibble characters, following the same convention as the core
    /// `MerkleTree::get_buckets` (e.g. `""` = root level, `"a"` = bucket `'a'`
    /// under root, `"a3"` = sub-bucket `'3'` under `'a'`). Returns a merged
    /// view of the two flat tries' children: a hex digit present in both kinds
    /// carries the `combine_hashes` fold of the two child hashes.
    /// Returns an empty map if the path does not exist in the snapshot.
    #[must_use]
    pub fn buckets(&self, path: &str) -> HashMap<char, u32> {
        let lww = self.lww_nodes.get(path).cloned().unwrap_or_default();
        let ormap = self.ormap_nodes.get(path).cloned().unwrap_or_default();
        // Merge: for chars that appear in both trees, combine their hashes.
        let mut merged: HashMap<char, Vec<u32>> = HashMap::new();
        for (c, h) in lww {
            merged.entry(c).or_default().push(h);
        }
        for (c, h) in ormap {
            merged.entry(c).or_default().push(h);
        }
        merged
            .into_iter()
            .map(|(c, hs)| (c, topgun_core::hash::combine_hashes(&hs)))
            .collect()
    }

    /// Return the root of the flat LWW trie only.
    ///
    /// This is the value a client's LWW trie root is compared against
    /// (TG-MRK-002).
    #[must_use]
    pub fn lww_root(&self) -> u32 {
        self.lww_root
    }

    /// Return the root of the flat OR-Map trie only.
    ///
    /// This is the value a client's OR-Map trie root is compared against
    /// (TG-MRK-002).
    #[must_use]
    pub fn ormap_root(&self) -> u32 {
        self.ormap_root
    }

    /// Return the record keys that are leaves under `path` in the trie.
    ///
    /// Used by the sync peer to confirm leaf-level membership without loading
    /// full record values. Returns an empty vec if the path has no leaves in
    /// the snapshot.
    #[must_use]
    pub fn leaf_keys(&self, path: &str) -> Vec<String> {
        self.leaf_keys_by_path
            .get(path)
            .cloned()
            .unwrap_or_default()
    }
}

/// Residency-independent Merkle index surface.
///
/// Implementations build a [`MerkleSession`] by enumerating durable leaves
/// from `store` for the given `map` (via [`MapDataStore::enumerate_leaves`]),
/// folding them into a coordinate-trie, and returning the opaque handle.
/// The caller drives the drill-down through `MerkleSession` methods without
/// touching storage again for that session.
///
/// Decoupling the snapshot build from the drill-down queries means the sync
/// handler can serve multiple `SYNC_STEP` messages from one enumeration pass,
/// and records that are persisted but not in-memory still contribute their
/// leaf hashes to the root — fixing the residency-coupling defect (TODO-530).
pub trait DurableMerkleIndex {
    /// Enumerate all durable leaves for `map` from `store` and materialise a
    /// point-in-time coordinate-trie snapshot as a [`MerkleSession`] handle.
    ///
    /// Callers should hold the returned session for the duration of one sync
    /// round-trip, then drop it. A new session should be built after any write
    /// to `map` to keep the snapshot consistent with the durable state.
    ///
    /// # Errors
    ///
    /// Returns any error surfaced by [`MapDataStore::enumerate_leaves`]. A
    /// failed or partial enumeration MUST NOT silently yield a session built
    /// over an incomplete leaf set — that would produce a wrong (yet
    /// plausible) root and let the sync handler answer with leaves that diverge
    /// from durable truth. The contract mirrors
    /// [`MerkleSyncManager::rebuild_from_datastore`](crate::storage::merkle_sync::MerkleSyncManager::rebuild_from_datastore):
    /// propagate, never degrade to wrong leaves.
    fn build_session(&self, map: &str, store: &dyn MapDataStore) -> anyhow::Result<MerkleSession>;
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::path::PathBuf;

    use proptest::prelude::*;
    use serde::{Deserialize, Serialize};
    use topgun_core::hash::fnv1a_hash;
    use topgun_core::hlc::Timestamp;
    use topgun_core::merkle::{MerkleTree, ORMapMerkleTree};
    use topgun_core::partition::hash_to_partition;
    use topgun_core::types::Value;

    use super::{
        check_map_name, merkle_leaf_hash, MapNameViolation, MerkleLeafKind, MAX_MAP_NAME_BYTES,
    };
    use crate::storage::record::{OrMapEntry, RecordValue};

    /// Pins `ScanOrder::KEY_BYTES`: a key's position is its UTF-8 bytes, a
    /// cursor's position is its bytes, and a cursor that is not UTF-8 cannot be
    /// a key-bytes cursor, so it fails with the text the write-behind scan
    /// reports (TG-WB-008).
    #[test]
    fn key_bytes_order_positions_are_the_key_bytes_and_reject_a_cursor_that_is_not_utf8() {
        use super::{ScanCursor, ScanOrder};

        let order = ScanOrder::KEY_BYTES;
        let rejected = (order.cursor_position)(&ScanCursor(vec![b'k', 0xFF]))
            .map_err(|error| error.to_string());

        assert_eq!(
            (
                order.name,
                (order.key_position)("k1\u{e9}"),
                (order.cursor_position)(&ScanCursor("k1\u{e9}".as_bytes().to_vec())).ok(),
            ),
            (
                "key-bytes",
                "k1\u{e9}".as_bytes().to_vec(),
                Some("k1\u{e9}".as_bytes().to_vec())
            ),
            "a key-bytes position is the key's UTF-8 bytes, and so is a cursor's"
        );
        assert!(
            rejected
                .as_ref()
                .is_err_and(|text| text.starts_with("scan cursor is not valid UTF-8:")),
            "a cursor that is not UTF-8 is refused with the scan's error text, got {rejected:?}"
        );
    }

    /// Pins the rule clause by clause, and the order between clauses
    /// (TG-NAME-001): a name violating a store-enforced clause AND the length
    /// bound must report the store-enforced one, because a store lets `TooLong`
    /// through and would otherwise write an over-long `…__backup` name into
    /// another map's backup table.
    #[test]
    fn check_map_name_clause_order_and_store_refusal() {
        assert_eq!(check_map_name(""), Err(MapNameViolation::Empty));
        assert_eq!(
            check_map_name("x__backup"),
            Err(MapNameViolation::ReservedBackupSuffix)
        );
        assert_eq!(check_map_name("a\0b"), Err(MapNameViolation::ContainsNul));

        let at_bound = "a".repeat(MAX_MAP_NAME_BYTES);
        assert_eq!(at_bound.len(), 512);
        assert_eq!(check_map_name(&at_bound), Ok(()));
        let over_bound = "a".repeat(MAX_MAP_NAME_BYTES + 1);
        assert_eq!(over_bound.len(), 513);
        assert_eq!(check_map_name(&over_bound), Err(MapNameViolation::TooLong));

        // No character class: `:` and the other characters the old identifier
        // pattern excluded are admitted.
        assert_eq!(check_map_name("notes:abc"), Ok(()));
        assert_eq!(check_map_name("user-profiles"), Ok(()));
        assert_eq!(check_map_name("users/profiles"), Ok(()));
        // The bound counts bytes of UTF-8, not characters.
        assert_eq!(check_map_name(&"\u{e9}".repeat(256)), Ok(()));
        assert_eq!(
            check_map_name(&"\u{e9}".repeat(257)),
            Err(MapNameViolation::TooLong)
        );
        // Only the suffix is reserved, and only as a suffix.
        assert_eq!(check_map_name("x__backup_data"), Ok(()));
        assert_eq!(check_map_name("mapr__x"), Ok(()));

        // Clause order: a store-enforced clause wins over the length bound.
        let long_backup = format!("{}__backup", "a".repeat(592));
        assert_eq!(long_backup.len(), 600);
        assert_eq!(
            check_map_name(&long_backup),
            Err(MapNameViolation::ReservedBackupSuffix)
        );
        let long_nul = format!("{}\0{}", "a".repeat(299), "b".repeat(300));
        assert_eq!(long_nul.len(), 600);
        assert_eq!(
            check_map_name(&long_nul),
            Err(MapNameViolation::ContainsNul)
        );
        // Clause order among the store-enforced clauses themselves.
        assert_eq!(
            check_map_name("a\0b__backup"),
            Err(MapNameViolation::ReservedBackupSuffix)
        );

        assert!(MapNameViolation::Empty.refused_by_store());
        assert!(MapNameViolation::ReservedBackupSuffix.refused_by_store());
        assert!(MapNameViolation::ContainsNul.refused_by_store());
        assert!(!MapNameViolation::TooLong.refused_by_store());

        // Each clause has its own human-readable text, with no line break in it.
        let texts: BTreeSet<String> = [
            MapNameViolation::Empty,
            MapNameViolation::ReservedBackupSuffix,
            MapNameViolation::ContainsNul,
            MapNameViolation::TooLong,
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(texts.len(), 4, "one distinct text per clause: {texts:?}");
        assert!(texts.iter().all(|t| !t.is_empty() && !t.contains('\n')));
    }

    /// What the ingress spends, per map name, deciding whether to admit it —
    /// `check_map_name` alone. Every client operation that names a map pays it
    /// once per name, so it is measured here on its own, undiluted by the rest
    /// of the dispatch.
    ///
    /// All three names are admissible, so each call runs every clause of the
    /// rule: an identifier name, a typical name outside the identifier class,
    /// and the longest name the rule admits.
    ///
    /// A measurement, not a verdict: it asserts nothing about speed and is kept
    /// out of the default run.
    #[test]
    #[ignore = "measurement: run with --ignored --nocapture"]
    fn map_name_cost_ingest_check() {
        use std::hint::black_box;
        use std::time::Instant;

        const CALLS: u32 = 1_000_000;
        const REPEATS: usize = 5;

        let long_name = format!("-{}", "a".repeat(MAX_MAP_NAME_BYTES - 1));
        let cases = [
            ("users", "users"),
            ("todo/<uuid>", "todo/123e4567-e89b-12d3-a456-426614174000"),
            ("512-byte name", long_name.as_str()),
        ];

        for (label, name) in cases {
            assert_eq!(check_map_name(name), Ok(()), "{label} must be admissible");
            let mut ns_per_call: Vec<f64> = (0..REPEATS)
                .map(|_| {
                    let started = Instant::now();
                    for _ in 0..CALLS {
                        black_box(check_map_name(black_box(name)).is_ok());
                    }
                    started.elapsed().as_secs_f64() * 1e9 / f64::from(CALLS)
                })
                .collect();
            ns_per_call.sort_by(f64::total_cmp);
            let median = ns_per_call[REPEATS / 2];
            eprintln!(
                "map_name_cost_ingest_check {label} ({} bytes): median {median:.1} ns/call \
                 over {CALLS} calls x {REPEATS} repeats; repeats = {ns_per_call:.1?}",
                name.len()
            );
        }
    }

    /// The OR-Map leaf formula exactly as it was first written — joined tag sets
    /// fed to one `format!` — kept verbatim as the oracle any cheaper rewrite of
    /// `merkle_leaf_hash`'s OR arm must reproduce bit for bit (TG-MRK-001: a
    /// rebuilt root must equal the live one, so the formula can never drift).
    fn oracle_or_leaf_hash(
        key: &str,
        records: &[OrMapEntry],
        tombstones: &[String],
    ) -> Option<u32> {
        // An OR slot with no live tags and no tombstones has no leaf (TG-MRK-001 presence rule).
        if records.is_empty() && tombstones.is_empty() {
            return None;
        }
        let mut tags: Vec<&str> = records.iter().map(|r| r.tag.as_str()).collect();
        tags.sort_unstable();
        let joined = tags.join("|");
        let mut tomb_tags: Vec<&str> = tombstones.iter().map(String::as_str).collect();
        tomb_tags.sort_unstable();
        let joined_tombs = tomb_tags.join("|");
        Some(fnv1a_hash(&format!("key:{key}|{joined}#{joined_tombs}")))
    }

    fn entry(tag: String) -> OrMapEntry {
        OrMapEntry {
            value: Value::Null,
            tag,
            timestamp: Timestamp {
                millis: 1_700_000_000_000,
                counter: 0,
                node_id: "node-a".to_string(),
            },
            ttl_ms: None,
        }
    }

    fn or_hash(key: &str, records: Vec<OrMapEntry>, tombstones: Vec<String>) -> Option<u32> {
        match merkle_leaf_hash(
            key,
            &RecordValue::OrMap {
                records,
                tombstones,
            },
        ) {
            Some((MerkleLeafKind::OrMap, h)) => Some(h),
            None => None,
            Some(other) => {
                panic!("an OrMap value must never yield a non-OrMap leaf, got {other:?}")
            }
        }
    }

    /// Tags drawn from two pools: a wide one (the separators `|` and `#`, a
    /// non-ASCII BMP code point, an astral one) and a tiny one, so duplicate tags
    /// and separator-only tags occur often rather than by luck.
    fn tag_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z0-9:|#\u{e9}\u{3a9}\u{1F600}\u{10FFFF}]{0,8}",
            "[a|#\u{1F600}]{0,2}",
        ]
    }

    fn set_and_shuffle() -> impl Strategy<Value = (Vec<String>, Vec<String>)> {
        prop::collection::vec(tag_strategy(), 0..12)
            .prop_flat_map(|v| (Just(v.clone()), Just(v).prop_shuffle()))
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        /// The OR leaf hash equals the oracle formula for every input, including
        /// empty tag and/or tombstone sets (no leaf when both are empty),
        /// separator characters inside tags,
        /// duplicate tags and multi-byte code points; and it is independent of
        /// the input order of `records` and of `tombstones` (TG-MRK-001).
        #[test]
        fn or_leaf_hash_matches_oracle_and_ignores_input_order(
            key in "[a-z|#\u{e9}\u{1F600}]{0,6}",
            (tags, tags_shuffled) in set_and_shuffle(),
            (tombs, tombs_shuffled) in set_and_shuffle(),
        ) {
            let records: Vec<OrMapEntry> = tags.iter().cloned().map(entry).collect();
            let expected = oracle_or_leaf_hash(&key, &records, &tombs);
            let hash = or_hash(&key, records, tombs);
            prop_assert_eq!(hash, expected, "leaf hash drifted from the formula");

            let shuffled: Vec<OrMapEntry> = tags_shuffled.into_iter().map(entry).collect();
            prop_assert_eq!(
                or_hash(&key, shuffled, tombs_shuffled),
                hash,
                "leaf hash depends on input order"
            );
        }
    }

    /// An OR slot with no live tags and no tombstones has no leaf (TG-MRK-001
    /// presence rule): a client drops such a key from its tree, so a server
    /// leaf for it would keep the two roots apart for every map that ever
    /// emptied and pruned a key.
    #[test]
    fn empty_or_slot_yields_no_leaf() {
        let empty = RecordValue::OrMap {
            records: Vec::new(),
            tombstones: Vec::new(),
        };
        assert_eq!(
            merkle_leaf_hash("k", &empty),
            None,
            "an OR slot with no live tags and no tombstones must not contribute a leaf"
        );
    }

    fn tags(items: &[&str]) -> Vec<String> {
        items.iter().map(|tag| (*tag).to_string()).collect()
    }

    /// The leaf of key `"k"` for the given live and tombstone tags.
    fn or_leaf_of(live: &[&str], tombstones: &[&str]) -> Option<u32> {
        or_hash(
            "k",
            tags(live).into_iter().map(entry).collect(),
            tags(tombstones),
        )
    }

    /// KNOWN LIMITATION (TG-MRK-001): tags are hashed verbatim and joined by
    /// `|`, so one live tag containing `|` is indistinguishable from the two
    /// tags it splits into. Equal leaves for different tag sets are possible
    /// only when a tag carries a separator character; nothing rejects such a
    /// tag today, so this pins the collision as it stands instead of leaving it
    /// to be rediscovered. The literal is the same one the TypeScript client
    /// pins for the same inputs.
    #[test]
    fn or_leaf_tag_containing_pipe_collides_with_the_split_tags() {
        let joined = or_leaf_of(&["a|b"], &[]);
        let split = or_leaf_of(&["a", "b"], &[]);

        assert_eq!(
            joined, split,
            "a tag containing `|` hashes like the tags it splits into"
        );
        assert_eq!(joined, Some(473_285_503));
    }

    /// KNOWN LIMITATION (TG-MRK-001): `#` separates the live tags from the
    /// tombstones, so a `#` inside a tag can move where that boundary appears
    /// to be: live `a#b` with tombstone `c` hashes like live `a` with tombstone
    /// `b#c`, although one side holds `a#b` live and the other never saw it.
    ///
    /// A set whose tags are all free of `#` hashes a string with exactly one
    /// `#`, and a tag containing `#` adds another, so this collision needs a
    /// `#` in a tag on BOTH sides — it cannot be produced against a peer whose
    /// tags are clean. The second half pins that: live `a#b` with no tombstone
    /// does not collide with live `a` plus tombstone `b`.
    #[test]
    fn or_leaf_tag_containing_hash_collides_with_hash_in_a_tombstone() {
        let hash_in_live = or_leaf_of(&["a#b"], &["c"]);
        let hash_in_tombstone = or_leaf_of(&["a"], &["b#c"]);

        assert_eq!(
            hash_in_live, hash_in_tombstone,
            "a `#` inside a tag moves the live/tombstone boundary"
        );
        assert_eq!(hash_in_live, Some(2_457_121_691));

        let hash_tag_alone = or_leaf_of(&["a#b"], &[]);
        let clean_tag_and_tombstone = or_leaf_of(&["a"], &["b"]);

        assert_ne!(
            hash_tag_alone, clean_tag_and_tombstone,
            "a tag containing `#` must not collide with separator-free tags"
        );
        assert_eq!(hash_tag_alone, Some(902_949_562));
        assert_eq!(clean_tag_and_tombstone, Some(3_821_700_797));
    }

    /// Two orderings the client must reproduce exactly (TG-MRK-001), pinned as
    /// literals shared with the TypeScript suite: a tag that is a prefix of
    /// another sorts first, and after a shared prefix an astral character sorts
    /// AFTER a high BMP one. The second is where code-point order (UTF-8 bytes,
    /// used here) and UTF-16 code-unit order (a naive client sort) disagree, so
    /// each case also shows that the opposite order hashes differently — else
    /// the literal would not distinguish the two sorts.
    #[test]
    fn or_leaf_sort_cases_prefix_pair_and_shared_prefix_then_astral() {
        let prefix_pair = or_leaf_of(&["ab", "abc"], &[]);
        assert_eq!(prefix_pair, or_leaf_of(&["abc", "ab"], &[]));
        assert_eq!(prefix_pair, Some(1_482_261_199));
        assert_eq!(prefix_pair, Some(fnv1a_hash("key:k|ab|abc#")));
        assert_ne!(prefix_pair, Some(fnv1a_hash("key:k|abc|ab#")));

        let astral = "p\u{10000}";
        let high_bmp = "p\u{FF61}";
        let astral_pair = or_leaf_of(&[astral, high_bmp], &[]);
        assert_eq!(astral_pair, or_leaf_of(&[high_bmp, astral], &[]));
        assert_eq!(astral_pair, Some(2_938_983_567));
        assert_eq!(
            astral_pair,
            Some(fnv1a_hash("key:k|p\u{FF61}|p\u{10000}#")),
            "the high BMP tag sorts before the astral one"
        );
        assert_ne!(
            astral_pair,
            Some(fnv1a_hash("key:k|p\u{10000}|p\u{FF61}#")),
            "UTF-16 code-unit order would put the astral tag first"
        );
    }

    /// The cross-language golden vector file (TG-MRK-001). Rust is the canonical
    /// producer of every derived field; the TypeScript suite asserts against the
    /// same file, so the two implementations cannot drift apart silently.
    ///
    /// Field order is the on-disk order, and unknown fields are rejected so a
    /// regeneration can never silently drop an input it does not model.
    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct VectorFile {
        version: u32,
        or_leaf: Vec<OrLeafCase>,
        lww_leaf: Vec<LwwLeafCase>,
        flat_trie: Vec<FlatTrieCase>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct OrLeafCase {
        name: String,
        key: String,
        records: Vec<OrRecordCase>,
        tombstones: Vec<String>,
        /// `None` (JSON `null`) means the slot has no leaf.
        expected: Option<u32>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct OrRecordCase {
        tag: String,
        value: serde_json::Value,
        /// TTL never reaches the leaf (TG-TTL-001): the TypeScript side proves it
        /// on its entries, and the slot built here carries the case's `ttl_ms` on
        /// its entries as the server stores it, so this side proves it too.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct LwwLeafCase {
        name: String,
        key: String,
        millis: u64,
        counter: u32,
        node_id: String,
        expected: u32,
    }

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct FlatTrieCase {
        name: String,
        kind: String,
        leaves: Vec<FlatTrieLeaf>,
        expected_root: u32,
        /// Path (`""` and every depth-1 path present) to child hashes. Sorted
        /// maps keep the regenerated file stable and its diffs readable.
        expected_buckets: BTreeMap<String, BTreeMap<String, u32>>,
    }

    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct FlatTrieLeaf {
        key: String,
        leaf_hash: u32,
        /// Recorded so the partition spread of a case can be checked by reading
        /// the file alone.
        partition: u32,
    }

    const REGEN_ENV: &str = "TOPGUN_REGEN_MERKLE_VECTORS";

    fn vectors_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../core-rust/tests/fixtures/merkle_vectors.json")
    }

    fn load_vectors() -> VectorFile {
        let path = vectors_path();
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        let file: VectorFile = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("cannot parse {}: {e}", path.display()));
        assert_eq!(file.version, 1, "unknown merkle vector schema version");
        file
    }

    fn regen_requested() -> bool {
        std::env::var(REGEN_ENV).as_deref() == Ok("1")
    }

    /// Rewrites the derived fields of one section. The file is re-read right
    /// here, not reused from the start of the test, because the three pin tests
    /// share it: a stale copy would undo another section's regeneration.
    fn rewrite_vectors(apply: impl FnOnce(&mut VectorFile)) {
        let mut file = load_vectors();
        apply(&mut file);
        let mut out = serde_json::to_string_pretty(&file).expect("vector file serializes");
        out.push('\n');
        let path = vectors_path();
        std::fs::write(&path, out)
            .unwrap_or_else(|e| panic!("cannot write {}: {e}", path.display()));
    }

    /// The value never reaches the leaf, but the slot is built with the case's
    /// real value so the pin exercises the same shape of record the server holds.
    fn value_from_json(json: &serde_json::Value) -> Value {
        match json {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(*b),
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(i) => Value::Int(i),
                None => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            serde_json::Value::String(s) => Value::String(s.clone()),
            serde_json::Value::Array(items) => {
                Value::Array(items.iter().map(value_from_json).collect())
            }
            serde_json::Value::Object(fields) => Value::Map(
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), value_from_json(v)))
                    .collect(),
            ),
        }
    }

    fn or_case_leaf(case: &OrLeafCase) -> Option<u32> {
        let records = case
            .records
            .iter()
            .map(|r| OrMapEntry {
                value: value_from_json(&r.value),
                ttl_ms: r.ttl_ms,
                ..entry(r.tag.clone())
            })
            .collect();
        let slot = RecordValue::OrMap {
            records,
            tombstones: case.tombstones.clone(),
        };
        match merkle_leaf_hash(&case.key, &slot) {
            Some((MerkleLeafKind::OrMap, hash)) => Some(hash),
            None => None,
            Some(other) => {
                panic!("an OrMap value must never yield a non-OrMap leaf, got {other:?}")
            }
        }
    }

    /// Every OR leaf vector equals the canonical `merkle_leaf_hash` OR arm,
    /// with `null` standing for "no leaf" (TG-MRK-001).
    #[test]
    fn merkle_vectors_or_leaf_cases_match_canonical_leaf() {
        let file = load_vectors();
        let computed: Vec<Option<u32>> = file.or_leaf.iter().map(or_case_leaf).collect();

        if regen_requested() {
            rewrite_vectors(|fresh| {
                assert_eq!(fresh.or_leaf.len(), computed.len(), "orLeaf cases changed");
                for (case, leaf) in fresh.or_leaf.iter_mut().zip(&computed) {
                    case.expected = *leaf;
                }
            });
            return;
        }

        // Collected rather than asserted one by one, so a single run names every
        // case that disagrees instead of stopping at the first.
        let mismatches: Vec<String> = file
            .or_leaf
            .iter()
            .zip(&computed)
            .enumerate()
            .filter(|(_, (case, leaf))| case.expected != **leaf)
            .map(|(index, (case, leaf))| {
                format!(
                    "orLeaf[{index}] `{}` (key {:?}): vector expects {:?}, merkle_leaf_hash returned {:?}",
                    case.name, case.key, case.expected, leaf
                )
            })
            .collect();
        assert!(
            mismatches.is_empty(),
            "{} orLeaf vector(s) disagree with the canonical leaf:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }

    fn lww_case_leaf(case: &LwwLeafCase) -> u32 {
        let record = RecordValue::Lww {
            value: Value::Null,
            timestamp: Timestamp {
                millis: case.millis,
                counter: case.counter,
                node_id: case.node_id.clone(),
            },
            ttl_ms: None,
        };
        match merkle_leaf_hash(&case.key, &record) {
            Some((MerkleLeafKind::Lww, hash)) => hash,
            other => panic!("an Lww value must yield an Lww leaf, got {other:?}"),
        }
    }

    /// Every LWW leaf vector equals the canonical `merkle_leaf_hash` LWW arm
    /// (TG-MRK-001).
    #[test]
    fn merkle_vectors_lww_leaf_cases_match_canonical_leaf() {
        let file = load_vectors();
        let computed: Vec<u32> = file.lww_leaf.iter().map(lww_case_leaf).collect();

        if regen_requested() {
            rewrite_vectors(|fresh| {
                assert_eq!(
                    fresh.lww_leaf.len(),
                    computed.len(),
                    "lwwLeaf cases changed"
                );
                for (case, leaf) in fresh.lww_leaf.iter_mut().zip(&computed) {
                    case.expected = *leaf;
                }
            });
            return;
        }

        let mismatches: Vec<String> = file
            .lww_leaf
            .iter()
            .zip(&computed)
            .enumerate()
            .filter(|(_, (case, leaf))| case.expected != **leaf)
            .map(|(index, (case, leaf))| {
                format!(
                    "lwwLeaf[{index}] `{}` (key {:?}): vector expects {}, merkle_leaf_hash returned {leaf}",
                    case.name, case.key, case.expected
                )
            })
            .collect();
        assert!(
            mismatches.is_empty(),
            "{} lwwLeaf vector(s) disagree with the canonical leaf:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }

    /// Bucket maps are compared with zero-hash children dropped on both sides:
    /// an emptied child keeps a zero hash as residue, and the protocol reads a
    /// missing child as zero, so the two are the same bucket.
    fn normalised_buckets(buckets: &HashMap<char, u32>) -> BTreeMap<String, u32> {
        buckets
            .iter()
            .filter(|(_, hash)| **hash != 0)
            .map(|(child, hash)| (child.to_string(), *hash))
            .collect()
    }

    /// What ONE flat trie over a case's leaves reports: its root, and the
    /// buckets at `""` and at every depth-1 path present.
    struct FlatTrieView {
        root: u32,
        buckets: BTreeMap<String, BTreeMap<String, u32>>,
    }

    fn flat_trie_view(case: &FlatTrieCase) -> FlatTrieView {
        match case.kind.as_str() {
            "lww" => {
                let mut tree = MerkleTree::default_depth();
                for leaf in &case.leaves {
                    tree.update(&leaf.key, leaf.leaf_hash);
                }
                view_of(tree.get_root_hash(), |path| tree.get_buckets(path))
            }
            "or" => {
                let mut tree = ORMapMerkleTree::default_depth();
                for leaf in &case.leaves {
                    tree.update(&leaf.key, leaf.leaf_hash);
                }
                view_of(tree.get_root_hash(), |path| tree.get_buckets(path))
            }
            other => panic!("flatTrie `{}`: unknown kind {other:?}", case.name),
        }
    }

    fn view_of(root: u32, buckets_at: impl Fn(&str) -> HashMap<char, u32>) -> FlatTrieView {
        let top = normalised_buckets(&buckets_at(""));
        let mut buckets = BTreeMap::new();
        for child in top.keys() {
            buckets.insert(child.clone(), normalised_buckets(&buckets_at(child)));
        }
        buckets.insert(String::new(), top);
        FlatTrieView { root, buckets }
    }

    fn normalised_expected(case: &FlatTrieCase) -> BTreeMap<String, BTreeMap<String, u32>> {
        case.expected_buckets
            .iter()
            .map(|(path, children)| {
                let kept = children
                    .iter()
                    .filter(|(_, hash)| **hash != 0)
                    .map(|(child, hash)| (child.clone(), *hash))
                    .collect();
                (path.clone(), kept)
            })
            .collect()
    }

    /// Every flat-trie vector equals the root and buckets of ONE core-rust trie
    /// folding the case's leaves, whatever partitions the keys hash to
    /// (TG-MRK-001). A case whose keys share fewer than three partitions could
    /// not tell a flat trie from a per-partition aggregate, so it is rejected.
    #[test]
    fn merkle_vectors_flat_trie_cases_match_single_trie_reference() {
        let file = load_vectors();
        assert!(
            file.flat_trie.iter().any(|c| c.kind == "lww")
                && file.flat_trie.iter().any(|c| c.kind == "or"),
            "flatTrie needs at least one lww and one or case"
        );

        let partitions: Vec<Vec<u32>> = file
            .flat_trie
            .iter()
            .map(|case| {
                case.leaves
                    .iter()
                    .map(|l| hash_to_partition(&l.key))
                    .collect()
            })
            .collect();
        for (case, case_partitions) in file.flat_trie.iter().zip(&partitions) {
            let distinct: BTreeSet<u32> = case_partitions.iter().copied().collect();
            assert!(
                case.leaves.len() >= 6 && distinct.len() >= 3,
                "flatTrie `{}` must hold at least 6 keys over at least 3 distinct partitions, \
                 got {} keys over partitions {distinct:?}",
                case.name,
                case.leaves.len()
            );
        }
        let views: Vec<FlatTrieView> = file.flat_trie.iter().map(flat_trie_view).collect();

        if regen_requested() {
            rewrite_vectors(|fresh| {
                assert_eq!(fresh.flat_trie.len(), views.len(), "flatTrie cases changed");
                for ((case, view), case_partitions) in
                    fresh.flat_trie.iter_mut().zip(views).zip(&partitions)
                {
                    assert_eq!(
                        case.leaves.len(),
                        case_partitions.len(),
                        "flatTrie leaves changed"
                    );
                    for (leaf, partition) in case.leaves.iter_mut().zip(case_partitions) {
                        leaf.partition = *partition;
                    }
                    case.expected_root = view.root;
                    case.expected_buckets = view.buckets;
                }
            });
            return;
        }

        let mut mismatches: Vec<String> = Vec::new();
        for ((case, view), case_partitions) in file.flat_trie.iter().zip(&views).zip(&partitions) {
            for (leaf, partition) in case.leaves.iter().zip(case_partitions) {
                if leaf.partition != *partition {
                    mismatches.push(format!(
                        "flatTrie `{}` key {:?}: vector records partition {}, hash_to_partition returned {partition}",
                        case.name, leaf.key, leaf.partition
                    ));
                }
            }
            if case.expected_root != view.root {
                mismatches.push(format!(
                    "flatTrie `{}`: vector expects root {}, single trie returned {}",
                    case.name, case.expected_root, view.root
                ));
            }
            let expected = normalised_expected(case);
            if expected != view.buckets {
                mismatches.push(format!(
                    "flatTrie `{}`: vector expects buckets {expected:?}, single trie returned {:?}",
                    case.name, view.buckets
                ));
            }
        }
        assert!(
            mismatches.is_empty(),
            "{} flatTrie vector field(s) disagree with the single-trie reference:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }

    /// Bytes one `merkle_leaf_hash` call allocates on an OR slot of `n` records
    /// with 29-char distinct tags and no tombstones.
    #[cfg(feature = "count-alloc")]
    fn leaf_hash_bytes(n: usize) -> u64 {
        let records: Vec<OrMapEntry> = (0..n).map(|i| entry(format!("{i:020}:0:node-a"))).collect();
        let value = RecordValue::OrMap {
            records,
            tombstones: Vec::new(),
        };
        let before = stats_alloc::INSTRUMENTED_SYSTEM.stats().bytes_allocated;
        let leaf = merkle_leaf_hash("k", &value);
        let after = stats_alloc::INSTRUMENTED_SYSTEM.stats().bytes_allocated;
        std::hint::black_box(leaf);
        (after - before) as u64
    }

    /// The OR leaf hash allocates only the tag sort buffer: with no tombstones the
    /// tombstone buffer is empty and allocates nothing, so the whole call stays
    /// within `n * size_of::<&str>() + 64` bytes — no joined tag string, no
    /// formatted leaf string.
    ///
    /// A local allocation proof, not a CI guard: CI never enables `count-alloc`,
    /// and the counters are process-global, so it is meaningful only when run
    /// alone and single-threaded:
    /// `cargo test --release -p topgun-server --lib --features count-alloc -- --ignored --test-threads=1 count_alloc_`
    #[cfg(feature = "count-alloc")]
    #[test]
    #[ignore = "local allocation proof: run single-threaded under count-alloc"]
    fn count_alloc_leaf_hash() {
        let readings: Vec<(usize, u64, u64)> = [1_000_usize, 10_000]
            .into_iter()
            .map(|n| {
                let bound = (n * std::mem::size_of::<&str>() + 64) as u64;
                (n, leaf_hash_bytes(n), bound)
            })
            .collect();
        for (n, bytes, bound) in &readings {
            println!("count_alloc_leaf_hash N={n} bytes_allocated={bytes} bound={bound}");
        }
        for (n, bytes, bound) in readings {
            assert!(
                bytes <= bound,
                "N={n}: merkle_leaf_hash allocated {bytes} bytes, bound {bound}"
            );
        }
    }
}

/// Byte identity and rollback decoding of the record value's `ttl_ms`
/// (TG-TTL-001), beside the golden vectors above: a value without a TTL encodes
/// to exactly the bytes it encoded to before the field existed, and the shapes
/// of that earlier binary (frozen copies below) still decode a stored row, a
/// `Store` frame and an `OrDelta::Add` frame that carry `ttlMs` (the last one
/// in `storage::expiry`'s durability proofs).
#[cfg(test)]
pub(crate) mod ttl_bytes {
    use serde::{Deserialize, Serialize};
    use topgun_core::hlc::Timestamp;
    use topgun_core::types::Value;

    use crate::storage::record::{OrMapEntry, RecordValue};
    use crate::storage::wal::{WalEntry, WalOp, WalStorePayload};

    // Frozen copies of the value and WAL shapes as they were before `ttl_ms`
    // existed. They must never follow later changes to the real types: they
    // stand for the binary a node may be rolled back to. The frame-op copy is
    // named apart from the real op type so that the WAL's delta-frame belts
    // (TG-OR-003), which look for the real type's delta variant by name, keep
    // meaning the real type.

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) enum BaseRecordValue {
        Lww {
            value: Value,
            timestamp: Timestamp,
        },
        OrMap {
            records: Vec<BaseOrMapEntry>,
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            tombstones: Vec<String>,
        },
        OrTombstones {
            tags: Vec<String>,
        },
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct BaseOrMapEntry {
        pub(crate) value: Value,
        pub(crate) tag: String,
        pub(crate) timestamp: Timestamp,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    pub(crate) enum BaseWalStorePayload {
        Record(BaseRecordValue),
        Legacy(Value),
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) enum BaseOrDelta {
        Add {
            entry: BaseOrMapEntry,
        },
        Remove {
            tag: String,
        },
        Prune {
            #[serde(default, skip_serializing_if = "Vec::is_empty")]
            tags: Vec<String>,
        },
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) enum EarlierFrameOp {
        Store { value: BaseWalStorePayload },
        Remove,
        OrDelta { delta: BaseOrDelta },
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct BaseWalEntry {
        pub(crate) map: String,
        pub(crate) key: String,
        pub(crate) op: EarlierFrameOp,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        pub(crate) timestamp: Option<Timestamp>,
        pub(crate) sequence: u64,
    }

    fn ts() -> Timestamp {
        Timestamp {
            millis: 1_700_000_000_000,
            counter: 7,
            node_id: "node-a".to_string(),
        }
    }

    fn lww(ttl_ms: Option<u64>) -> RecordValue {
        RecordValue::Lww {
            value: Value::String("v".to_string()),
            timestamp: ts(),
            ttl_ms,
        }
    }

    fn entry(tag: &str, ttl_ms: Option<u64>) -> OrMapEntry {
        OrMapEntry {
            value: Value::Int(1),
            tag: tag.to_string(),
            timestamp: ts(),
            ttl_ms,
        }
    }

    fn slot(ttl_ms: Option<u64>) -> RecordValue {
        RecordValue::OrMap {
            records: vec![entry("a", ttl_ms), entry("b", ttl_ms)],
            tombstones: vec!["gone".to_string()],
        }
    }

    fn base_entry(tag: &str) -> BaseOrMapEntry {
        BaseOrMapEntry {
            value: Value::Int(1),
            tag: tag.to_string(),
            timestamp: ts(),
        }
    }

    fn base_lww() -> BaseRecordValue {
        BaseRecordValue::Lww {
            value: Value::String("v".to_string()),
            timestamp: ts(),
        }
    }

    fn base_slot() -> BaseRecordValue {
        BaseRecordValue::OrMap {
            records: vec![base_entry("a"), base_entry("b")],
            tombstones: vec!["gone".to_string()],
        }
    }

    /// `rmp_serde::to_vec_named` of `lww(None)`, as the binary before `ttl_ms`
    /// wrote it: `{"lww": {"value": {"String": "v"}, "timestamp": {...}}}`.
    const LWW_WITHOUT_TTL_NAMED: &str = "81a36c777782a576616c756581a6537472696e67a176a974696d657374616d7083a66d696c6c6973cf0000018bcfe56800a7636f756e74657207a66e6f64654964a66e6f64652d61";

    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write;
        bytes.iter().fold(String::new(), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
    }

    #[test]
    fn a_value_without_ttl_encodes_to_the_bytes_of_before_the_field() {
        for (new, base) in [(lww(None), base_lww()), (slot(None), base_slot())] {
            assert_eq!(
                rmp_serde::to_vec_named(&new).unwrap(),
                rmp_serde::to_vec_named(&base).unwrap(),
                "named encoding of {new:?}"
            );
            assert_eq!(
                rmp_serde::to_vec(&new).unwrap(),
                rmp_serde::to_vec(&base).unwrap(),
                "positional encoding of {new:?}"
            );
        }
        assert_eq!(
            hex(&rmp_serde::to_vec_named(&lww(None)).unwrap()),
            LWW_WITHOUT_TTL_NAMED
        );
    }

    #[test]
    fn ttl_round_trips_under_the_name_ttl_ms() {
        for value in [lww(None), lww(Some(5_000)), slot(None), slot(Some(5_000))] {
            let named = rmp_serde::to_vec_named(&value).unwrap();
            assert_eq!(rmp_serde::from_slice::<RecordValue>(&named).unwrap(), value);
            let positional = rmp_serde::to_vec(&value).unwrap();
            assert_eq!(
                rmp_serde::from_slice::<RecordValue>(&positional).unwrap(),
                value
            );
        }
        let named = rmp_serde::to_vec_named(&lww(Some(5_000))).unwrap();
        let contains = |needle: &[u8]| named.windows(needle.len()).any(|w| w == needle);
        assert!(contains(b"ttlMs"), "the wire name is ttlMs");
        assert!(!contains(b"ttl_ms"));
        let named = rmp_serde::to_vec_named(&entry("a", Some(5_000))).unwrap();
        assert!(named.windows(5).any(|w| w == b"ttlMs"));
    }

    #[test]
    fn bytes_written_before_the_field_decode_without_ttl() {
        let lww_bytes = rmp_serde::to_vec_named(&base_lww()).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<RecordValue>(&lww_bytes).unwrap(),
            lww(None)
        );
        let slot_bytes = rmp_serde::to_vec_named(&base_slot()).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<RecordValue>(&slot_bytes).unwrap(),
            slot(None)
        );
    }

    /// The earlier binary ignores `ttlMs`: it decodes a stored row and a
    /// `Store` frame written with a TTL, and sees the same value and timestamp.
    /// Rows and WAL payloads are both `rmp_serde::to_vec_named` (the redb row
    /// value; the frame payload of `wal::format::encode`). The OR delta frame
    /// is decoded in `storage::expiry`'s durability proofs, from a frame the
    /// write-behind emitter wrote: only the WAL's own modules may build one.
    #[test]
    fn the_earlier_shapes_decode_a_row_and_a_store_frame_with_ttl() {
        let row = rmp_serde::to_vec_named(&lww(Some(5_000))).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<BaseRecordValue>(&row).unwrap(),
            base_lww()
        );
        let row = rmp_serde::to_vec_named(&slot(Some(5_000))).unwrap();
        assert_eq!(
            rmp_serde::from_slice::<BaseRecordValue>(&row).unwrap(),
            base_slot()
        );

        let store_frame = WalEntry::new(
            "m".to_string(),
            "k".to_string(),
            WalOp::Store {
                value: WalStorePayload::Record(lww(Some(5_000))),
            },
            Some(ts()),
            9,
        );
        let decoded: BaseWalEntry =
            rmp_serde::from_slice(&rmp_serde::to_vec_named(&store_frame).unwrap()).unwrap();
        assert_eq!(
            decoded,
            BaseWalEntry {
                map: "m".to_string(),
                key: "k".to_string(),
                op: EarlierFrameOp::Store {
                    value: BaseWalStorePayload::Record(base_lww()),
                },
                timestamp: Some(ts()),
                sequence: 9,
            }
        );
    }
}

/// The record versions [`WatermarkKeeping`] keeps, under the engine store's
/// commit rules (`TG-WAL-015`), so the test stores replay is driven over run
/// with the version gate on.
#[cfg(test)]
mod watermark_keeping_versions {
    use topgun_core::hlc::Timestamp;
    use topgun_core::types::Value;

    use super::{
        wal_partition, FlushCommit, KeyVersion, MapDataStore, PutValue, StoreWrite,
        WatermarkKeeping,
    };
    use crate::storage::datastores::NullDataStore;
    use crate::storage::record::RecordValue;

    fn value() -> RecordValue {
        RecordValue::Lww {
            value: Value::String("v".to_string()),
            timestamp: Timestamp {
                millis: 1,
                counter: 0,
                node_id: "n".to_string(),
            },
            ttl_ms: None,
        }
    }

    fn put<'a>(map: &'a str, key: &'a str, value: &'a RecordValue, seq: u64) -> StoreWrite<'a> {
        StoreWrite::Put {
            map,
            key,
            value: PutValue::Value(value),
            store_time: 0,
            seq,
        }
    }

    fn remove<'a>(map: &'a str, key: &'a str, seq: u64) -> StoreWrite<'a> {
        StoreWrite::Remove {
            map,
            key,
            store_time: 0,
            seq,
            removed_at: None,
        }
    }

    async fn commit<S: MapDataStore>(
        store: &WatermarkKeeping<S>,
        writes: Vec<StoreWrite<'_>>,
        applied: Vec<(u32, u64)>,
    ) -> anyhow::Result<()> {
        store.commit(&FlushCommit { writes, applied }).await
    }

    fn max_version<S: MapDataStore>(store: &WatermarkKeeping<S>) -> u64 {
        store
            .applied_watermarks()
            .expect("watermarks")
            .expect("kept")
            .max_version
    }

    /// A key of map `m` whose WAL partition is not `of`'s.
    fn key_apart_from(of: &str, prefix: &str) -> String {
        (0..1000)
            .map(|i| format!("{prefix}{i}"))
            .find(|key| wal_partition("m", key) != wal_partition("m", of))
            .expect("a key in another partition")
    }

    async fn version<S: MapDataStore>(
        store: &WatermarkKeeping<S>,
        key: &str,
    ) -> Option<KeyVersion> {
        store.load_version("m", key).await.expect("version")
    }

    #[tokio::test]
    async fn a_commit_keeps_versions_by_the_engine_rules() {
        let store = WatermarkKeeping::new(NullDataStore);
        let v = value();
        let low = key_apart_from("a", "low");
        let p = wal_partition("m", &low);

        // Above the watermark after the commit: a row; at or below it: none,
        // though max_version still counts the stored record.
        commit(&store, vec![put("m", "a", &v, 5)], Vec::new())
            .await
            .expect("put");
        commit(&store, vec![put("m", &low, &v, 7)], vec![(p, 7)])
            .await
            .expect("put at the watermark");
        assert_eq!(
            version(&store, "a").await,
            Some(KeyVersion {
                seq: 5,
                removed: false
            })
        );
        assert_eq!(version(&store, &low).await, None);
        assert_eq!(max_version(&store), 7);

        // seq 0 is no WAL: no row and no max_version.
        commit(&store, vec![put("m", "z", &v, 0)], Vec::new())
            .await
            .expect("frameless put");
        assert_eq!(version(&store, "z").await, None);
        assert_eq!(max_version(&store), 7);

        // A remove of a map no record was stored in stores nothing.
        commit(&store, vec![remove("never", "k", 50)], Vec::new())
            .await
            .expect("remove of an unknown map");
        assert_eq!(store.load_version("never", "k").await.expect("v"), None);
        assert_eq!(max_version(&store), 7);
        // In a commit that also puts into the map, the remove stores.
        commit(
            &store,
            vec![remove("fresh", "r", 9), put("fresh", "p", &v, 8)],
            Vec::new(),
        )
        .await
        .expect("remove beside a put");
        assert_eq!(
            store.load_version("fresh", "r").await.expect("v"),
            Some(KeyVersion {
                seq: 9,
                removed: true
            })
        );
        assert_eq!(max_version(&store), 9);

        // Equal is a re-commit; lower is refused, with nothing taken.
        commit(&store, vec![remove("m", "a", 5)], Vec::new())
            .await
            .expect("equal");
        let refused = commit(&store, vec![put("m", "a", &v, 4)], vec![(p, 8)]).await;
        assert!(refused
            .expect_err("regression")
            .to_string()
            .contains("record version regression refused: m/a holds 5"));
        assert_eq!(
            store
                .applied_watermarks()
                .expect("w")
                .expect("k")
                .by_partition[p as usize],
            7
        );
    }

    #[tokio::test]
    async fn max_version_rises_only_after_the_records_are_stored() {
        // The inner store refuses the write (its own key holds a higher
        // version), so the outer store must report nothing of it.
        let store = WatermarkKeeping::new(WatermarkKeeping::new(NullDataStore));
        let v = value();
        commit(&store.inner, vec![put("m", "k", &v, 10)], Vec::new())
            .await
            .expect("inner put");
        assert!(commit(&store, vec![put("m", "k", &v, 6)], Vec::new())
            .await
            .is_err());
        assert_eq!(max_version(&store), 0);
        assert_eq!(version(&store, "k").await, None);
    }

    #[tokio::test]
    async fn reclaim_drops_versions_at_or_below_their_partitions_watermark() {
        let store = WatermarkKeeping::new(NullDataStore);
        let v = value();
        let b = key_apart_from("a", "b");
        commit(
            &store,
            vec![put("m", "a", &v, 3), put("m", &b, &v, 9)],
            Vec::new(),
        )
        .await
        .expect("put");
        let mut watermarks = vec![0; topgun_core::PARTITION_COUNT as usize];
        watermarks[wal_partition("m", "a") as usize] = 3;
        watermarks[wal_partition("m", &b) as usize] = 8;
        assert_eq!(
            store.reclaim_record_versions(&watermarks).expect("reclaim"),
            1
        );
        assert_eq!(version(&store, "a").await, None);
        assert_eq!(version(&store, &b).await.map(|v| v.seq), Some(9));
        // max_version is never reclaimed.
        assert_eq!(max_version(&store), 9);
    }
}
