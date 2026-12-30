//! Standard query processors for the DAG execution engine.
//!
//! Implements the standard processors used in query pipelines:
//! - `ScanProcessor`: reads records from `RecordStoreFactory`, emits as `rmpv::Value`
//! - `FilterProcessor`: evaluates a `PredicateNode` against each item
//! - `ProjectProcessor`: retains only the specified fields from each item
//! - `AggregateProcessor`: two-phase GROUP BY aggregation (local pre-aggregate)
//! - `CombineProcessor`: merges partial aggregates from multiple nodes
//! - `SortProcessor`: buffers all items, sorts by multi-field sort keys on complete
//! - `LimitProcessor`: passes through at most N items, then signals completion
//! - `CollectorProcessor`: sink that accumulates all results
//!
//! Each processor has a corresponding supplier (`*ProcessorSupplier`) that
//! implements `ProcessorSupplier` to create instances for the executor.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context as _, Result};
use topgun_core::hlc::Timestamp;
use topgun_core::messages::base::{AggFunc, Aggregation, PredicateNode, SortDirection};

use crate::dag::types::{Inbox, Outbox, Processor, ProcessorContext, ProcessorSupplier};
use crate::query::full_scan_pager::FullScanPager;
use crate::query::sort_key::SortKey;
use crate::service::domain::predicate::{QueryPatterns, TURN};
use crate::storage::expiry::lww_is_live;
use crate::storage::factory::RecordStoreFactory;
use crate::storage::record::RecordValue;

// ---------------------------------------------------------------------------
// Processor batch size
// ---------------------------------------------------------------------------

/// Number of items emitted per `process()` call to ensure cooperative yielding.
const BATCH_SIZE: usize = 1024;

// ---------------------------------------------------------------------------
// AggregatorState
// ---------------------------------------------------------------------------

/// Partial aggregate state for a single GROUP BY key.
///
/// Accumulates partial results locally during phase 1 (`AggregateProcessor::process()`).
/// Combined across nodes during phase 2 (`CombineProcessor::process()`).
pub struct AggregatorState {
    pub count: u64,
    pub sum: f64,
    pub min: Option<rmpv::Value>,
    pub max: Option<rmpv::Value>,
}

impl AggregatorState {
    fn new() -> Self {
        Self {
            count: 0,
            sum: 0.0,
            min: None,
            max: None,
        }
    }

    fn update(&mut self, value: f64, raw: rmpv::Value) {
        self.count += 1;
        self.sum += value;

        // Update min
        self.min = Some(match &self.min {
            None => raw.clone(),
            Some(current) => {
                let cur_f = rmpv_to_f64(current).unwrap_or(f64::MAX);
                if value < cur_f {
                    raw.clone()
                } else {
                    current.clone()
                }
            }
        });

        // Update max
        self.max = Some(match &self.max {
            None => raw.clone(),
            Some(current) => {
                let cur_f = rmpv_to_f64(current).unwrap_or(f64::MIN);
                if value > cur_f {
                    raw
                } else {
                    current.clone()
                }
            }
        });
    }
}

/// Per-group accumulator for the local aggregate pass.
///
/// Tracks the group cardinality (`count`, the unconditional COUNT) plus one
/// [`AggregatorState`] per field referenced by a requested non-COUNT aggregation.
/// Keeping a separate state per field lets a single query aggregate over multiple
/// distinct fields (e.g. `SUM(price)` and `MAX(qty)`) without collisions, and lets
/// AVG divide a field's running sum by the number of numeric observations of *that*
/// field rather than the group cardinality.
struct GroupAggregator {
    count: u64,
    fields: HashMap<String, AggregatorState>,
    /// The first-seen typed value of each GROUP BY field for this bucket, in
    /// `group_by` order. Retained so `complete()` can emit the original typed
    /// group value (not the stringified bucket key). A missing field is stored
    /// as `Nil`, matching the null/missing collapse encoded in the bucket key.
    group_values: Vec<rmpv::Value>,
}

impl GroupAggregator {
    fn new(group_values: Vec<rmpv::Value>) -> Self {
        Self {
            count: 0,
            fields: HashMap::new(),
            group_values,
        }
    }
}

/// Encodes a numeric aggregate result as a `MsgPack` integer when it is a whole number,
/// otherwise as f64. Integer-valued source fields (the common case) thus round-trip as
/// `MsgPack` integers rather than being coerced to float64, matching `msgpackr` on the
/// TS side. AVG bypasses this (always f64) because an average is genuinely fractional.
fn num_value(n: f64) -> rmpv::Value {
    if n.is_finite() && n.fract() == 0.0 {
        // Whole and finite, so the i64 cast preserves the value for the integer sums this
        // path targets; a sum large enough to exceed i64 would already have lost integer
        // precision as an f64 accumulator, so float is the correct fallback there anyway.
        #[allow(clippy::cast_possible_truncation)]
        rmpv::Value::Integer((n as i64).into())
    } else {
        rmpv::Value::F64(n)
    }
}

// ---------------------------------------------------------------------------
// Helper: extract a named field value from an rmpv::Value Map
// ---------------------------------------------------------------------------

fn get_field<'a>(item: &'a rmpv::Value, field: &str) -> Option<&'a rmpv::Value> {
    if let rmpv::Value::Map(pairs) = item {
        for (k, v) in pairs {
            if let rmpv::Value::String(s) = k {
                if s.as_str() == Some(field) {
                    return Some(v);
                }
            }
        }
    }
    None
}

fn rmpv_to_f64(v: &rmpv::Value) -> Option<f64> {
    match v {
        rmpv::Value::Integer(i) => Some(i.as_f64().unwrap_or(0.0)),
        rmpv::Value::F32(f) => Some(f64::from(*f)),
        rmpv::Value::F64(f) => Some(*f),
        _ => None,
    }
}

/// Encodes one group-by field value into an unambiguous, self-delimiting key part.
///
/// Each part carries a one-char type tag so values of different types (and the
/// empty string vs null) never collide, and string parts are length-prefixed so
/// composite keys cannot be confused with one another (`["a", "b"]` cannot alias
/// `["a|b"]`). A present-but-null field maps to the same `N` token as a missing
/// field (see `group_key_string`), so the two collapse into one "no value" group
/// — consistent with the predicate engine's NULL handling and `MongoDB` `$group`.
fn tagged_key_part(v: &rmpv::Value) -> String {
    match v {
        rmpv::Value::Nil => "N".to_string(),
        rmpv::Value::Boolean(b) => format!("B{}", u8::from(*b)),
        rmpv::Value::Integer(i) => format!("I{i};"),
        rmpv::Value::F32(f) => format!("F{};", f64::from(*f).to_bits()),
        rmpv::Value::F64(f) => format!("F{};", f.to_bits()),
        rmpv::Value::String(s) => {
            let s = s.as_str().unwrap_or("");
            format!("S{}:{s}", s.len())
        }
        other => format!("O{other:?};"),
    }
}

/// Builds the internal GROUP BY bucket key for a row. A missing field and a
/// present-but-null field both produce the `N` token, so they group together;
/// the empty string and every typed value remain distinct (see `tagged_key_part`).
fn group_key_string(item: &rmpv::Value, group_by: &[String]) -> String {
    let mut key = String::new();
    for field in group_by {
        match get_field(item, field) {
            None => key.push('N'),
            Some(v) => key.push_str(&tagged_key_part(v)),
        }
    }
    key
}

// ---------------------------------------------------------------------------
// Key injection helper
// ---------------------------------------------------------------------------

/// Inject the record key as `_key` into an rmpv map value so downstream stages
/// (`SortProcessor`, `CursorProcessor`) can reach it without a separate key channel;
/// [`dag_row`] reads it back.
pub(crate) fn inject_key(key: &str, rmpv_val: rmpv::Value) -> rmpv::Value {
    match rmpv_val {
        rmpv::Value::Map(mut pairs) => {
            pairs.push((
                rmpv::Value::String("_key".into()),
                rmpv::Value::String(key.into()),
            ));
            rmpv::Value::Map(pairs)
        }
        other => rmpv::Value::Map(vec![
            (
                rmpv::Value::String("_key".into()),
                rmpv::Value::String(key.into()),
            ),
            (rmpv::Value::String("_value".into()), other),
        ]),
    }
}

/// The record key and the record value of a DAG row, to filter, sort and page it by.
///
/// The key is the last `_key` entry ([`inject_key`] appends it after the record's own
/// fields), else an aggregate row's `__key`. A map keeps its injected key in the value: the
/// sort field `_key` is reserved, so it is never read from there. A wrapped scalar has no
/// fields, and its wrapper's are not the record's.
fn dag_row(row: &rmpv::Value) -> (&str, &rmpv::Value) {
    let rmpv::Value::Map(pairs) = row else {
        return ("", row);
    };
    let last = |name: &str| {
        pairs
            .iter()
            .rfind(|(k, _)| k.as_str() == Some(name))
            .and_then(|(_, v)| v.as_str())
    };
    let key = last("_key").or_else(|| last("__key")).unwrap_or("");
    match pairs.as_slice() {
        [(k, _), (v, scalar)] if k.as_str() == Some("_key") && v.as_str() == Some("_value") => {
            (key, scalar)
        }
        _ => (key, row),
    }
}

// ---------------------------------------------------------------------------
// ScanProcessor
// ---------------------------------------------------------------------------

/// Source processor that reads all records from a named map and assigned
/// partitions, emitting them as `rmpv::Value` items in batches of 1024.
///
/// `RecordStore::for_each_boxed` yields `RecordValue` items containing
/// `topgun_core::types::Value`. The bridge to `rmpv::Value` is done via
/// `rmp_serde::to_value(&record)` (serialize through `MsgPack`) because adding
/// a reverse `From` impl in `core-rust` would require modifying a file outside
/// this spec's scope.
pub struct ScanProcessor {
    map_name: String,
    factory: Arc<RecordStoreFactory>,
    partition_ids: Vec<u32>,
    /// Sort spec when the planner pushed an order-by into the scan (only set on the
    /// bounded top-N path); empty means key-order.
    sort_fields: Vec<(String, SortDirection)>,
    /// When `Some(n)`, the scan emits at most `n + 1` rows (the `+1` is the
    /// pagination sentinel) using a bounded heap, so a top-N page over a map larger
    /// than RAM never materialises every non-resident row. The planner only sets
    /// this when the limit applies directly to the scan output — no filter, cursor,
    /// or aggregation sits between the scan and the limit.
    bounded_limit: Option<u32>,
    buffer: Vec<rmpv::Value>,
    cursor: usize,
    initialized: bool,
    done: bool,
}

impl ScanProcessor {
    fn new(
        map_name: String,
        factory: Arc<RecordStoreFactory>,
        sort_fields: Vec<(String, SortDirection)>,
        bounded_limit: Option<u32>,
    ) -> Self {
        Self {
            map_name,
            factory,
            partition_ids: Vec::new(),
            sort_fields,
            bounded_limit,
            buffer: Vec::new(),
            cursor: 0,
            initialized: false,
            done: false,
        }
    }
}

/// A record value of the scan with the timestamp the HLC-LWW merge compares and the
/// record's `ttl_ms`, against which the row is judged live (TG-TTL-001).
type ScanRow = (rmpv::Value, Timestamp, Option<u64>);

impl ScanProcessor {
    /// Takes an up-front key-sorted resident snapshot from all assigned partitions.
    /// The `BTreeMap` gives key-sorted order and deduplication across partitions; the
    /// timestamp is retained so the datastore merge can apply HLC-LWW. This snapshot
    /// is O(resident key-set), which the engine already keeps under the RAM ceiling.
    /// It keeps expired records too: an expired resident must still beat an older
    /// stored row of its key in the merge, or the stored copy would be served.
    fn build_resident_snapshot(&self) -> BTreeMap<String, ScanRow> {
        let mut resident: BTreeMap<String, ScanRow> = BTreeMap::new();
        for &pid in &self.partition_ids {
            let store = self.factory.get_or_create(&self.map_name, pid);
            store.for_each_boxed(
                &mut |key, record| {
                    if let RecordValue::Lww {
                        value,
                        timestamp,
                        ttl_ms,
                    } = &record.value
                    {
                        let rmpv_val = crate::service::domain::predicate::value_to_rmpv(value);
                        resident.insert(key.to_string(), (rmpv_val, timestamp.clone(), *ttl_ms));
                    }
                },
                false,
            );
        }
        resident
    }

    /// BOUNDED top-N path. The planner pushed the limit into the scan because no
    /// filter/cursor/aggregation sits between the scan and the limit, so the
    /// top-(limit+1) rows by sort order ARE the page. Feeds resident + streamed
    /// datastore rows into a capacity-(limit+1) heap: non-resident rows that cannot
    /// make the page are discarded as they stream, so peak heap stays at
    /// O(resident) + O(limit) + one batch — NEVER the whole durable map. A map larger
    /// than RAM no longer materialises every non-resident row to return a small page
    /// (the SPEC-322c headline bound). Returns up to limit+1 rows (the `+1` is the
    /// pagination sentinel the downstream `has_more` detection consumes).
    ///
    /// Only rows live at `now` reach the pager (TG-TTL-001), so an expired row never
    /// takes a top-N slot; the merge itself still decides on every row.
    ///
    /// # Errors
    ///
    /// The scan of the store failed: the resident rows alone would pass for the
    /// whole answer (`TG-READ-001`).
    fn scan_bounded(
        &self,
        mut resident: BTreeMap<String, ScanRow>,
        limit: u32,
        now: u64,
    ) -> Result<Vec<rmpv::Value>> {
        let mut pager = FullScanPager::new(self.sort_fields.clone(), limit as usize);
        let data_store = self.factory.data_store();
        if !data_store.is_null() {
            let map_name = self.map_name.clone();
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    let batch_cost: u64 = 0; // use backend default
                    let mut batch = data_store.scan_values(&map_name, false, batch_cost).await?;
                    loop {
                        for (key, record_value) in batch.records {
                            let RecordValue::Lww {
                                value,
                                timestamp,
                                ttl_ms,
                            } = record_value
                            else {
                                continue;
                            };
                            // Resident copy wins on `>=`; compute the decision before
                            // mutating the map so the read borrow is released first.
                            let resident_wins = matches!(
                                resident.get(&key),
                                Some((_, resident_ts, _)) if timestamp <= *resident_ts
                            );
                            if resident_wins {
                                // Leave the resident entry in the map; it is fed to the
                                // pager after the scan from the surviving set.
                                continue;
                            }
                            // Datastore wins (non-resident, or strictly newer than a
                            // dirty resident copy). Drop any beaten resident entry so it
                            // is not also fed, then push the durable row.
                            resident.remove(&key);
                            if !lww_is_live(&timestamp, ttl_ms, now) {
                                continue;
                            }
                            let rmpv_val = crate::service::domain::predicate::value_to_rmpv(&value);
                            pager.push(&key, &rmpv_val);
                        }
                        let Some(cursor) = batch.next_cursor else {
                            break;
                        };
                        batch = data_store
                            .scan_values_batched(&map_name, false, cursor, batch_cost)
                            .await?;
                    }
                    anyhow::Ok(())
                })
            })?;
        }
        // Feed the surviving resident rows (resident-only, or resident-wins keys).
        for (key, (value, timestamp, ttl_ms)) in resident {
            if lww_is_live(&timestamp, ttl_ms, now) {
                pager.push(&key, &value);
            }
        }
        Ok(pager
            .into_sorted_rows()
            .into_iter()
            .map(|(key, value)| inject_key(&key, value))
            .collect())
    }

    /// UNBOUNDED path (no limit): the caller asked for every matching row, so the
    /// result is inherently O(result). Merges each streamed batch into the key-sorted
    /// `BTreeMap` and flattens. Engine residency stays bounded — the datastore scan
    /// never hydrates the in-memory engine — so only the transient result set, which
    /// the caller explicitly requested in full, is O(result). The merge keeps every
    /// row; the rows not live at `now` are dropped when flattening (TG-TTL-001).
    ///
    /// # Errors
    ///
    /// As [`scan_bounded`](Self::scan_bounded).
    fn scan_unbounded(
        &self,
        mut resident: BTreeMap<String, ScanRow>,
        now: u64,
    ) -> Result<Vec<rmpv::Value>> {
        let data_store = self.factory.data_store();
        if !data_store.is_null() {
            let map_name = self.map_name.clone();
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    let batch_cost: u64 = 0; // use backend default
                    let mut batch = data_store.scan_values(&map_name, false, batch_cost).await?;
                    loop {
                        for (key, record_value) in batch.records {
                            let RecordValue::Lww {
                                value,
                                timestamp,
                                ttl_ms,
                            } = record_value
                            else {
                                continue;
                            };
                            let rmpv_val = crate::service::domain::predicate::value_to_rmpv(&value);
                            match resident.get(&key) {
                                None => {
                                    resident.insert(key, (rmpv_val, timestamp, ttl_ms));
                                }
                                Some((_, resident_ts, _)) => {
                                    if timestamp > *resident_ts {
                                        resident.insert(key, (rmpv_val, timestamp, ttl_ms));
                                    }
                                }
                            }
                        }
                        let Some(cursor) = batch.next_cursor else {
                            break;
                        };
                        batch = data_store
                            .scan_values_batched(&map_name, false, cursor, batch_cost)
                            .await?;
                    }
                    anyhow::Ok(())
                })
            })?;
        }
        Ok(resident
            .into_iter()
            .filter(|(_, (_, timestamp, ttl_ms))| lww_is_live(timestamp, *ttl_ms, now))
            .map(|(key, (value, _, _))| inject_key(&key, value))
            .collect())
    }
}

impl Processor for ScanProcessor {
    fn init(&mut self, context: &ProcessorContext) -> Result<()> {
        self.partition_ids.clone_from(&context.partition_ids);

        // Stream the datastore for persisted-but-non-resident records and merge them
        // HLC-LWW against the resident snapshot. This surfaces records that are durable
        // on disk but were evicted from (or never loaded into) the in-memory engine —
        // the gap that causes silent divergence post-restart or post-eviction. The
        // resident copy wins on `>=` (the dirty write-behind window means in-memory is
        // often newer); the durable copy wins only when strictly newer.
        let now = self.factory.now_ms();
        let resident = self.build_resident_snapshot();
        self.buffer = match self.bounded_limit {
            Some(limit) => self.scan_bounded(resident, limit, now),
            None => self.scan_unbounded(resident, now),
        }
        .inspect_err(|error| {
            // The client gets a fixed text without the cause.
            tracing::warn!(map = %self.map_name, %error, "the store scan of a query failed");
        })?;
        self.initialized = true;
        Ok(())
    }

    fn process(
        &mut self,
        _ordinal: u32,
        _inbox: &mut dyn Inbox,
        outbox: &mut dyn Outbox,
    ) -> Result<bool> {
        if self.done {
            return Ok(true);
        }
        let end = (self.cursor + BATCH_SIZE).min(self.buffer.len());
        // Moved out: what comes after may take the rows slower than they are handed on,
        // and a copy of each would wait there while the buffer still holds it.
        for row in &mut self.buffer[self.cursor..end] {
            outbox.offer(0, std::mem::replace(row, rmpv::Value::Nil));
        }
        self.cursor = end;
        if self.cursor >= self.buffer.len() {
            self.done = true;
        }
        Ok(self.done)
    }

    fn complete(&mut self, _outbox: &mut dyn Outbox) -> Result<bool> {
        Ok(true)
    }

    fn is_cooperative(&self) -> bool {
        true
    }

    fn close(&mut self) {
        self.buffer.clear();
    }
}

/// Supplier for `ScanProcessor`.
pub struct ScanProcessorSupplier {
    pub map_name: String,
    pub factory: Arc<RecordStoreFactory>,
    /// Sort spec for the bounded top-N scan path; empty means key-order.
    pub sort_fields: Vec<(String, SortDirection)>,
    /// Bounded page limit when the planner pushed the limit into the scan; `None`
    /// keeps the unbounded full-result path.
    pub bounded_limit: Option<u32>,
}

impl ProcessorSupplier for ScanProcessorSupplier {
    fn get(&self, count: u32) -> Vec<Box<dyn Processor>> {
        (0..count)
            .map(|_| {
                Box::new(ScanProcessor::new(
                    self.map_name.clone(),
                    Arc::clone(&self.factory),
                    self.sort_fields.clone(),
                    self.bounded_limit,
                )) as Box<dyn Processor>
            })
            .collect()
    }

    fn clone_supplier(&self) -> Box<dyn ProcessorSupplier> {
        Box::new(ScanProcessorSupplier {
            map_name: self.map_name.clone(),
            factory: Arc::clone(&self.factory),
            sort_fields: self.sort_fields.clone(),
            bounded_limit: self.bounded_limit,
        })
    }
}

// ---------------------------------------------------------------------------
// FilterProcessor
// ---------------------------------------------------------------------------

/// Drains inbox items and emits those matching the predicate.
///
/// The predicate is asked of the record itself, as the live path asks it, and
/// not of the row that carries it: `_key` is the key, whatever the record holds
/// under that name, and a record that is not a map has no fields (`TG-PRED-001`).
pub struct FilterProcessor {
    predicate: PredicateNode,
    /// `None` when a pattern of the predicate is refused.
    patterns: Option<QueryPatterns>,
}

impl FilterProcessor {
    fn new(predicate: PredicateNode) -> Self {
        let patterns = QueryPatterns::compile_now(&predicate);
        Self {
            predicate,
            patterns,
        }
    }
}

impl Processor for FilterProcessor {
    fn init(&mut self, _context: &ProcessorContext) -> Result<()> {
        Ok(())
    }

    fn process(
        &mut self,
        _ordinal: u32,
        inbox: &mut dyn Inbox,
        outbox: &mut dyn Outbox,
    ) -> Result<bool> {
        // The subscribe refuses such a query before it scans.
        let patterns = (self.patterns.as_ref())
            .context("a regular expression of the query is invalid, or its patterns are too many or too large")?;
        // Poll items one at a time up to BATCH_SIZE to avoid consuming items
        // beyond the batch limit (drain() would remove ALL items permanently).
        // One record can take long, and the executor lets other tasks run only
        // between two calls, so the turn also ends by the clock.
        let started = Instant::now();
        for _ in 0..BATCH_SIZE {
            let Some(item) = inbox.poll() else { break };
            let (key, record) = dag_row(&item);
            if patterns.matches(&self.predicate, Some(key), record) {
                outbox.offer(0, item);
            }
            if started.elapsed() >= TURN {
                break;
            }
        }
        Ok(false) // filter never completes on its own; executor marks done when upstream completes
    }

    fn complete(&mut self, _outbox: &mut dyn Outbox) -> Result<bool> {
        Ok(true)
    }

    fn is_cooperative(&self) -> bool {
        true
    }

    fn close(&mut self) {}
}

/// Supplier for `FilterProcessor`.
pub struct FilterProcessorSupplier {
    pub predicate: PredicateNode,
}

impl ProcessorSupplier for FilterProcessorSupplier {
    fn get(&self, count: u32) -> Vec<Box<dyn Processor>> {
        (0..count)
            .map(|_| Box::new(FilterProcessor::new(self.predicate.clone())) as Box<dyn Processor>)
            .collect()
    }

    fn clone_supplier(&self) -> Box<dyn ProcessorSupplier> {
        Box::new(FilterProcessorSupplier {
            predicate: self.predicate.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// ProjectProcessor
// ---------------------------------------------------------------------------

/// Drains inbox items and emits only the specified fields from each `rmpv::Value` Map.
///
/// Used only in SQL-derived DAGs (`DataFusion` SQL path). The base `Query` struct
/// has no projection field, so this processor is not used in predicate-only paths.
pub struct ProjectProcessor {
    fields: Vec<String>,
}

impl ProjectProcessor {
    fn new(fields: Vec<String>) -> Self {
        Self { fields }
    }
}

impl Processor for ProjectProcessor {
    fn init(&mut self, _context: &ProcessorContext) -> Result<()> {
        Ok(())
    }

    fn process(
        &mut self,
        _ordinal: u32,
        inbox: &mut dyn Inbox,
        outbox: &mut dyn Outbox,
    ) -> Result<bool> {
        let fields = &self.fields;
        inbox.drain(&mut |item| {
            if let rmpv::Value::Map(pairs) = item {
                let projected: Vec<(rmpv::Value, rmpv::Value)> = pairs
                    .into_iter()
                    .filter(|(k, _)| {
                        if let rmpv::Value::String(s) = k {
                            fields.iter().any(|f| s.as_str() == Some(f.as_str()))
                        } else {
                            false
                        }
                    })
                    .collect();
                outbox.offer(0, rmpv::Value::Map(projected));
            } else {
                outbox.offer(0, item);
            }
        });
        Ok(false)
    }

    fn complete(&mut self, _outbox: &mut dyn Outbox) -> Result<bool> {
        Ok(true)
    }

    fn is_cooperative(&self) -> bool {
        true
    }

    fn close(&mut self) {}
}

/// Supplier for `ProjectProcessor`.
pub struct ProjectProcessorSupplier {
    pub fields: Vec<String>,
}

impl ProcessorSupplier for ProjectProcessorSupplier {
    fn get(&self, count: u32) -> Vec<Box<dyn Processor>> {
        (0..count)
            .map(|_| Box::new(ProjectProcessor::new(self.fields.clone())) as Box<dyn Processor>)
            .collect()
    }

    fn clone_supplier(&self) -> Box<dyn ProcessorSupplier> {
        Box::new(ProjectProcessorSupplier {
            fields: self.fields.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// AggregateProcessor
// ---------------------------------------------------------------------------

/// Two-phase local pre-aggregation.
///
/// Phase 1 (`process()`): accumulates a [`GroupAggregator`] per GROUP BY key — the group
/// cardinality plus one [`AggregatorState`] per field named by a requested non-COUNT
/// aggregation.
/// Phase 2 (`complete()`): emits one `rmpv::Value` Map per group with only the requested
/// aggregate keys.
///
/// Emitted aggregate map fields:
/// - `__key`: GROUP BY key string
/// - `__count`: u64 count (always — the group cardinality)
/// - `__<func>_<field>` for each requested non-COUNT aggregation
///   (e.g. `__sum_price`, `__min_qty`, `__max_age`, `__avg_score`). Functions that were
///   not requested are NOT emitted — there is no degenerate `__sum`/`__min`/`__max` leak.
/// - one field per `group_by` column with its sampled value (for join-back)
pub struct AggregateProcessor {
    group_by: Vec<String>,
    aggregations: Vec<Aggregation>,
    /// GROUP BY key string -> partial aggregate
    partial: HashMap<String, GroupAggregator>,
    done: bool,
}

impl AggregateProcessor {
    fn new(group_by: Vec<String>, aggregations: Vec<Aggregation>) -> Self {
        Self {
            group_by,
            aggregations,
            partial: HashMap::new(),
            done: false,
        }
    }
}

impl Processor for AggregateProcessor {
    fn init(&mut self, _context: &ProcessorContext) -> Result<()> {
        Ok(())
    }

    fn process(
        &mut self,
        _ordinal: u32,
        inbox: &mut dyn Inbox,
        _outbox: &mut dyn Outbox,
    ) -> Result<bool> {
        let group_by = &self.group_by;
        // Distinct fields referenced by a requested non-COUNT aggregation. Deduplicated so
        // that a field targeted by several functions (e.g. SUM(price) AND MIN(price)) is
        // accumulated exactly once per row — otherwise its sum/count would be multiplied by
        // the number of aggregations over it.
        let mut agg_fields: Vec<String> = Vec::new();
        for spec in &self.aggregations {
            if spec.func != AggFunc::Count {
                if let Some(field) = &spec.field {
                    if !agg_fields.contains(field) {
                        agg_fields.push(field.clone());
                    }
                }
            }
        }
        inbox.drain(&mut |item| {
            let key = group_key_string(&item, group_by);
            let group = self.partial.entry(key).or_insert_with(|| {
                // Sample the typed group-by values from the first row of the bucket.
                // A missing field becomes Nil, mirroring the null/missing collapse
                // in the bucket key, so every row in this bucket shares these values.
                let group_values = group_by
                    .iter()
                    .map(|field| get_field(&item, field).cloned().unwrap_or(rmpv::Value::Nil))
                    .collect();
                GroupAggregator::new(group_values)
            });
            // Every row increments the group cardinality (the unconditional COUNT).
            group.count += 1;
            // Accumulate per-field state only when the row carries a numeric value for that
            // field. Non-numeric / absent values are skipped, so a field's state.count is its
            // numeric-observation count (the correct AVG denominator).
            for field in &agg_fields {
                if let Some(raw) = get_field(&item, field) {
                    if let Some(numeric) = rmpv_to_f64(raw) {
                        group
                            .fields
                            .entry(field.clone())
                            .or_insert_with(AggregatorState::new)
                            .update(numeric, raw.clone());
                    }
                }
            }
        });
        Ok(false)
    }

    fn complete(&mut self, outbox: &mut dyn Outbox) -> Result<bool> {
        if self.done {
            return Ok(true);
        }
        for (key, group) in &self.partial {
            let mut pairs = vec![
                (
                    rmpv::Value::String("__key".into()),
                    rmpv::Value::String(key.clone().into()),
                ),
                (
                    rmpv::Value::String("__count".into()),
                    rmpv::Value::Integer(group.count.into()),
                ),
            ];

            // Emit only the requested field-qualified aggregate keys. A `Count` entry is a
            // no-op here because `__count` is already emitted unconditionally.
            for spec in &self.aggregations {
                let Some(field) = &spec.field else { continue };
                let state = group.fields.get(field);
                match spec.func {
                    AggFunc::Count => {}
                    AggFunc::Sum => {
                        let sum = state.map_or(0.0, |s| s.sum);
                        pairs.push((
                            rmpv::Value::String(format!("__sum_{field}").into()),
                            num_value(sum),
                        ));
                    }
                    AggFunc::Min => {
                        pairs.push((
                            rmpv::Value::String(format!("__min_{field}").into()),
                            state
                                .and_then(|s| s.min.clone())
                                .unwrap_or(rmpv::Value::Nil),
                        ));
                    }
                    AggFunc::Max => {
                        pairs.push((
                            rmpv::Value::String(format!("__max_{field}").into()),
                            state
                                .and_then(|s| s.max.clone())
                                .unwrap_or(rmpv::Value::Nil),
                        ));
                    }
                    AggFunc::Avg => {
                        // AVG over zero numeric observations is undefined; emit Nil
                        // (the SQL / DataFusion result for AVG of an empty set) rather
                        // than a misleading 0.0.
                        let avg = state.and_then(|s| {
                            (s.count > 0).then(|| {
                                // Group cardinalities never approach 2^52, so the divisor
                                // cast is exact in practice.
                                #[allow(clippy::cast_precision_loss)]
                                let denom = s.count as f64;
                                s.sum / denom
                            })
                        });
                        pairs.push((
                            rmpv::Value::String(format!("__avg_{field}").into()),
                            avg.map_or(rmpv::Value::Nil, rmpv::Value::F64),
                        ));
                    }
                }
            }

            // Also emit the GROUP BY field values for join-back, preserving the
            // original type. `group_values` is sampled per-field in `group_by`
            // order during phase 1; a null/missing group field is emitted as Nil.
            // (`__key` above stays the stringified bucket id used as the entry key.)
            for (field, value) in self.group_by.iter().zip(&group.group_values) {
                pairs.push((rmpv::Value::String(field.clone().into()), value.clone()));
            }
            outbox.offer(0, rmpv::Value::Map(pairs));
        }
        self.done = true;
        Ok(true)
    }

    fn is_cooperative(&self) -> bool {
        true
    }

    fn close(&mut self) {
        self.partial.clear();
    }
}

/// Supplier for `AggregateProcessor`.
pub struct AggregateProcessorSupplier {
    pub group_by: Vec<String>,
    pub aggregations: Vec<Aggregation>,
}

impl ProcessorSupplier for AggregateProcessorSupplier {
    fn get(&self, count: u32) -> Vec<Box<dyn Processor>> {
        (0..count)
            .map(|_| {
                Box::new(AggregateProcessor::new(
                    self.group_by.clone(),
                    self.aggregations.clone(),
                )) as Box<dyn Processor>
            })
            .collect()
    }

    fn clone_supplier(&self) -> Box<dyn ProcessorSupplier> {
        Box::new(AggregateProcessorSupplier {
            group_by: self.group_by.clone(),
            aggregations: self.aggregations.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// CombineProcessor
// ---------------------------------------------------------------------------

/// Merges partial aggregate maps emitted by `AggregateProcessor` instances
/// from multiple nodes or partitions.
///
/// Expects items with the `__key`, `__count`, `__sum`, `__min`, `__max` fields
/// produced by `AggregateProcessor::complete()`. Combines them by GROUP BY key,
/// producing one final aggregate row per unique key.
pub struct CombineProcessor {
    combined: HashMap<String, AggregatorState>,
    done: bool,
}

impl CombineProcessor {
    fn new() -> Self {
        Self {
            combined: HashMap::new(),
            done: false,
        }
    }
}

impl Processor for CombineProcessor {
    fn init(&mut self, _context: &ProcessorContext) -> Result<()> {
        Ok(())
    }

    fn process(
        &mut self,
        _ordinal: u32,
        inbox: &mut dyn Inbox,
        _outbox: &mut dyn Outbox,
    ) -> Result<bool> {
        inbox.drain(&mut |item| {
            let key = match get_field(&item, "__key") {
                Some(rmpv::Value::String(s)) => s.as_str().unwrap_or("").to_string(),
                _ => return,
            };
            let count = get_field(&item, "__count")
                .and_then(|v| {
                    if let rmpv::Value::Integer(i) = v {
                        Some(i.as_u64().unwrap_or(0))
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            let sum = get_field(&item, "__sum")
                .and_then(rmpv_to_f64)
                .unwrap_or(0.0);
            let min = get_field(&item, "__min").cloned();
            let max = get_field(&item, "__max").cloned();

            let state = self
                .combined
                .entry(key)
                .or_insert_with(AggregatorState::new);
            state.count += count;
            state.sum += sum;

            // Merge min
            if let Some(new_min) = min {
                if new_min != rmpv::Value::Nil {
                    let new_f = rmpv_to_f64(&new_min).unwrap_or(f64::MAX);
                    state.min = Some(match &state.min {
                        None => new_min,
                        Some(cur) => {
                            let cur_f = rmpv_to_f64(cur).unwrap_or(f64::MAX);
                            if new_f < cur_f {
                                new_min
                            } else {
                                cur.clone()
                            }
                        }
                    });
                }
            }

            // Merge max
            if let Some(new_max) = max {
                if new_max != rmpv::Value::Nil {
                    let new_f = rmpv_to_f64(&new_max).unwrap_or(f64::MIN);
                    state.max = Some(match &state.max {
                        None => new_max,
                        Some(cur) => {
                            let cur_f = rmpv_to_f64(cur).unwrap_or(f64::MIN);
                            if new_f > cur_f {
                                new_max
                            } else {
                                cur.clone()
                            }
                        }
                    });
                }
            }
        });
        Ok(false)
    }

    fn complete(&mut self, outbox: &mut dyn Outbox) -> Result<bool> {
        if self.done {
            return Ok(true);
        }
        for (key, state) in &self.combined {
            let pairs = vec![
                (
                    rmpv::Value::String("__key".into()),
                    rmpv::Value::String(key.clone().into()),
                ),
                (
                    rmpv::Value::String("__count".into()),
                    rmpv::Value::Integer(state.count.into()),
                ),
                (
                    rmpv::Value::String("__sum".into()),
                    rmpv::Value::F64(state.sum),
                ),
                (
                    rmpv::Value::String("__min".into()),
                    state.min.clone().unwrap_or(rmpv::Value::Nil),
                ),
                (
                    rmpv::Value::String("__max".into()),
                    state.max.clone().unwrap_or(rmpv::Value::Nil),
                ),
            ];
            outbox.offer(0, rmpv::Value::Map(pairs));
        }
        self.done = true;
        Ok(true)
    }

    fn is_cooperative(&self) -> bool {
        true
    }

    fn close(&mut self) {
        self.combined.clear();
    }
}

/// Supplier for `CombineProcessor`.
pub struct CombineProcessorSupplier;

impl ProcessorSupplier for CombineProcessorSupplier {
    fn get(&self, count: u32) -> Vec<Box<dyn Processor>> {
        (0..count)
            .map(|_| Box::new(CombineProcessor::new()) as Box<dyn Processor>)
            .collect()
    }

    fn clone_supplier(&self) -> Box<dyn ProcessorSupplier> {
        Box::new(CombineProcessorSupplier)
    }
}

// ---------------------------------------------------------------------------
// CollectorProcessor
// ---------------------------------------------------------------------------

/// Sink processor. Accumulates all inbox items into an internal `Vec<rmpv::Value>`.
///
/// The executor retrieves the collected results via `take_results()` after the
/// pipeline completes.
pub struct CollectorProcessor {
    results: Vec<rmpv::Value>,
}

impl CollectorProcessor {
    #[must_use]
    pub fn new() -> Self {
        Self {
            results: Vec::new(),
        }
    }

    /// Drain and return all collected results.
    pub fn take_results(&mut self) -> Vec<rmpv::Value> {
        std::mem::take(&mut self.results)
    }
}

impl Default for CollectorProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl Processor for CollectorProcessor {
    fn init(&mut self, _context: &ProcessorContext) -> Result<()> {
        Ok(())
    }

    fn process(
        &mut self,
        _ordinal: u32,
        inbox: &mut dyn Inbox,
        _outbox: &mut dyn Outbox,
    ) -> Result<bool> {
        inbox.drain(&mut |item| {
            self.results.push(item);
        });
        Ok(false)
    }

    fn complete(&mut self, outbox: &mut dyn Outbox) -> Result<bool> {
        // Emit all accumulated results to outbox bucket 0 so the executor can
        // collect them via VecDequeOutbox::drain_bucket(0) after pipeline completion.
        for item in self.results.drain(..) {
            outbox.offer(0, item);
        }
        Ok(true)
    }

    fn is_cooperative(&self) -> bool {
        true
    }

    fn close(&mut self) {
        self.results.clear();
    }
}

/// Supplier for `CollectorProcessor`.
pub struct CollectorProcessorSupplier;

impl ProcessorSupplier for CollectorProcessorSupplier {
    fn get(&self, count: u32) -> Vec<Box<dyn Processor>> {
        (0..count)
            .map(|_| Box::new(CollectorProcessor::new()) as Box<dyn Processor>)
            .collect()
    }

    fn clone_supplier(&self) -> Box<dyn ProcessorSupplier> {
        Box::new(CollectorProcessorSupplier)
    }
}

// ---------------------------------------------------------------------------
// SortProcessor
// ---------------------------------------------------------------------------

/// Buffers all incoming items and sorts them on `complete()` by the given fields.
///
/// The order is [`SortKey`]'s (TG-SORT-001), one key built per row.
pub struct SortProcessor {
    sort_fields: Vec<(String, SortDirection)>,
    buffer: Vec<rmpv::Value>,
    done: bool,
}

impl SortProcessor {
    fn new(sort_fields: Vec<(String, SortDirection)>) -> Self {
        Self {
            sort_fields,
            buffer: Vec::new(),
            done: false,
        }
    }
}

impl Processor for SortProcessor {
    fn init(&mut self, _context: &ProcessorContext) -> Result<()> {
        Ok(())
    }

    fn process(
        &mut self,
        _ordinal: u32,
        inbox: &mut dyn Inbox,
        _outbox: &mut dyn Outbox,
    ) -> Result<bool> {
        inbox.drain(&mut |item| {
            self.buffer.push(item);
        });
        // Never self-completes; waits for upstream to finish
        Ok(false)
    }

    fn complete(&mut self, outbox: &mut dyn Outbox) -> Result<bool> {
        if self.done {
            return Ok(true);
        }

        let sort_fields = &self.sort_fields;
        self.buffer.sort_by_cached_key(|row| {
            let (key, record) = dag_row(row);
            SortKey::new(sort_fields, record, key)
        });

        for item in self.buffer.drain(..) {
            outbox.offer(0, item);
        }

        self.done = true;
        Ok(true)
    }

    fn is_cooperative(&self) -> bool {
        true
    }

    fn close(&mut self) {
        self.buffer.clear();
    }
}

/// Supplier for `SortProcessor`.
pub struct SortProcessorSupplier {
    pub sort_fields: Vec<(String, SortDirection)>,
}

impl ProcessorSupplier for SortProcessorSupplier {
    fn get(&self, count: u32) -> Vec<Box<dyn Processor>> {
        (0..count)
            .map(|_| Box::new(SortProcessor::new(self.sort_fields.clone())) as Box<dyn Processor>)
            .collect()
    }

    fn clone_supplier(&self) -> Box<dyn ProcessorSupplier> {
        Box::new(SortProcessorSupplier {
            sort_fields: self.sort_fields.clone(),
        })
    }
}

// ---------------------------------------------------------------------------
// LimitProcessor
// ---------------------------------------------------------------------------

/// Passes through at most `limit` items, then signals completion.
///
/// Edge case: `limit: 0` immediately returns `true` without polling any items.
pub struct LimitProcessor {
    limit: u32,
    emitted: u32,
}

impl LimitProcessor {
    fn new(limit: u32) -> Self {
        Self { limit, emitted: 0 }
    }
}

impl Processor for LimitProcessor {
    fn init(&mut self, _context: &ProcessorContext) -> Result<()> {
        Ok(())
    }

    fn process(
        &mut self,
        _ordinal: u32,
        inbox: &mut dyn Inbox,
        outbox: &mut dyn Outbox,
    ) -> Result<bool> {
        if self.emitted >= self.limit {
            // Drain and discard any remaining inbox items. Without this, the
            // executor would find a non-empty inbox on a done processor and spin
            // in a tight loop calling process() forever, never reaching
            // ready_to_complete (which requires inbox_empty).
            inbox.drain(&mut |_| {});
            return Ok(true);
        }

        while self.emitted < self.limit {
            let Some(item) = inbox.poll() else { break };
            outbox.offer(0, item);
            self.emitted += 1;
        }

        Ok(self.emitted >= self.limit)
    }

    fn complete(&mut self, _outbox: &mut dyn Outbox) -> Result<bool> {
        Ok(true)
    }

    fn is_cooperative(&self) -> bool {
        true
    }

    fn close(&mut self) {}
}

/// Supplier for `LimitProcessor`.
pub struct LimitProcessorSupplier {
    pub limit: u32,
}

impl ProcessorSupplier for LimitProcessorSupplier {
    fn get(&self, count: u32) -> Vec<Box<dyn Processor>> {
        (0..count)
            .map(|_| Box::new(LimitProcessor::new(self.limit)) as Box<dyn Processor>)
            .collect()
    }

    fn clone_supplier(&self) -> Box<dyn ProcessorSupplier> {
        Box::new(LimitProcessorSupplier { limit: self.limit })
    }
}

// ---------------------------------------------------------------------------
// CursorProcessor
// ---------------------------------------------------------------------------

/// Keyset-cursor filter stage: forwards only entries strictly after the cursor position.
///
/// Placed between Filter and Sort (`Scan→Filter→Cursor→Sort→Limit`) so that cursor
/// filtering runs on the pre-sort result set. The cursor payload is decoded once during
/// `init` and reused for every item in `process`.
///
/// `crate::query::cursor` holds the keyset cursor itself.
pub struct CursorProcessor {
    /// Encoded cursor string read from the vertex config; decoded in `init`.
    raw_cursor: String,
    /// Predicate hash to validate cursor authenticity.
    predicate_hash: u64,
    /// Sort hash to validate cursor authenticity.
    sort_hash: u64,
    /// Decoded cursor, set during `init`.
    cursor: Option<crate::query::cursor::CursorData>,
    /// Whether the cursor failed validation (hash mismatch or expiry). Reject all items
    /// when true to avoid returning a full page from a stale or mismatched cursor.
    rejected: bool,
}

impl CursorProcessor {
    fn new(raw_cursor: String, predicate_hash: u64, sort_hash: u64) -> Self {
        Self {
            raw_cursor,
            predicate_hash,
            sort_hash,
            cursor: None,
            rejected: false,
        }
    }
}

impl Processor for CursorProcessor {
    fn init(&mut self, _context: &ProcessorContext) -> Result<()> {
        use crate::query::cursor::{decode_cursor, validate_cursor_expiry, validate_cursor_hashes};

        let cursor = decode_cursor(&self.raw_cursor)
            .ok_or_else(|| anyhow::anyhow!("cursor vertex: failed to decode cursor"))?;

        // Validate hashes against the current query so a cursor produced by a different
        // query shape cannot page through unrelated results.
        if !validate_cursor_hashes(&cursor, self.predicate_hash, self.sort_hash) {
            self.rejected = true;
            self.cursor = Some(cursor);
            return Ok(());
        }

        // Validate expiry using the system clock. Timestamps are i64 ms since epoch;
        // saturate to i64::MAX on the (practically impossible) overflow rather than truncating.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0);

        if !validate_cursor_expiry(&cursor, now_ms) {
            self.rejected = true;
            self.cursor = Some(cursor);
            return Ok(());
        }

        self.cursor = Some(cursor);
        Ok(())
    }

    fn process(
        &mut self,
        _ordinal: u32,
        inbox: &mut dyn Inbox,
        outbox: &mut dyn Outbox,
    ) -> Result<bool> {
        use crate::query::cursor::is_after_cursor;

        if self.rejected {
            // Drain and discard: cursor was rejected (hash mismatch or expired).
            inbox.drain(&mut |_| {});
            return Ok(true);
        }

        let Some(cursor) = &self.cursor else {
            // init was not called — drain and signal done to avoid a spin.
            inbox.drain(&mut |_| {});
            return Ok(true);
        };

        // Forward only records that are strictly after the cursor position.
        inbox.drain(&mut |item| {
            let (key, record) = dag_row(&item);
            if is_after_cursor(key, record, cursor) {
                outbox.offer(0, item);
            }
        });

        Ok(false)
    }

    fn complete(&mut self, _outbox: &mut dyn Outbox) -> Result<bool> {
        Ok(true)
    }

    fn is_cooperative(&self) -> bool {
        true
    }

    fn close(&mut self) {
        self.cursor = None;
    }
}

/// Supplier for `CursorProcessor`.
pub struct CursorProcessorSupplier {
    /// Base64url-encoded cursor string from the vertex config.
    pub raw_cursor: String,
    /// Predicate hash for validating cursor authenticity.
    pub predicate_hash: u64,
    /// Sort hash for validating cursor authenticity.
    pub sort_hash: u64,
}

impl ProcessorSupplier for CursorProcessorSupplier {
    fn get(&self, count: u32) -> Vec<Box<dyn Processor>> {
        (0..count)
            .map(|_| {
                Box::new(CursorProcessor::new(
                    self.raw_cursor.clone(),
                    self.predicate_hash,
                    self.sort_hash,
                )) as Box<dyn Processor>
            })
            .collect()
    }

    fn clone_supplier(&self) -> Box<dyn ProcessorSupplier> {
        Box::new(CursorProcessorSupplier {
            raw_cursor: self.raw_cursor.clone(),
            predicate_hash: self.predicate_hash,
            sort_hash: self.sort_hash,
        })
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::map_unwrap_or
)]
mod tests {
    use topgun_core::messages::base::{PredicateNode, PredicateOp};

    use super::*;
    use crate::dag::executor::{VecDequeInbox, VecDequeOutbox};
    use crate::dag::types::ProcessorContext;

    fn make_context() -> ProcessorContext {
        ProcessorContext {
            node_id: "test-node".to_string(),
            global_processor_index: 0,
            local_processor_index: 0,
            total_parallelism: 1,
            vertex_name: "test".to_string(),
            partition_ids: vec![0],
        }
    }

    fn make_map_item(pairs: &[(&str, rmpv::Value)]) -> rmpv::Value {
        rmpv::Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (rmpv::Value::String((*k).into()), v.clone()))
                .collect(),
        )
    }

    fn get_f64_field(item: &rmpv::Value, field: &str) -> Option<f64> {
        get_field(item, field).and_then(rmpv_to_f64)
    }

    // --- FilterProcessor ---

    #[test]
    fn filter_passes_matching_items() {
        let predicate = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("status".to_string()),
            value: Some(rmpv::Value::String("active".into())),
            ..Default::default()
        };

        let mut proc = FilterProcessor::new(predicate);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(16);
        inbox.push(make_map_item(&[(
            "status",
            rmpv::Value::String("active".into()),
        )]));
        inbox.push(make_map_item(&[(
            "status",
            rmpv::Value::String("inactive".into()),
        )]));
        inbox.push(make_map_item(&[(
            "status",
            rmpv::Value::String("active".into()),
        )]));

        let mut outbox = VecDequeOutbox::new(1, 16);
        let done = proc.process(0, &mut inbox, &mut outbox).unwrap();
        assert!(!done); // filter never self-completes

        let drained: Vec<_> = outbox.drain_bucket(0).collect();
        assert_eq!(drained.len(), 2, "only 2 active items should pass");
    }

    /// TG-PRED-001: the executor lets other tasks run between two calls, so one call
    /// ends once it has worked for its turn.
    #[test]
    fn a_costly_filter_ends_its_turn_after_a_record() {
        let (predicate, text) = crate::service::domain::predicate::costly_match();
        let mut proc = FilterProcessor::new(predicate);
        let mut inbox = VecDequeInbox::new(16);
        for _ in 0..3 {
            inbox.push(make_map_item(&[("t", text.as_str().into())]));
        }
        let mut outbox = VecDequeOutbox::new(1, 16);
        for left in [2, 1, 0] {
            assert!(!proc.process(0, &mut inbox, &mut outbox).unwrap());
            assert_eq!(inbox.len(), left, "records after this turn");
        }
        assert_eq!(outbox.drain_bucket(0).count(), 3);
    }

    // --- ProjectProcessor ---

    #[test]
    fn project_retains_only_specified_fields() {
        let mut proc = ProjectProcessor::new(vec!["name".to_string()]);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(4);
        inbox.push(make_map_item(&[
            ("name", rmpv::Value::String("Alice".into())),
            ("age", rmpv::Value::Integer(30.into())),
        ]));

        let mut outbox = VecDequeOutbox::new(1, 4);
        proc.process(0, &mut inbox, &mut outbox).unwrap();

        let items: Vec<_> = outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 1);
        if let rmpv::Value::Map(pairs) = &items[0] {
            assert_eq!(pairs.len(), 1, "only 'name' should remain");
            assert_eq!(pairs[0].0, rmpv::Value::String("name".into()));
        } else {
            panic!("expected Map");
        }
    }

    // --- AggregateProcessor ---

    #[test]
    fn aggregate_groups_by_field() {
        // COUNT-only mode (no field aggregations requested).
        let mut proc = AggregateProcessor::new(vec!["category".to_string()], vec![]);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(16);
        for _ in 0..3 {
            inbox.push(make_map_item(&[(
                "category",
                rmpv::Value::String("A".into()),
            )]));
        }
        for _ in 0..2 {
            inbox.push(make_map_item(&[(
                "category",
                rmpv::Value::String("B".into()),
            )]));
        }

        let mut outbox = VecDequeOutbox::new(1, 16);
        proc.process(0, &mut inbox, &mut outbox).unwrap();

        let mut emit_outbox = VecDequeOutbox::new(1, 16);
        let done = proc.complete(&mut emit_outbox).unwrap();
        assert!(done);

        let items: Vec<_> = emit_outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 2, "two distinct groups (A and B)");

        // Find group A by its typed group-by column (no longer the encoded __key).
        let group_a = items.iter().find(|item| {
            get_field(item, "category")
                .map(|v| v == &rmpv::Value::String("A".into()))
                .unwrap_or(false)
        });
        assert!(group_a.is_some(), "group A should be in results");
        assert_eq!(
            get_f64_field(group_a.unwrap(), "__count").unwrap() as u64,
            3
        );

        let group_b = items.iter().find(|item| {
            get_field(item, "category")
                .map(|v| v == &rmpv::Value::String("B".into()))
                .unwrap_or(false)
        });
        assert!(group_b.is_some(), "group B should be in results");
        assert_eq!(
            get_f64_field(group_b.unwrap(), "__count").unwrap() as u64,
            2
        );

        // No-leak: a COUNT-only (groupBy-only) aggregate must not emit any field-aggregate
        // keys — neither the legacy unqualified __sum/__min/__max nor any __<func>_<field>.
        for item in &items {
            assert!(get_field(item, "__sum").is_none(), "no legacy __sum leak");
            assert!(get_field(item, "__min").is_none(), "no legacy __min leak");
            assert!(get_field(item, "__max").is_none(), "no legacy __max leak");
            if let rmpv::Value::Map(p) = item {
                for (k, _) in p {
                    if let Some(s) = k.as_str() {
                        assert!(
                            !(s.starts_with("__sum_")
                                || s.starts_with("__min_")
                                || s.starts_with("__max_")
                                || s.starts_with("__avg_")),
                            "unexpected field-aggregate key leaked: {s}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn aggregate_emits_only_requested_field_qualified_keys() {
        // SUM + MIN over `price`; MAX/AVG NOT requested, so must be absent.
        let mut proc = AggregateProcessor::new(
            vec!["category".to_string()],
            vec![
                Aggregation {
                    func: AggFunc::Sum,
                    field: Some("price".to_string()),
                },
                Aggregation {
                    func: AggFunc::Min,
                    field: Some("price".to_string()),
                },
            ],
        );
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        // Group "a": price 10 + 25 => sum 35, min 10, count 2 (sum != count, non-degenerate).
        let mut inbox = VecDequeInbox::new(16);
        for price in [10i64, 25] {
            inbox.push(make_map_item(&[
                ("category", rmpv::Value::String("a".into())),
                ("price", rmpv::Value::Integer(price.into())),
            ]));
        }
        // Group "b": price 50 => sum 50, min 50, count 1.
        inbox.push(make_map_item(&[
            ("category", rmpv::Value::String("b".into())),
            ("price", rmpv::Value::Integer(50.into())),
        ]));

        let mut sink = VecDequeOutbox::new(1, 16);
        proc.process(0, &mut inbox, &mut sink).unwrap();
        let mut out = VecDequeOutbox::new(1, 16);
        proc.complete(&mut out).unwrap();
        let items: Vec<_> = out.drain_bucket(0).collect();
        assert_eq!(items.len(), 2);

        let group = |k: &str| {
            items
                .iter()
                .find(|it| get_field(it, "category") == Some(&rmpv::Value::String(k.into())))
                .cloned()
                .unwrap()
        };

        let a = group("a");
        assert_eq!(get_f64_field(&a, "__count").unwrap() as u64, 2);
        // SUM round-trips as a MsgPack Integer (integer-valued field), not F64.
        assert_eq!(
            get_field(&a, "__sum_price"),
            Some(&rmpv::Value::Integer(35.into())),
            "sum of integer prices must be an integer 35"
        );
        assert_eq!(
            get_field(&a, "__min_price"),
            Some(&rmpv::Value::Integer(10.into()))
        );
        // Non-degenerate: sum (35) is distinct from count (2).
        assert_ne!(
            get_f64_field(&a, "__sum_price"),
            get_f64_field(&a, "__count")
        );

        let b = group("b");
        assert_eq!(get_f64_field(&b, "__count").unwrap() as u64, 1);
        assert_eq!(
            get_field(&b, "__sum_price"),
            Some(&rmpv::Value::Integer(50.into()))
        );

        // MAX and AVG were NOT requested -> must be absent; legacy keys never present.
        for it in &items {
            assert!(get_field(it, "__max_price").is_none(), "MAX not requested");
            assert!(get_field(it, "__avg_price").is_none(), "AVG not requested");
            assert!(get_field(it, "__sum").is_none(), "no legacy __sum");
        }
    }

    /// GROUP BY must keep null/missing as one "no value" group, the empty string
    /// as its own group, and never collapse them together. Pre-fix, all three
    /// landed in a single `""` bucket (count 4) with a stringified `""` column —
    /// so the assertions below (a distinct Nil group + a distinct "" group) are a
    /// negative control on the old behavior.
    #[test]
    fn group_by_null_missing_collapse_empty_string_distinct() {
        let mut proc = AggregateProcessor::new(vec!["cat".to_string()], vec![]);
        proc.init(&make_context()).unwrap();

        let mut inbox = VecDequeInbox::new(16);
        // null + missing collapse into one group (2 rows).
        inbox.push(make_map_item(&[("cat", rmpv::Value::Nil)]));
        inbox.push(make_map_item(&[("other", rmpv::Value::Integer(1.into()))]));
        // empty string is a real, distinct value (1 row).
        inbox.push(make_map_item(&[("cat", rmpv::Value::String("".into()))]));
        // a normal value (1 row).
        inbox.push(make_map_item(&[("cat", rmpv::Value::String("x".into()))]));

        proc.process(0, &mut inbox, &mut VecDequeOutbox::new(1, 16))
            .unwrap();
        let mut out = VecDequeOutbox::new(1, 16);
        proc.complete(&mut out).unwrap();
        let items: Vec<_> = out.drain_bucket(0).collect();

        assert_eq!(
            items.len(),
            3,
            "three groups: {{null,missing}}, {{\"\"}}, {{\"x\"}}"
        );

        // The Nil group carries null + missing → count 2, emitted column is Nil.
        let nil_group = items
            .iter()
            .find(|it| get_field(it, "cat") == Some(&rmpv::Value::Nil))
            .expect("a Nil group must exist (null + missing)");
        assert_eq!(
            get_f64_field(nil_group, "__count").unwrap() as u64,
            2,
            "null and missing collapse into one group of 2"
        );

        // The empty-string group is distinct from the Nil group.
        let empty_group = items
            .iter()
            .find(|it| get_field(it, "cat") == Some(&rmpv::Value::String("".into())))
            .expect("empty-string is its own group, distinct from null");
        assert_eq!(get_f64_field(empty_group, "__count").unwrap() as u64, 1);

        let x_group = items
            .iter()
            .find(|it| get_field(it, "cat") == Some(&rmpv::Value::String("x".into())))
            .expect("the 'x' group must exist");
        assert_eq!(get_f64_field(x_group, "__count").unwrap() as u64, 1);
    }

    /// The emitted group-by column preserves the original type (no stringification),
    /// for both single numeric keys and composite keys. Pre-fix every group column
    /// was a `String` (the joined bucket key), so an `Integer(30)` assertion fails
    /// on the old behavior.
    #[test]
    fn group_by_preserves_numeric_and_composite_key_types() {
        // Single numeric key: GROUP BY age.
        let mut proc = AggregateProcessor::new(vec!["age".to_string()], vec![]);
        proc.init(&make_context()).unwrap();
        let mut inbox = VecDequeInbox::new(8);
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(30.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(30.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(40.into()))]));
        proc.process(0, &mut inbox, &mut VecDequeOutbox::new(1, 8))
            .unwrap();
        let mut out = VecDequeOutbox::new(1, 8);
        proc.complete(&mut out).unwrap();
        let items: Vec<_> = out.drain_bucket(0).collect();
        assert_eq!(items.len(), 2, "two numeric groups: 30 and 40");
        let g30 = items
            .iter()
            .find(|it| get_field(it, "age") == Some(&rmpv::Value::Integer(30.into())))
            .expect("group age=30 must be emitted as a typed Integer, not \"30\"");
        assert_eq!(get_f64_field(g30, "__count").unwrap() as u64, 2);

        // Composite key: GROUP BY (region, tier) round-trips both columns typed and
        // does not alias across groups.
        let mut proc =
            AggregateProcessor::new(vec!["region".to_string(), "tier".to_string()], vec![]);
        proc.init(&make_context()).unwrap();
        let mut inbox = VecDequeInbox::new(8);
        inbox.push(make_map_item(&[
            ("region", rmpv::Value::String("eu".into())),
            ("tier", rmpv::Value::Integer(1.into())),
        ]));
        inbox.push(make_map_item(&[
            ("region", rmpv::Value::String("eu".into())),
            ("tier", rmpv::Value::Integer(2.into())),
        ]));
        proc.process(0, &mut inbox, &mut VecDequeOutbox::new(1, 8))
            .unwrap();
        let mut out = VecDequeOutbox::new(1, 8);
        proc.complete(&mut out).unwrap();
        let items: Vec<_> = out.drain_bucket(0).collect();
        assert_eq!(
            items.len(),
            2,
            "composite (eu,1) and (eu,2) are distinct groups"
        );
        for it in &items {
            assert_eq!(
                get_field(it, "region"),
                Some(&rmpv::Value::String("eu".into())),
                "region column is a typed String"
            );
            assert!(
                matches!(get_field(it, "tier"), Some(rmpv::Value::Integer(_))),
                "tier column preserves its Integer type"
            );
        }
    }

    /// AVG over a group with zero numeric observations emits Nil (the SQL/DataFusion
    /// result for AVG of an empty set), not 0.0. Pre-fix this returned `F64(0.0)`,
    /// so the `Nil` assertion is a negative control.
    #[test]
    fn avg_over_empty_numeric_group_emits_nil() {
        let mut proc = AggregateProcessor::new(
            vec!["cat".to_string()],
            vec![Aggregation {
                func: AggFunc::Avg,
                field: Some("price".to_string()),
            }],
        );
        proc.init(&make_context()).unwrap();

        let mut inbox = VecDequeInbox::new(8);
        // Two rows in group "x" but `price` is non-numeric → zero numeric observations.
        inbox.push(make_map_item(&[
            ("cat", rmpv::Value::String("x".into())),
            ("price", rmpv::Value::String("n/a".into())),
        ]));
        inbox.push(make_map_item(&[("cat", rmpv::Value::String("x".into()))]));

        proc.process(0, &mut inbox, &mut VecDequeOutbox::new(1, 8))
            .unwrap();
        let mut out = VecDequeOutbox::new(1, 8);
        proc.complete(&mut out).unwrap();
        let items: Vec<_> = out.drain_bucket(0).collect();
        assert_eq!(items.len(), 1);
        assert_eq!(get_f64_field(&items[0], "__count").unwrap() as u64, 2);
        assert_eq!(
            get_field(&items[0], "__avg_price"),
            Some(&rmpv::Value::Nil),
            "AVG of zero numeric observations must be Nil, not 0.0"
        );
    }

    // --- CombineProcessor ---

    #[test]
    fn combine_merges_partial_aggregates() {
        let mut proc = CombineProcessor::new();
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        // Two partial aggregates for group "A" with count=3 and count=2.
        let mut inbox = VecDequeInbox::new(8);
        inbox.push(rmpv::Value::Map(vec![
            (
                rmpv::Value::String("__key".into()),
                rmpv::Value::String("A".into()),
            ),
            (
                rmpv::Value::String("__count".into()),
                rmpv::Value::Integer(3u64.into()),
            ),
            (rmpv::Value::String("__sum".into()), rmpv::Value::F64(30.0)),
            (
                rmpv::Value::String("__min".into()),
                rmpv::Value::Integer(5.into()),
            ),
            (
                rmpv::Value::String("__max".into()),
                rmpv::Value::Integer(15.into()),
            ),
        ]));
        inbox.push(rmpv::Value::Map(vec![
            (
                rmpv::Value::String("__key".into()),
                rmpv::Value::String("A".into()),
            ),
            (
                rmpv::Value::String("__count".into()),
                rmpv::Value::Integer(2u64.into()),
            ),
            (rmpv::Value::String("__sum".into()), rmpv::Value::F64(20.0)),
            (
                rmpv::Value::String("__min".into()),
                rmpv::Value::Integer(3.into()),
            ),
            (
                rmpv::Value::String("__max".into()),
                rmpv::Value::Integer(12.into()),
            ),
        ]));

        let mut outbox = VecDequeOutbox::new(1, 8);
        proc.process(0, &mut inbox, &mut outbox).unwrap();

        let mut emit_outbox = VecDequeOutbox::new(1, 8);
        proc.complete(&mut emit_outbox).unwrap();

        let items: Vec<_> = emit_outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 1);

        // Combined: count=5, sum=50.0
        assert_eq!(get_f64_field(&items[0], "__count").unwrap() as u64, 5);
        assert!((get_f64_field(&items[0], "__sum").unwrap() - 50.0).abs() < 1e-9);
        // min=3, max=15 after merge
        assert_eq!(get_f64_field(&items[0], "__min").unwrap() as i64, 3);
        assert_eq!(get_f64_field(&items[0], "__max").unwrap() as i64, 15);
    }

    // --- CollectorProcessor ---

    #[test]
    fn collector_accumulates_all_items() {
        let mut proc = CollectorProcessor::new();
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(8);
        for i in 0..5i64 {
            inbox.push(rmpv::Value::Integer(i.into()));
        }

        let mut outbox = VecDequeOutbox::new(1, 8);
        proc.process(0, &mut inbox, &mut outbox).unwrap();
        // complete() emits accumulated results to outbox bucket 0.
        proc.complete(&mut outbox).unwrap();

        let results: Vec<_> = outbox.drain_bucket(0).collect();
        assert_eq!(results.len(), 5);
        for (i, item) in results.iter().enumerate() {
            assert_eq!(*item, rmpv::Value::Integer((i as i64).into()));
        }
    }

    #[test]
    fn collector_take_results_clears_internal_vec() {
        let mut proc = CollectorProcessor::new();
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(4);
        inbox.push(rmpv::Value::Boolean(true));
        let mut outbox = VecDequeOutbox::new(1, 4);
        proc.process(0, &mut inbox, &mut outbox).unwrap();

        let first = proc.take_results();
        assert_eq!(first.len(), 1);

        let second = proc.take_results();
        assert!(second.is_empty(), "take_results should clear the vec");
    }

    // --- SortProcessor ---

    #[test]
    fn sort_ascending_by_age() {
        let mut proc = SortProcessor::new(vec![("age".to_string(), SortDirection::Asc)]);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(16);
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(30.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(10.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(20.into()))]));

        let mut outbox = VecDequeOutbox::new(1, 16);
        let done = proc.process(0, &mut inbox, &mut outbox).unwrap();
        assert!(!done, "sort should not self-complete during process");

        let mut emit_outbox = VecDequeOutbox::new(1, 16);
        let done = proc.complete(&mut emit_outbox).unwrap();
        assert!(done);

        let items: Vec<_> = emit_outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 3);
        assert_eq!(get_f64_field(&items[0], "age").unwrap() as i64, 10);
        assert_eq!(get_f64_field(&items[1], "age").unwrap() as i64, 20);
        assert_eq!(get_f64_field(&items[2], "age").unwrap() as i64, 30);
    }

    #[test]
    fn sort_descending_by_age() {
        let mut proc = SortProcessor::new(vec![("age".to_string(), SortDirection::Desc)]);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(16);
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(30.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(10.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(20.into()))]));

        let mut outbox = VecDequeOutbox::new(1, 16);
        proc.process(0, &mut inbox, &mut outbox).unwrap();

        let mut emit_outbox = VecDequeOutbox::new(1, 16);
        proc.complete(&mut emit_outbox).unwrap();

        let items: Vec<_> = emit_outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 3);
        assert_eq!(get_f64_field(&items[0], "age").unwrap() as i64, 30);
        assert_eq!(get_f64_field(&items[1], "age").unwrap() as i64, 20);
        assert_eq!(get_f64_field(&items[2], "age").unwrap() as i64, 10);
    }

    #[test]
    fn sort_multi_field_status_asc_then_age_desc() {
        let mut proc = SortProcessor::new(vec![
            ("status".to_string(), SortDirection::Asc),
            ("age".to_string(), SortDirection::Desc),
        ]);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(16);
        inbox.push(make_map_item(&[
            ("status", rmpv::Value::String("b".into())),
            ("age", rmpv::Value::Integer(25.into())),
        ]));
        inbox.push(make_map_item(&[
            ("status", rmpv::Value::String("a".into())),
            ("age", rmpv::Value::Integer(20.into())),
        ]));
        inbox.push(make_map_item(&[
            ("status", rmpv::Value::String("a".into())),
            ("age", rmpv::Value::Integer(30.into())),
        ]));
        inbox.push(make_map_item(&[
            ("status", rmpv::Value::String("b".into())),
            ("age", rmpv::Value::Integer(10.into())),
        ]));

        let mut outbox = VecDequeOutbox::new(1, 16);
        proc.process(0, &mut inbox, &mut outbox).unwrap();

        let mut emit_outbox = VecDequeOutbox::new(1, 16);
        proc.complete(&mut emit_outbox).unwrap();

        let items: Vec<_> = emit_outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 4);

        // status="a" first (asc), then within "a" age desc: 30, 20
        assert_eq!(get_field(&items[0], "status").unwrap().as_str(), Some("a"));
        assert_eq!(get_f64_field(&items[0], "age").unwrap() as i64, 30);
        assert_eq!(get_field(&items[1], "status").unwrap().as_str(), Some("a"));
        assert_eq!(get_f64_field(&items[1], "age").unwrap() as i64, 20);

        // status="b" second, age desc: 25, 10
        assert_eq!(get_field(&items[2], "status").unwrap().as_str(), Some("b"));
        assert_eq!(get_f64_field(&items[2], "age").unwrap() as i64, 25);
        assert_eq!(get_field(&items[3], "status").unwrap().as_str(), Some("b"));
        assert_eq!(get_f64_field(&items[3], "age").unwrap() as i64, 10);
    }

    #[test]
    fn sort_nil_missing_fields_sort_last() {
        let mut proc = SortProcessor::new(vec![("score".to_string(), SortDirection::Asc)]);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(16);
        inbox.push(make_map_item(&[("score", rmpv::Value::Nil)]));
        inbox.push(make_map_item(&[("score", rmpv::Value::Integer(5.into()))]));
        inbox.push(make_map_item(&[(
            "name",
            rmpv::Value::String("no_score".into()),
        )])); // missing field
        inbox.push(make_map_item(&[("score", rmpv::Value::Integer(1.into()))]));

        let mut outbox = VecDequeOutbox::new(1, 16);
        proc.process(0, &mut inbox, &mut outbox).unwrap();

        let mut emit_outbox = VecDequeOutbox::new(1, 16);
        proc.complete(&mut emit_outbox).unwrap();

        let items: Vec<_> = emit_outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 4);

        // Non-nil items first in ascending order
        assert_eq!(get_f64_field(&items[0], "score").unwrap() as i64, 1);
        assert_eq!(get_f64_field(&items[1], "score").unwrap() as i64, 5);

        // Nil/missing items last
        let score_2 = get_field(&items[2], "score");
        let score_3 = get_field(&items[3], "score");
        let is_nil_or_missing =
            |v: Option<&rmpv::Value>| v.is_none() || matches!(v, Some(rmpv::Value::Nil));
        assert!(
            is_nil_or_missing(score_2),
            "third item should have nil/missing score"
        );
        assert!(
            is_nil_or_missing(score_3),
            "fourth item should have nil/missing score"
        );
    }

    /// The rows of one `SortProcessor` over `rows`, sorted by `field`.
    fn sorted_by(
        field: &str,
        direction: SortDirection,
        rows: Vec<rmpv::Value>,
    ) -> Vec<rmpv::Value> {
        let mut proc = SortProcessor::new(vec![(field.to_string(), direction)]);
        proc.init(&make_context()).unwrap();
        let mut inbox = VecDequeInbox::new(16);
        for row in rows {
            inbox.push(row);
        }
        let mut outbox = VecDequeOutbox::new(1, 16);
        proc.process(0, &mut inbox, &mut outbox).unwrap();
        proc.complete(&mut outbox).unwrap();
        outbox.drain_bucket(0).collect()
    }

    /// The keys of `rows` a client gets one page of one row at a time, sorted by `field`
    /// ascending; stops after one row more than there are.
    fn paged_one_by_one(field: &str, rows: &[rmpv::Value]) -> Vec<String> {
        use crate::query::cursor::{build_next_cursor, SortValue};

        let template = [SortValue {
            field: field.to_string(),
            value: serde_json::Value::Null,
            direction: SortDirection::Asc,
        }];
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let mut keys: Vec<String> = Vec::new();
        let mut last: Option<rmpv::Value> = None;
        while keys.len() <= rows.len() {
            let after = match &last {
                None => rows.to_vec(),
                Some(row) => {
                    let (key, record) = dag_row(row);
                    let cursor = build_next_cursor(key, record, &template, 0, 0, now_ms);
                    let mut proc = CursorProcessor::new(cursor, 0, 0);
                    proc.init(&make_context()).unwrap();
                    let mut inbox = VecDequeInbox::new(16);
                    for row in rows {
                        inbox.push(row.clone());
                    }
                    let mut outbox = VecDequeOutbox::new(1, 16);
                    proc.process(0, &mut inbox, &mut outbox).unwrap();
                    outbox.drain_bucket(0).collect()
                }
            };
            let Some(row) = sorted_by(field, SortDirection::Asc, after)
                .into_iter()
                .next()
            else {
                break;
            };
            keys.push(dag_row(&row).0.to_string());
            last = Some(row);
        }
        keys
    }

    fn row_keys(rows: &[rmpv::Value]) -> Vec<&str> {
        rows.iter().map(|row| dag_row(row).0).collect()
    }

    #[test]
    fn missing_sorts_first_under_desc() {
        let items = sorted_by(
            "score",
            SortDirection::Desc,
            vec![
                make_map_item(&[("score", rmpv::Value::Integer(1.into()))]),
                make_map_item(&[("score", rmpv::Value::Nil)]),
                make_map_item(&[("score", rmpv::Value::Integer(5.into()))]),
            ],
        );
        let scores: Vec<_> = items
            .iter()
            .map(|i| get_field(i, "score").unwrap())
            .collect();
        assert_eq!(
            scores,
            [
                &rmpv::Value::Nil,
                &rmpv::Value::from(5),
                &rmpv::Value::from(1)
            ]
        );
    }

    /// Three records that tie on `v` and hold fields named like a key, in the order
    /// opposite to their keys'.
    fn rows_with_their_own_key_fields() -> Vec<rmpv::Value> {
        [("k1", "z"), ("k2", "y"), ("k3", "x")]
            .into_iter()
            .map(|(key, own)| {
                let record = make_map_item(&[
                    ("key", rmpv::Value::from(own)),
                    ("_key", rmpv::Value::from(own)),
                    ("v", rmpv::Value::from(1)),
                ]);
                inject_key(key, record)
            })
            .rev()
            .collect()
    }

    #[test]
    fn ties_use_the_record_key_not_a_field_named_key() {
        let rows = rows_with_their_own_key_fields();
        let sorted = sorted_by("v", SortDirection::Asc, rows.clone());
        assert_eq!(row_keys(&sorted), ["k1", "k2", "k3"]);
        let sorted = sorted_by("v", SortDirection::Desc, rows.clone());
        assert_eq!(row_keys(&sorted), ["k1", "k2", "k3"]);
        let sorted = sorted_by("_key", SortDirection::Desc, rows);
        assert_eq!(row_keys(&sorted), ["k3", "k2", "k1"]);
    }

    #[test]
    fn a_scalar_record_has_no_fields() {
        let rows = [("c", 1), ("a", 2), ("b", 3)]
            .map(|(key, n)| inject_key(key, rmpv::Value::from(n)))
            .to_vec();
        let sorted = sorted_by("_value", SortDirection::Desc, rows);
        assert_eq!(row_keys(&sorted), ["a", "b", "c"]);
    }

    fn tied_groups() -> Vec<rmpv::Value> {
        ["S1:c", "S1:a", "S1:b"]
            .into_iter()
            .map(|group| {
                make_map_item(&[
                    ("__count", rmpv::Value::from(2)),
                    ("__key", rmpv::Value::from(group)),
                ])
            })
            .collect()
    }

    #[test]
    fn aggregate_rows_tie_by_group_key() {
        let sorted = sorted_by("__count", SortDirection::Desc, tied_groups());
        assert_eq!(row_keys(&sorted), ["S1:a", "S1:b", "S1:c"]);
    }

    #[test]
    fn paging_a_map_whose_records_hold_a_key_field_returns_each_row_once() {
        let rows = rows_with_their_own_key_fields();
        assert_eq!(paged_one_by_one("v", &rows), ["k1", "k2", "k3"]);
    }

    #[test]
    fn paging_tied_groups_returns_each_group_once() {
        assert_eq!(
            paged_one_by_one("__count", &tied_groups()),
            ["S1:a", "S1:b", "S1:c"]
        );
    }

    // --- LimitProcessor ---

    #[test]
    fn limit_returns_at_most_n_items() {
        let mut proc = LimitProcessor::new(3);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(16);
        for i in 0..10i64 {
            inbox.push(rmpv::Value::Integer(i.into()));
        }

        let mut outbox = VecDequeOutbox::new(1, 16);
        let done = proc.process(0, &mut inbox, &mut outbox).unwrap();
        assert!(
            done,
            "limit should signal completion after emitting limit items"
        );

        let items: Vec<_> = outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], rmpv::Value::Integer(0.into()));
        assert_eq!(items[1], rmpv::Value::Integer(1.into()));
        assert_eq!(items[2], rmpv::Value::Integer(2.into()));
    }

    #[test]
    fn limit_zero_returns_no_items() {
        let mut proc = LimitProcessor::new(0);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(8);
        inbox.push(rmpv::Value::Integer(1.into()));
        inbox.push(rmpv::Value::Integer(2.into()));

        let mut outbox = VecDequeOutbox::new(1, 8);
        let done = proc.process(0, &mut inbox, &mut outbox).unwrap();
        assert!(done, "limit 0 should immediately signal completion");

        let items: Vec<_> = outbox.drain_bucket(0).collect();
        assert!(items.is_empty(), "limit 0 should emit no items");
    }

    #[test]
    fn limit_with_fewer_items_than_limit() {
        let mut proc = LimitProcessor::new(10);
        let ctx = make_context();
        proc.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(8);
        inbox.push(rmpv::Value::Integer(1.into()));
        inbox.push(rmpv::Value::Integer(2.into()));

        let mut outbox = VecDequeOutbox::new(1, 8);
        let done = proc.process(0, &mut inbox, &mut outbox).unwrap();
        assert!(!done, "should not complete when fewer items than limit");

        let items: Vec<_> = outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 2, "all available items should pass through");
    }

    // --- Sort + Limit integration ---

    #[test]
    fn sort_then_limit_returns_top_n() {
        // Simulate sort -> limit pipeline: sort desc by age, limit 2
        let mut sort = SortProcessor::new(vec![("age".to_string(), SortDirection::Desc)]);
        let ctx = make_context();
        sort.init(&ctx).unwrap();

        let mut inbox = VecDequeInbox::new(16);
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(10.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(30.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(20.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(40.into()))]));
        inbox.push(make_map_item(&[("age", rmpv::Value::Integer(50.into()))]));

        let mut sort_outbox = VecDequeOutbox::new(1, 16);
        sort.process(0, &mut inbox, &mut sort_outbox).unwrap();

        let mut sort_emit_outbox = VecDequeOutbox::new(1, 16);
        sort.complete(&mut sort_emit_outbox).unwrap();

        // Feed sorted output into LimitProcessor
        let mut limit = LimitProcessor::new(2);
        limit.init(&ctx).unwrap();

        let mut limit_inbox = VecDequeInbox::new(16);
        for item in sort_emit_outbox.drain_bucket(0) {
            limit_inbox.push(item);
        }

        let mut limit_outbox = VecDequeOutbox::new(1, 16);
        limit
            .process(0, &mut limit_inbox, &mut limit_outbox)
            .unwrap();

        let items: Vec<_> = limit_outbox.drain_bucket(0).collect();
        assert_eq!(items.len(), 2, "limit 2 should return exactly 2 items");
        assert_eq!(get_f64_field(&items[0], "age").unwrap() as i64, 50);
        assert_eq!(get_f64_field(&items[1], "age").unwrap() as i64, 40);
    }

    // --- SortProcessorSupplier ---

    #[test]
    fn sort_supplier_creates_correct_count() {
        let supplier = SortProcessorSupplier {
            sort_fields: vec![("age".to_string(), SortDirection::Asc)],
        };
        let processors = supplier.get(3);
        assert_eq!(processors.len(), 3);

        let cloned = supplier.clone_supplier();
        let cloned_procs = cloned.get(1);
        assert_eq!(cloned_procs.len(), 1);
    }

    // --- LimitProcessorSupplier ---

    #[test]
    fn limit_supplier_creates_correct_count() {
        let supplier = LimitProcessorSupplier { limit: 5 };
        let processors = supplier.get(2);
        assert_eq!(processors.len(), 2);

        let cloned = supplier.clone_supplier();
        let cloned_procs = cloned.get(1);
        assert_eq!(cloned_procs.len(), 1);
    }

    // --- ScanProcessor over a write-behind store ---

    /// Five durable 3 MiB rows `d0..d4` in redb, a write-behind store over it,
    /// and `d3` staged through it with a newer value. Nothing is resident. At
    /// the default batch cost redb pages the map as `[d0,d1]`, `[d2,d3]`, `[d4]`.
    async fn big_map_with_a_staged_key() -> (Arc<RecordStoreFactory>, tempfile::TempDir) {
        use crate::storage::datastores::{RedbDataStore, WriteBehindConfig, WriteBehindDataStore};
        use crate::storage::map_data_store::MapDataStore;
        use crate::storage::StorageConfig;
        use topgun_core::types::Value;

        let lww = |value: String, millis: u64| RecordValue::Lww {
            value: Value::String(value),
            timestamp: Timestamp {
                millis,
                counter: 0,
                node_id: "n".to_string(),
            },
            ttl_ms: None,
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let redb = Arc::new(RedbDataStore::new(dir.path().join("big.redb")).expect("redb open"));
        for key in ["d0", "d1", "d2", "d3", "d4"] {
            redb.add("m", key, &lww("x".repeat(3 * 1024 * 1024), 1), 1000)
                .await
                .expect("durable row");
        }
        let store = WriteBehindDataStore::new(
            redb,
            WriteBehindConfig {
                write_delay_ms: 0,
                flush_interval_ms: 600_000,
                capacity: 0,
                ..WriteBehindConfig::default()
            },
        );
        store
            .add("m", "d3", &lww("NW".to_string(), 9), 2000)
            .await
            .expect("staged write");
        let factory = RecordStoreFactory::new(StorageConfig::default(), store, Vec::new());
        (Arc::new(factory), dir)
    }

    fn keys_of(rows: &[rmpv::Value]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                get_field(row, "_key")
                    .and_then(|key| key.as_str().map(str::to_string))
                    .unwrap_or_default()
            })
            .collect()
    }

    /// The filter ends its turn after one costly record, so what the scan hands on waits.
    #[test]
    fn a_scan_does_not_keep_the_rows_that_wait_for_the_filter() {
        const ROWS: usize = 2 * BATCH_SIZE + 100;
        let store = Arc::new(crate::storage::datastores::NullDataStore);
        let config = crate::storage::impls::StorageConfig::default();
        let factory = RecordStoreFactory::new(config, store, Vec::new());
        let mut scan = ScanProcessor::new("m".to_string(), Arc::new(factory), Vec::new(), None);
        scan.buffer = (0..ROWS)
            .map(|n| make_map_item(&[("_key", format!("k{n}").into())]))
            .collect();
        let (mut none, mut out) = (VecDequeInbox::new(0), VecDequeOutbox::new(1, 0));
        let mut inbox = VecDequeInbox::new(0);
        let mut done = false;
        while !done {
            done = scan.process(0, &mut none, &mut out).unwrap();
            for row in out.drain_bucket(0) {
                inbox.push(row);
            }
            let kept = scan.buffer.iter().filter(|row| !row.is_nil()).count();
            assert_eq!(kept + inbox.len(), ROWS, "each row is in one place");
        }
        let handed: Vec<_> = std::iter::from_fn(|| inbox.poll()).collect();
        let keys: Vec<_> = (0..ROWS).map(|n| format!("k{n}")).collect();
        assert_eq!(keys_of(&handed), keys);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bounded_scan_returns_a_staged_non_resident_key_once() {
        let (factory, _dir) = big_map_with_a_staged_key().await;

        let mut at_five = ScanProcessor::new("m".to_string(), factory.clone(), Vec::new(), Some(5));
        at_five.init(&make_context()).expect("init");
        let mut at_four = ScanProcessor::new("m".to_string(), factory, Vec::new(), Some(4));
        at_four.init(&make_context()).expect("init");

        assert_eq!(
            (keys_of(&at_five.buffer), keys_of(&at_four.buffer)),
            (
                ["d0", "d1", "d2", "d3", "d4"].map(str::to_string).to_vec(),
                ["d0", "d1", "d2", "d3", "d4"].map(str::to_string).to_vec(),
            ),
            "a staged key takes one row of the page, so the boundary row is not displaced"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_bounded_scan_returns_a_key_written_after_the_resident_snapshot_once() {
        let (factory, _dir) = big_map_with_a_staged_key().await;
        let processor = ScanProcessor::new("m".to_string(), factory, Vec::new(), Some(5));
        let mut resident: BTreeMap<String, ScanRow> = BTreeMap::new();
        resident.insert(
            "d3".to_string(),
            (
                rmpv::Value::String("old".into()),
                Timestamp {
                    millis: 1,
                    counter: 0,
                    node_id: "n".to_string(),
                },
                None,
            ),
        );

        let rows = processor.scan_bounded(resident, 5, 0).expect("scans");

        assert_eq!(
            keys_of(&rows),
            vec!["d0", "d1", "d2", "d3", "d4"],
            "a key written after the resident snapshot reaches the page once"
        );
    }

    // --- ScanProcessor serves live rows only (TG-TTL-001) ---

    mod ttl_reads {
        use std::sync::Arc;

        use topgun_core::types::Value;

        use super::{keys_of, make_context};
        use crate::dag::types::Processor;
        use crate::storage::expiry::ManualClock;
        use crate::storage::factory::test_store::TestStore;
        use crate::storage::factory::ttl_fixture::{
            expired_now, live_now, live_stamp, ts, wall_stamp, TTL_MS,
        };
        use crate::storage::factory::RecordStoreFactory;
        use crate::storage::key_writer::KeyWriteToken;
        use crate::storage::record::RecordValue;
        use crate::storage::record_store::CallerProvenance;
        use crate::storage::StorageConfig;

        use super::super::ScanProcessor;

        const MAP: &str = "m";

        fn lww(millis: u64, ttl_ms: Option<u64>) -> RecordValue {
            RecordValue::Lww {
                value: Value::String("v".to_string()),
                timestamp: ts(millis),
                ttl_ms,
            }
        }

        fn tombstone(millis: u64, ttl_ms: Option<u64>) -> RecordValue {
            RecordValue::Lww {
                value: Value::Null,
                timestamp: ts(millis),
                ttl_ms,
            }
        }

        fn clocked(store: Arc<TestStore>, now: u64) -> (Arc<RecordStoreFactory>, Arc<ManualClock>) {
            let clock = Arc::new(ManualClock::new(now));
            let factory = RecordStoreFactory::new(StorageConfig::default(), store, Vec::new())
                .with_clock(Arc::clone(&clock) as _);
            (Arc::new(factory), clock)
        }

        /// Puts `value` into the engine of partition 0, the one the test
        /// context assigns, without writing it through to the data store.
        async fn put_resident(factory: &RecordStoreFactory, key: &str, value: RecordValue) {
            factory
                .get_or_create(MAP, 0)
                .put(
                    &KeyWriteToken::for_test(MAP, key),
                    key,
                    value,
                    CallerProvenance::Replication,
                )
                .await
                .unwrap();
        }

        fn scan(factory: &Arc<RecordStoreFactory>, limit: Option<u32>) -> Vec<String> {
            let mut processor =
                ScanProcessor::new(MAP.to_string(), Arc::clone(factory), Vec::new(), limit);
            processor.init(&make_context()).expect("init");
            keys_of(&processor.buffer)
        }

        fn live_keys() -> Vec<String> {
            ["b", "c", "d"].map(str::to_string).to_vec()
        }

        /// An expired resident sorts first but never takes a top-N slot.
        #[tokio::test(flavor = "multi_thread")]
        async fn scan_processor_bounded_hides_expired_resident() {
            let w = wall_stamp();
            let (factory, _clock) = clocked(Arc::new(TestStore::new(100)), expired_now());
            put_resident(&factory, "a", lww(w, Some(TTL_MS))).await;
            for key in ["b", "c", "d"] {
                put_resident(&factory, key, lww(w, None)).await;
            }

            assert_eq!(scan(&factory, Some(2)), live_keys());
        }

        /// An expired stored row sorts first but never takes a top-N slot.
        #[tokio::test(flavor = "multi_thread")]
        async fn scan_processor_bounded_hides_expired_stored() {
            let w = wall_stamp();
            let store = Arc::new(TestStore::new(2));
            store.put_row(MAP, "a", lww(w, Some(TTL_MS)));
            for key in ["b", "c", "d"] {
                store.put_row(MAP, key, lww(w, None));
            }
            let (factory, _clock) = clocked(store, expired_now());

            assert_eq!(scan(&factory, Some(2)), live_keys());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn scan_processor_unbounded_hides_expired_stored() {
            let w = wall_stamp();
            let store = Arc::new(TestStore::new(2));
            store.put_row(MAP, "a", lww(w, Some(TTL_MS)));
            for key in ["b", "c", "d"] {
                store.put_row(MAP, key, lww(w, None));
            }
            let (factory, _clock) = clocked(store, expired_now());

            assert_eq!(scan(&factory, None), live_keys());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn scan_processor_unbounded_hides_expired_resident() {
            let w = wall_stamp();
            let (factory, _clock) = clocked(Arc::new(TestStore::new(100)), expired_now());
            put_resident(&factory, "a", lww(w, Some(TTL_MS))).await;
            for key in ["b", "c", "d"] {
                put_resident(&factory, key, lww(w, None)).await;
            }

            assert_eq!(scan(&factory, None), live_keys());
        }

        /// An expired resident still wins the merge over an older live stored
        /// row of its key, bounded and unbounded: the stored copy is never
        /// served in its place.
        #[tokio::test(flavor = "multi_thread")]
        async fn scan_processor_expired_resident_still_shadows_stored() {
            let w = wall_stamp();
            let store = Arc::new(TestStore::new(100));
            store.put_row(MAP, "a", lww(w - 1_000, None));
            store.put_row(MAP, "z", lww(w, None));
            let (factory, _clock) = clocked(store, expired_now());
            put_resident(&factory, "a", lww(w, Some(TTL_MS))).await;

            assert_eq!(scan(&factory, Some(5)), vec!["z"], "bounded");
            assert_eq!(scan(&factory, None), vec!["z"], "unbounded");
        }

        /// A resident LWW tombstone with an expired TTL shadows an older live
        /// stored row of its key: the deleted key is not resurrected.
        #[tokio::test(flavor = "multi_thread")]
        async fn scan_processor_expired_tombstone_does_not_resurrect_stored() {
            let w = wall_stamp();
            let store = Arc::new(TestStore::new(100));
            store.put_row(MAP, "a", lww(w - 1_000, None));
            store.put_row(MAP, "z", lww(w, None));
            let (factory, _clock) = clocked(store, expired_now());
            put_resident(&factory, "a", tombstone(w, Some(TTL_MS))).await;

            assert_eq!(scan(&factory, Some(5)), vec!["z"], "bounded");
            assert_eq!(scan(&factory, None), vec!["z"], "unbounded");
        }

        /// Live rows of both origins are served while the factory clock says
        /// so (one day before their stamp, ten days before wall time), up to
        /// and including the millisecond they expire, and not one later.
        #[tokio::test(flavor = "multi_thread")]
        async fn scan_processor_live_at_expiry_instant() {
            let stamp = live_stamp();
            let store = Arc::new(TestStore::new(100));
            store.put_row(MAP, "stored", lww(stamp, Some(TTL_MS)));
            let (factory, clock) = clocked(store, live_now(stamp));
            put_resident(&factory, "resident", lww(stamp, Some(TTL_MS))).await;
            let both = vec!["resident".to_string(), "stored".to_string()];

            assert_eq!(scan(&factory, Some(5)), both);
            assert_eq!(scan(&factory, None), both);
            clock.set(stamp + TTL_MS);
            assert_eq!(scan(&factory, Some(5)), both);
            assert_eq!(scan(&factory, None), both);
            clock.set(stamp + TTL_MS + 1);
            assert!(scan(&factory, Some(5)).is_empty());
            assert!(scan(&factory, None).is_empty());
        }
    }
}
