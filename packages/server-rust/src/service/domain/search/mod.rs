//! Search domain service backed by tantivy full-text search engine.
//!
//! Manages per-map tantivy `Index` instances (RAM directory), handles one-shot
//! search and live search subscriptions with ENTER/UPDATE/LEAVE delta semantics.
//! `SearchMutationObserver` indexes records and re-scores standing subscriptions
//! on every data mutation.

pub mod hybrid;
pub mod registry;
pub mod rrf;

pub use hybrid::{HybridSearchEngine, HybridSearchError, HybridSearchResult, SearchMethod};

use hybrid::{Condition, HybridSearchParams, Shared};
pub use registry::{RegistryEntry, SubscriptionRegistry};

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use tantivy::schema::Value as TantivyValue;
use tokio::sync::mpsc;
use tower::Service;

use topgun_core::messages::base::{ChangeEventType, PredicateNode};
use topgun_core::messages::hybrid::SearchMethod as WireSearchMethod;
use topgun_core::messages::hybrid::{
    HybridSearchPayload, HybridSearchRespPayload, HybridSearchResultEntry, HybridSearchSubPayload,
    HybridSearchUnsubPayload, HybridSearchUpdatePayload,
};
use topgun_core::messages::search::{SearchOptions, SearchRespPayload, SearchResultEntry};
use topgun_core::messages::Message;

use tracing::Instrument;

use crate::network::connection::{ConnectionId, ConnectionRegistry, OutboundMessage, OwedLoss};
use crate::service::domain::crdt::panic_payload_message;
use crate::service::domain::index::registry::IndexRegistry;
use crate::service::domain::index::IndexObserverFactory;
use crate::service::domain::predicate::{value_to_rmpv, QueryPatterns};
use crate::service::operation::{
    service_names, Operation, OperationContext, OperationError, OperationResponse,
};
use crate::service::registry::{ManagedService, ServiceContext};
use crate::storage::expiry::{expires_at, is_visible};
use crate::storage::mutation_observer::MutationObserver;
use crate::storage::record::{Record, RecordValue};
use crate::storage::RecordStoreFactory;

// ---------------------------------------------------------------------------
// CachedHybridResult (used by HybridSearchSubscription)
// ---------------------------------------------------------------------------

/// Last-known fused score and per-method scores for a key in a hybrid subscription.
#[derive(Debug, Clone)]
pub struct CachedHybridResult {
    pub score: f64,
    pub method_scores: HashMap<SearchMethod, f64>,
    pub value: Option<rmpv::Value>,
}

// ---------------------------------------------------------------------------
// HybridSearchSubscription
// ---------------------------------------------------------------------------

/// A standing hybrid search subscription.
pub struct HybridSearchSubscription {
    pub subscription_id: String,
    pub connection_id: ConnectionId,
    pub map_name: String,
    pub query_text: String,
    pub methods: Vec<SearchMethod>,
    pub k: usize,
    pub query_vector: Option<Vec<f32>>,
    pub predicate: Option<topgun_core::messages::base::PredicateNode>,
    pub include_value: bool,
    pub min_score: Option<f64>,
    /// Current result cache: key -> `CachedHybridResult`.
    pub current_results: DashMap<String, CachedHybridResult>,
    /// [`UNSEEDED`] from its registration until the subscribe handler has
    /// seeded `current_results`, [`MISSED`] once a notifier pass skipped it
    /// meanwhile, then [`SEEDED`]. A pass evaluates only a seeded
    /// subscription (`TG-LIVE-002`).
    seed: AtomicU8,
    /// Its last evaluation in a notifier pass failed, panicked or took too long. The
    /// log and the client are told so once, until one succeeds again
    /// (`TG-SRCH-003`).
    failing: AtomicBool,
}

/// A hybrid subscription registered by its subscribe handler and not yet
/// seeded; no notifier pass has looked at it.
const UNSEEDED: u8 = 0;
/// Not yet seeded, and a notifier pass skipped it: the handler starts one more
/// pass after the seeding.
const MISSED: u8 = 1;
/// Seeded: notifier passes evaluate it.
const SEEDED: u8 = 2;

impl HybridSearchSubscription {
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        subscription_id: String,
        connection_id: ConnectionId,
        map_name: String,
        query_text: String,
        methods: Vec<SearchMethod>,
        k: usize,
        query_vector: Option<Vec<f32>>,
        predicate: Option<topgun_core::messages::base::PredicateNode>,
        include_value: bool,
        min_score: Option<f64>,
    ) -> Self {
        Self {
            subscription_id,
            connection_id,
            map_name,
            query_text,
            methods,
            k,
            query_vector,
            predicate,
            include_value,
            min_score,
            current_results: DashMap::new(),
            seed: AtomicU8::new(SEEDED),
            failing: AtomicBool::new(false),
        }
    }
}

impl RegistryEntry for HybridSearchSubscription {
    fn subscription_id(&self) -> &str {
        &self.subscription_id
    }

    fn connection_id(&self) -> ConnectionId {
        self.connection_id
    }

    fn map_name(&self) -> &str {
        &self.map_name
    }
}

// ---------------------------------------------------------------------------
// HybridSearchRegistry type alias
// ---------------------------------------------------------------------------

/// Concurrent registry of standing hybrid search subscriptions.
///
/// Type alias for `SubscriptionRegistry<HybridSearchSubscription>` providing
/// the full API surface (`register`, `unregister`, `unregister_by_connection`,
/// `get_subscriptions_for_map`, `has_subscriptions_for_map`, `has_any_subscriptions`).
pub type HybridSearchRegistry = SubscriptionRegistry<HybridSearchSubscription>;

// ---------------------------------------------------------------------------
// SearchConfig
// ---------------------------------------------------------------------------

/// Configuration for the search indexing batch processor.
///
/// Production defaults use a 100ms interval and 500-event threshold to reduce
/// tantivy commit frequency from ~60/sec down to ~2-10/sec under sustained load.
/// Test overrides keep 16ms/100 to preserve integration test responsiveness.
#[derive(Debug, Clone, Copy)]
pub struct SearchConfig {
    /// Milliseconds between batch flushes (default: 100).
    pub batch_interval_ms: u64,
    /// Maximum events before forced flush (default: 500).
    pub batch_flush_threshold: usize,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            batch_interval_ms: 100,
            batch_flush_threshold: 500,
        }
    }
}

// ---------------------------------------------------------------------------
// Internal scored-document result
// ---------------------------------------------------------------------------

/// A single document scored by tantivy, returned internally by `TantivyMapIndex`.
#[derive(Debug, Clone)]
pub struct ScoredDoc {
    /// The record key (from the `_key` field in the tantivy index).
    pub key: String,
    /// Relevance score from tantivy.
    pub score: f64,
    /// Query terms that matched this document.
    pub matched_terms: Vec<String>,
}

// ---------------------------------------------------------------------------
// Cached search result (per subscription per key)
// ---------------------------------------------------------------------------

/// Last-known score/terms for a key within a standing subscription.
/// Used to compute ENTER/UPDATE/LEAVE deltas on mutation.
#[derive(Debug, Clone)]
pub struct CachedSearchResult {
    pub score: f64,
    pub matched_terms: Vec<String>,
}

// ---------------------------------------------------------------------------
// SearchSubscription
// ---------------------------------------------------------------------------

/// A standing search subscription registered by a client.
pub struct SearchSubscription {
    /// Unique subscription identifier.
    pub subscription_id: String,
    /// Connection that owns this subscription.
    pub connection_id: ConnectionId,
    /// Map being searched.
    pub map_name: String,
    /// Original query string.
    pub query: String,
    /// Search options (limit, `min_score`, …).
    pub options: SearchOptions,
    /// Current result cache: key -> `CachedSearchResult`.
    ///
    /// Used to compute ENTER/UPDATE/LEAVE deltas when data changes.
    pub current_results: DashMap<String, CachedSearchResult>,
    /// `Some` from the subscription's registration by its subscribe handler
    /// until the handler's close: phase 3 then records the writes it would
    /// have re-scored instead of sending, and the close re-scores them against
    /// the seeded cache (`TG-LIVE-002`).
    ///
    /// Lock order: a path that holds the `indexes` read guard may then lock
    /// `capture`; no path takes `indexes` (read or write) while it holds
    /// `capture`.
    capture: Mutex<Option<Capture>>,
    /// The write generation the snapshot covers, set at the close: the snapshot
    /// holds every write up to it, so an event at or below it is left out, at
    /// the close and live. It can be an older write of a key whose last write
    /// was skipped, which no later event would correct (`TG-LIVE-002`). No
    /// write above it was skipped: the subscription was registered.
    covered_since: AtomicU64,
}

/// What phase 3 recorded for a subscription while its subscribe ran.
#[derive(Default)]
struct Capture {
    /// The last write of each key whose event phase 3 processed, `None` for a
    /// remove; the close notifies each. The values are shared with the event
    /// and every other capture, so one more subscriber adds only its keys. Each
    /// with the generation of its event.
    writes: HashMap<String, (u64, Option<Arc<WrittenValue>>)>,
    /// The highest generation of a processed `Clear`, 0 for none; the close
    /// clears the seeded cache.
    cleared: u64,
}

/// The value a write stored, converted once and shared by its event, the
/// replay log of a running population and every capture that holds it.
#[derive(Debug)]
struct WrittenValue {
    /// What a query returns for the record; for an OR-Map key the array of
    /// its values, which only the index reads.
    value: rmpv::Value,
    kind: WrittenKind,
    /// The msgpack bytes of the `value` an update sends, made for the first
    /// subscription that matches.
    encoded: OnceLock<Result<Vec<u8>, rmp_serde::encode::Error>>,
}

/// The kind of map a value was written to. It cannot be read off the value:
/// an OR-Map key's array looks like an LWW record that is an array.
#[derive(Debug, Clone, Copy)]
enum WrittenKind {
    /// `expires_at`: the last millisecond a reader may see the record at.
    Lww {
        expires_at: Option<u64>,
    },
    Or,
}

impl WrittenValue {
    fn of(record: &RecordValue) -> Self {
        Self {
            value: record_to_rmpv(record),
            kind: match record {
                RecordValue::Lww {
                    timestamp, ttl_ms, ..
                } => WrittenKind::Lww {
                    expires_at: expires_at(timestamp.millis, *ttl_ms),
                },
                RecordValue::OrMap { .. } | RecordValue::OrTombstones { .. } => WrittenKind::Or,
            },
            encoded: OnceLock::new(),
        }
    }

    /// Whether the record may still be sent at `now` (`TG-TTL-001`), by the
    /// rule of `lww_is_live`. An OR-Map key is not judged: no value of it is
    /// sent.
    fn is_live(&self, now: u64) -> bool {
        match self.kind {
            WrittenKind::Lww { expires_at } => expires_at.is_none_or(|at| now <= at),
            WrittenKind::Or => true,
        }
    }

    /// The `value` of an update of this write (`TG-SRCH-001`), encoded once
    /// for all the subscriptions it is sent to: they are served under the
    /// `indexes` read guard, and a copy and an encoding of a large record for
    /// each of them would hold up every search of the node.
    fn encoded(&self) -> Result<&[u8], &rmp_serde::encode::Error> {
        self.encoded
            .get_or_init(|| {
                #[cfg(test)]
                VALUE_ENCODES.set(VALUE_ENCODES.get() + 1);
                rmp_serde::to_vec_named(match self.kind {
                    WrittenKind::Lww { .. } => &self.value,
                    WrittenKind::Or => &rmpv::Value::Nil,
                })
            })
            .as_ref()
            .map(Vec::as_slice)
    }
}

impl RegistryEntry for SearchSubscription {
    fn subscription_id(&self) -> &str {
        &self.subscription_id
    }

    fn connection_id(&self) -> ConnectionId {
        self.connection_id
    }

    fn map_name(&self) -> &str {
        &self.map_name
    }
}

impl SearchSubscription {
    /// Creates a new subscription with an empty result cache.
    #[must_use]
    pub fn new(
        subscription_id: String,
        connection_id: ConnectionId,
        map_name: String,
        query: String,
        options: SearchOptions,
    ) -> Self {
        Self {
            subscription_id,
            connection_id,
            map_name,
            query,
            options,
            current_results: DashMap::new(),
            capture: Mutex::new(None),
            covered_since: AtomicU64::new(0),
        }
    }
}

// ---------------------------------------------------------------------------
// SearchRegistry type alias
// ---------------------------------------------------------------------------

/// Concurrent registry of standing text-search subscriptions.
///
/// Type alias for `SubscriptionRegistry<SearchSubscription>` providing
/// the full API surface (`register`, `unregister`, `unregister_by_connection`,
/// `get_subscriptions_for_map`, `has_subscriptions_for_map`, `has_any_subscriptions`).
pub type SearchRegistry = SubscriptionRegistry<SearchSubscription>;

// ---------------------------------------------------------------------------
// TantivyMapIndex
// ---------------------------------------------------------------------------

/// The most results one search returns, whatever its `limit`: the number a
/// query stops at (`ServerConfig::max_query_records`).
const MAX_SEARCH_RESULTS: u32 = 10_000;

/// The longest text of a full-text search, in bytes.
const MAX_SEARCH_TEXT_BYTES: usize = 4_096;

/// The answer to a longer one.
const SEARCH_TEXT_TOO_LONG: &str = "the search text is too long";

/// The most words, as the index counts them, of a text that goes to the query
/// parser. A search costs its words times the records, and a phrase its words
/// times the length of a record, and neither gives way.
const MAX_PARSED_WORDS: usize = 16;

/// The most different words of any other text that are searched.
const MAX_SEARCHED_WORDS: usize = 64;

/// What a writer buffers before it starts another segment, in bytes.
const WRITER_BUFFER_BYTES: usize = 50_000_000;

/// A write that holds the `indexes` lock merges only segments of at most this
/// many records, and a population's swap adds about this many at most, because
/// every search of the node waits for it. With records of 1 KB, batches of up to
/// 100 took at most 0.14 s on a Mac, new and rewritten records alike.
const MAX_MERGED_UNDER_LOCK: usize = 600;

/// Segments of up to this many records are merged as if they were of one size.
/// Larger ones are merged with those of their own size only, so a segment that has
/// grown is not written again with every few small ones.
const SMALL_SEGMENT: u32 = 50;

/// How many segments of one size such a write merges into one, at the least.
const MERGED_TOGETHER: usize = 4;

/// The segments that batches may add to an index before it is filled again.
/// Each batch opens every segment under the `indexes` lock.
const MAX_ADDED_SEGMENTS: usize = 100;

/// The most populations that run at a time; each holds a writer's threads.
const MAX_POPULATIONS: usize = 4;

/// The most events a batch holds, those of a failed one included.
const MAX_BATCH_EVENTS: usize = 10_000;

/// How long after a failed batch its events are tried again.
const BATCH_RETRY: Duration = Duration::from_secs(1);

/// Per-map tantivy index backed by a RAM directory.
///
/// Fixed schema: `_key` (STRING | STORED, indexed but not tokenized) and
/// `_all_text` (TEXT, indexed with tokenization). All string values from a
/// record's `MsgPack` map are concatenated into `_all_text`. Per-field indexing
/// is deferred to a future spec.
///
/// It holds no thread: a writer, which has three, lives for one [`write`]
/// (`TG-SRCH-003`).
///
/// [`write`]: TantivyMapIndex::write
pub struct TantivyMapIndex {
    index: tantivy::Index,
    reader: tantivy::IndexReader,
    /// Cached schema fields to avoid repeated schema lookups.
    key_field: tantivy::schema::Field,
    all_text_field: tantivy::schema::Field,
    /// The write generation its population started at, 0 without one. Its scan
    /// began later and holds every write up to it, so phase 2 leaves out an
    /// event at or below it (`TG-LIVE-002`).
    covers: u64,
    /// With more segments than this it is filled again (`Populations::refill`).
    refill_above: AtomicUsize,
}

impl TantivyMapIndex {
    /// Creates a new RAM-backed tantivy index with the fixed schema.
    ///
    /// # Errors
    ///
    /// Tantivy could not create the reader.
    pub fn new() -> tantivy::Result<Self> {
        use tantivy::schema::{SchemaBuilder, STORED, STRING, TEXT};

        let mut schema_builder = SchemaBuilder::new();
        // _key: STRING | STORED — indexed as a single token, stored for retrieval.
        let key_field = schema_builder.add_text_field("_key", STRING | STORED);
        // _all_text: TEXT — tokenized full-text field, not stored (content is in RecordStore).
        let all_text_field = schema_builder.add_text_field("_all_text", TEXT);
        let schema = schema_builder.build();

        let index = tantivy::Index::create_in_ram(schema);
        let reader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()?;

        Ok(Self {
            index,
            reader,
            key_field,
            all_text_field,
            covers: 0,
            refill_above: AtomicUsize::new(MAX_ADDED_SEGMENTS),
        })
    }

    /// Writes `docs` in one commit, visible to every later search: the text of
    /// each key in place of the one it had, `None` removes the key. With
    /// `under_lock` the caller holds the `indexes` lock and large segments are
    /// left unmerged.
    ///
    /// # Errors
    ///
    /// No writer could be made, or a write or the commit failed. The index is
    /// then as before, or holds all of `docs`; writing them again is right in
    /// both cases.
    pub fn write<K: AsRef<str>>(
        &self,
        under_lock: bool,
        docs: impl IntoIterator<Item = (K, Option<String>)>,
    ) -> tantivy::Result<()> {
        use tantivy::doc;
        use tantivy::indexer::{IndexWriterOptions, LogMergePolicy};
        use tantivy::schema::Term;

        #[cfg(test)]
        injected(WriteFault::Make)?;
        let mut writer: tantivy::IndexWriter = self.index.writer_with_options(
            IndexWriterOptions::builder()
                .num_worker_threads(1)
                .num_merge_threads(1)
                .memory_budget_per_thread(WRITER_BUFFER_BYTES)
                .build(),
        )?;
        if under_lock {
            let mut policy = LogMergePolicy::default();
            policy.set_max_docs_before_merge(MAX_MERGED_UNDER_LOCK);
            policy.set_min_layer_size(SMALL_SEGMENT);
            policy.set_min_num_segments(MERGED_TOGETHER);
            writer.set_merge_policy(Box::new(policy));
        }
        for (key, text) in docs {
            let key = key.as_ref();
            writer.delete_term(Term::from_field_text(self.key_field, key));
            if let Some(text) = text {
                writer.add_document(doc!(self.key_field => key, self.all_text_field => text))?;
            }
        }
        #[cfg(test)]
        injected(WriteFault::Commit)?;
        writer.commit()?;
        // Not by a drop: it would end the merge the commit has just started,
        // which nothing makes up for, and the segments would grow without end.
        let merged = writer.wait_merging_threads();
        #[cfg(test)]
        let merged = merged.and_then(|()| injected(WriteFault::Merge));
        if let Err(error) = merged {
            tracing::warn!(%error, "a full-text index was written, but its segments were not merged");
        }
        self.reader.reload()
    }

    /// Executes a search query and returns scored results.
    ///
    /// Respects `options.limit` (default 10, at most [`MAX_SEARCH_RESULTS`]) and
    /// `options.min_score` (default 0.0).
    #[must_use]
    pub fn search(&self, query_str: &str, options: &SearchOptions) -> Vec<ScoredDoc> {
        let limit = options.limit.unwrap_or(10).min(MAX_SEARCH_RESULTS) as usize;
        let min_score = options.min_score.unwrap_or(0.0);
        let Some((query, terms)) = self.text_query(query_str) else {
            return Vec::new();
        };
        self.best(query.as_ref(), limit)
            .into_iter()
            .filter(|(_, score)| *score >= min_score)
            .map(|(key, score)| {
                #[cfg(test)]
                WORD_LISTS.set(WORD_LISTS.get() + 1);
                ScoredDoc {
                    key,
                    score,
                    matched_terms: terms.clone(),
                }
            })
            .collect()
    }

    /// The keys and scores of the best `limit` hits for `text`, best first, as
    /// [`search`](Self::search) finds them, without the words of each.
    fn rank(&self, text: &str, limit: usize) -> Vec<(String, f64)> {
        self.text_query(text)
            .map_or_else(Vec::new, |(query, _)| self.best(query.as_ref(), limit))
    }

    fn best(&self, query: &dyn tantivy::query::Query, limit: usize) -> Vec<(String, f64)> {
        use tantivy::collector::TopDocs;

        if limit == 0 {
            // `TopDocs` panics on a limit of zero.
            return Vec::new();
        }
        #[cfg(test)]
        RANKINGS.set(RANKINGS.get() + 1);
        let searcher = self.reader.searcher();
        let Ok(top_docs) = searcher.search(query, &TopDocs::with_limit(limit)) else {
            return Vec::new();
        };
        top_docs
            .into_iter()
            .filter_map(|(score, doc_addr)| {
                let doc: tantivy::TantivyDocument = searcher.doc(doc_addr).ok()?;
                let key = doc.get_first(self.key_field)?.as_str()?.to_owned();
                Some((key, f64::from(score)))
            })
            .collect()
    }

    /// The query a search text stands for and its `matched_terms`; `None` when
    /// it can find nothing. Ranking and scoring one document both go through
    /// here, so a live search and its first answer read a text alike
    /// (`TG-SRCH-003`).
    ///
    /// The query parser gets a text only when that is cheap. Any other text, and
    /// one the parser cannot read, is searched as its words. Those come from the
    /// tokenizer of the index and are asked as terms, because a text built from
    /// them would be split and lowered a second time, and differently.
    fn text_query(&self, text: &str) -> Option<(Box<dyn tantivy::query::Query>, Vec<String>)> {
        use tantivy::query::{BooleanQuery, Occur, QueryParser, QueryParserError, TermQuery};
        use tantivy::schema::{IndexRecordOption, Term};
        use tantivy::tokenizer::TokenStream;

        let mut words: Vec<String> = Vec::new();
        let mut count = 0;
        let mut tokenizer = self.index.tokenizer_for_field(self.all_text_field).ok()?;
        let mut tokens = tokenizer.token_stream(text);
        while let Some(token) = tokens.next() {
            count += 1;
            if words.len() < MAX_SEARCHED_WORDS && !words.contains(&token.text) {
                words.push(token.text.clone());
            }
        }

        if count <= MAX_PARSED_WORDS && !holds_operator(text) {
            let parser = QueryParser::for_index(&self.index, vec![self.all_text_field]);
            match parser.parse_query(text) {
                Ok(query) => return Some((query, extract_query_terms(text))),
                // A text that only leaves out. Its words would find what it
                // leaves out.
                Err(QueryParserError::AllButQueryForbidden) => return None,
                Err(_) => {}
            }
        }
        if words.is_empty() {
            return None;
        }
        let any = words
            .iter()
            .map(|word| {
                let term = Term::from_field_text(self.all_text_field, word);
                let query = TermQuery::new(term, IndexRecordOption::WithFreqs);
                (
                    Occur::Should,
                    Box::new(query) as Box<dyn tantivy::query::Query>,
                )
            })
            .collect();
        Some((Box::new(BooleanQuery::new(any)), words))
    }

    /// Re-scores a single document against a query.
    ///
    /// Uses a `BooleanQuery` combining a `_key` term filter with the user query,
    /// ensuring only the specific document is matched. Returns `None` if the
    /// document does not match.
    #[must_use]
    pub fn score_single_document(&self, key: &str, query_str: &str) -> Option<ScoredDoc> {
        use tantivy::collector::TopDocs;
        use tantivy::query::{BooleanQuery, Occur, TermQuery};
        use tantivy::schema::IndexRecordOption;
        use tantivy::schema::Term;

        let searcher = self.reader.searcher();
        let (user_query, terms) = self.text_query(query_str)?;

        let key_term = Term::from_field_text(self.key_field, key);
        let key_query = Box::new(TermQuery::new(key_term, IndexRecordOption::Basic));

        let combined = BooleanQuery::new(vec![
            (Occur::Must, key_query as Box<dyn tantivy::query::Query>),
            (Occur::Must, user_query),
        ]);

        let top_docs = searcher.search(&combined, &TopDocs::with_limit(1)).ok()?;
        let (score, doc_addr) = top_docs.into_iter().next()?;
        let doc: tantivy::TantivyDocument = searcher.doc(doc_addr).ok()?;
        let found_key = doc.get_first(self.key_field)?.as_str()?.to_owned();

        Some(ScoredDoc {
            key: found_key,
            score: f64::from(score),
            matched_terms: terms,
        })
    }

    fn segments(&self) -> usize {
        self.reader.searcher().segment_readers().len()
    }

    /// Returns the number of documents in the index (after the last commit).
    #[must_use]
    pub fn doc_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }
}

/// Where a test makes `TantivyMapIndex::write` fail.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteFault {
    Make,
    Commit,
    /// After the commit: the write stands.
    Merge,
    /// As `Commit`, but a panic.
    Panic,
    /// A panic while the live searches are told of the batch.
    Notify,
}

#[cfg(test)]
thread_local! {
    /// The fault of every write on this thread, and the writes it has hit.
    static WRITE_FAULT: std::cell::Cell<(Option<WriteFault>, u64)> =
        const { std::cell::Cell::new((None, 0)) };
}

#[cfg(test)]
fn injected(at: WriteFault) -> tantivy::Result<()> {
    let (fault, hits) = WRITE_FAULT.get();
    let panics = fault == Some(WriteFault::Panic) && at == WriteFault::Commit;
    if fault != Some(at) && !panics {
        return Ok(());
    }
    WRITE_FAULT.set((fault, hits + 1));
    assert!(!panics, "injected");
    Err(tantivy::TantivyError::InternalError("injected".to_string()))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Extracts all string values from an `rmpv::Value::Map`, concatenated with spaces.
///
/// Non-map values yield an empty string. Non-string leaf values are skipped.
fn extract_all_text(value: &rmpv::Value) -> String {
    let mut parts = Vec::new();
    collect_strings(value, &mut parts);
    parts.join(" ")
}

fn collect_strings(value: &rmpv::Value, out: &mut Vec<String>) {
    match value {
        rmpv::Value::String(s) => {
            if let Some(text) = s.as_str() {
                if !text.is_empty() {
                    out.push(text.to_owned());
                }
            }
        }
        rmpv::Value::Map(entries) => {
            for (_, v) in entries {
                collect_strings(v, out);
            }
        }
        rmpv::Value::Array(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        _ => {} // skip numeric, bool, nil, binary
    }
}

/// Whether `text` holds a sign or a word that the query parser takes for an
/// operator, other than the documented `"`, `-`, `AND` and `OR`
/// (`TG-SRCH-003`). What the others cost does not follow from the words of the
/// text: the parser calls itself for a bracket and a `NOT`, and a distance after
/// a phrase multiplies the work on each record.
///
/// `IN` is an operator too, but only before a `[`; without one the parser cannot
/// read the text.
///
/// The list is that of `tantivy-query-grammar` 0.25: a new version of `tantivy`
/// can add an operator, so it needs a look at the grammar.
fn holds_operator(text: &str) -> bool {
    const SIGNS: &str = "()[]{}<>:^~*+\\'’`";
    text.contains(|c| SIGNS.contains(c))
        || text
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word == "NOT")
}

/// Extracts individual tokens from the query string for `matched_terms`.
///
/// Simple whitespace split; tantivy's tokenizer applies more thorough analysis
/// during indexing/search, but extracting exact post-analysis terms from the
/// query AST is not needed at this level.
fn extract_query_terms(query_str: &str) -> Vec<String> {
    query_str
        .split_whitespace()
        .map(|t| {
            t.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// Encodes a `SEARCH_UPDATE` frame from its fields and its value's msgpack
/// bytes, byte for byte as `rmp_serde::to_vec_named(&Message::SearchUpdate { .. })`
/// encodes it, as [`encode_query_update`](crate::network::connection::encode_query_update)
/// does for a live query. `value` must be `rmp_serde::to_vec_named` of the
/// value.
fn encode_search_update(
    subscription_id: &str,
    key: &str,
    value: &[u8],
    score: f64,
    matched_terms: &[String],
    change_type: &ChangeEventType,
) -> Vec<u8> {
    // The message is an internally tagged enum: `type` first, then the
    // payload's six fields in declaration order.
    const HEAD: &[u8] = b"\x82\xa4type\xadSEARCH_UPDATE\xa7payload\x86";
    fn push(frame: &mut Vec<u8>, name: &str, field: &(impl serde::Serialize + ?Sized)) {
        // The serializer the whole message would use, writing into a `Vec`,
        // which never refuses a write. A frame with a field missing would be
        // malformed, so a failure is loud.
        rmp_serde::encode::write_named(frame, name)
            .and_then(|()| rmp_serde::encode::write_named(frame, field))
            .expect("a string, a number and a list of strings encode into a Vec without error");
    }
    // 128: the head, the field names, the score, the change type and the
    // headers. A frame with many matched terms grows once.
    let mut frame = Vec::with_capacity(128 + subscription_id.len() + key.len() + value.len());
    frame.extend_from_slice(HEAD);
    push(&mut frame, "subscriptionId", subscription_id);
    push(&mut frame, "key", key);
    frame.extend_from_slice(b"\xa5value");
    frame.extend_from_slice(value);
    push(&mut frame, "score", &score);
    push(&mut frame, "matchedTerms", matched_terms);
    push(&mut frame, "changeType", change_type);
    frame
}

/// Sends a live search update of `map` the connection is owed
/// (`TG-LIVE-003`), the frame `encode` makes. A connection that is gone or
/// already lost an owed event is skipped before encoding; a full queue or an
/// encoding error disconnects it, so it reconnects and resubscribes instead of
/// holding a stale view. `kind` and `key` name the update in the log.
fn send_to_connection<E: std::fmt::Display>(
    conn_reg: &ConnectionRegistry,
    conn_id: ConnectionId,
    map: &str,
    kind: &'static str,
    key: &str,
    encode: impl FnOnce() -> Result<Vec<u8>, E>,
) {
    let Some(handle) = conn_reg.get(conn_id) else {
        return;
    };
    if handle.owed_closed() {
        return;
    }
    match encode() {
        Ok(bytes) => {
            handle.try_send_owed(OutboundMessage::Binary(bytes));
        }
        Err(error) => {
            tracing::error!(
                map,
                key,
                kind,
                %error,
                "a live event owed to subscribers could not be encoded; disconnecting them"
            );
            handle.owed_event_lost(OwedLoss::EncodeFailed);
        }
    }
}

/// Generic unsubscribe handler used by both text-search and hybrid-search unsubscribe arms.
///
/// Removes the subscription from the registry and answers with no frame: an
/// unsubscribe is fire-and-forget on the client, and an operation acknowledgement
/// here would be read as confirming writes it never carried (TG-SYNC-004).
/// This is a free function (not a method on `SearchService`) to avoid borrow complications
/// when both `self.registry` and `self.hybrid_registry` need to be called from within
/// the same match arm.
///
/// Only the calling connection's subscription of that id is removed; an id it
/// does not hold — another connection's, or none at all — is a no-op.
fn handle_unsubscribe<S: RegistryEntry>(
    registry: &SubscriptionRegistry<S>,
    connection_id: Option<ConnectionId>,
    subscription_id: &str,
) -> OperationResponse {
    if let Some(connection_id) = connection_id {
        let _ = registry.unregister(connection_id, subscription_id);
    }
    OperationResponse::Empty
}

// ---------------------------------------------------------------------------
// Batched mutation event
// ---------------------------------------------------------------------------

/// Describes the index operation to apply in the batch processor.
#[derive(Debug)]
enum IndexOp {
    /// Index (insert or update) a document with the given key/value.
    Index {
        key: String,
        written: Arc<WrittenValue>,
    },
    /// Remove a document by key.
    Remove { key: String },
    /// Clear all documents for the map.
    Clear,
}

/// A single batched mutation event sent to the background processor.
#[derive(Debug)]
struct MutationEvent {
    map_name: String,
    /// The map's write generation this event raised. Who holds that generation
    /// already leaves the event out: `TantivyMapIndex::covers`,
    /// `ReplayLog::start_generation`, `SearchSubscription::covered_since`.
    generation: u64,
    op: IndexOp,
}

// ---------------------------------------------------------------------------
// Population state, write generations and the hybrid dirty set
// ---------------------------------------------------------------------------

/// State shared by the `SearchService` and every `SearchMutationObserver`
/// attached to it.
///
/// - `generations`: one write generation per map. An attached observer bumps it
///   at callback time for every non-backup event, whether the event is then
///   enqueued or skipped, never in the batch processor. A population reads it
///   before its resident snapshot and records the map as populated only when it
///   is unchanged after the swap (`TG-READ-001`).
/// - `dirty`: the map names whose hybrid subscriptions need a re-evaluation.
///   The batch processor inserts a name instead of sending it on a channel; an
///   insert is idempotent, never blocks and wakes the one notifier task, which
///   takes the whole set at the start of a pass. The set holds at most one entry
///   per map, whatever the write rate.
/// - `factory`: the stores the service reads. Its clock decides whether the
///   record of a live update has expired (`TG-TTL-001`).
struct SearchShared {
    factory: Arc<RecordStoreFactory>,
    generations: DashMap<String, Arc<AtomicU64>>,
    dirty: Mutex<HashSet<String>>,
    dirty_wake: tokio::sync::Notify,
    replay: Mutex<HashMap<String, ReplayLog>>,
    /// Batches processed so far by attached batch processors, counted at the
    /// end of the batch (phase 3 and 4 included).
    #[cfg(test)]
    batches: AtomicU64,
}

/// The index operations phase 2 applied to one map while a population of it
/// runs, replayed onto the population's index at its swap.
struct ReplayLog {
    population_id: u64,
    /// The write generation the population started at: its scan holds every
    /// write up to it, so an event at or below it is not logged.
    start_generation: u64,
    cleared: bool,
    /// Last operation per key: `Some(value)` indexes, `None` removes.
    ops: HashMap<String, Option<Arc<WrittenValue>>>,
}

impl ReplayLog {
    /// What was logged so far; the log goes on empty.
    fn take(&mut self) -> Self {
        Self {
            cleared: std::mem::take(&mut self.cleared),
            ops: std::mem::take(&mut self.ops),
            ..*self
        }
    }

    /// Logs one batch of the map: its clear, by generation, then its operations.
    fn record(&mut self, clear: Option<u64>, ops: &[(u64, IndexOp)]) {
        if clear.is_some_and(|generation| generation > self.start_generation) {
            self.ops.clear();
            self.cleared = true;
        }
        for (generation, op) in ops {
            if *generation <= self.start_generation {
                continue;
            }
            match op {
                IndexOp::Index { key, written } => {
                    self.ops.insert(key.clone(), Some(Arc::clone(written)));
                }
                IndexOp::Remove { key } => {
                    self.ops.insert(key.clone(), None);
                }
                IndexOp::Clear => {}
            }
        }
    }
}

/// The log of population `id`; `None` once a later population of the map, or a
/// reset, has taken its place.
fn own_log<'a>(
    logs: &'a mut HashMap<String, ReplayLog>,
    map_name: &str,
    id: u64,
) -> Option<&'a mut ReplayLog> {
    logs.get_mut(map_name).filter(|log| log.population_id == id)
}

impl SearchShared {
    fn new(factory: Arc<RecordStoreFactory>) -> Self {
        Self {
            factory,
            generations: DashMap::new(),
            dirty: Mutex::default(),
            dirty_wake: tokio::sync::Notify::new(),
            replay: Mutex::default(),
            #[cfg(test)]
            batches: AtomicU64::new(0),
        }
    }

    /// The write generation of `map_name`, created at 0 on first use.
    fn generation(&self, map_name: &str) -> Arc<AtomicU64> {
        if let Some(cell) = self.generations.get(map_name) {
            return Arc::clone(cell.value());
        }
        Arc::clone(
            self.generations
                .entry(map_name.to_owned())
                .or_default()
                .value(),
        )
    }

    /// Marks `map_name` for a hybrid re-evaluation and wakes the notifier. A
    /// name already in the set is not added twice; a wake while a pass runs is
    /// kept as one permit, so the next pass serves it.
    fn mark_dirty(&self, map_name: &str) {
        {
            let mut dirty = self.dirty.lock();
            if !dirty.contains(map_name) {
                dirty.insert(map_name.to_owned());
            }
        }
        self.dirty_wake.notify_one();
    }

    fn take_dirty(&self) -> HashSet<String> {
        std::mem::take(&mut *self.dirty.lock())
    }
}

/// The link from one `SearchMutationObserver` (and its batch processor) to the
/// service it is attached to, returned by `SearchMutationObserver::new` and
/// consumed by `SearchService::spawn_hybrid_notifier`.
///
/// Until it is attached, the observer sets the map's `needs_population` flag on
/// every non-backup event instead of bumping a generation (searches stay
/// correct at the cost of a population per search) and its batch processor
/// marks nothing dirty (no hybrid deltas).
pub struct HybridLink {
    cell: Arc<OnceLock<Arc<SearchShared>>>,
}

/// The population state of one map's full-text index. An absent entry means
/// "needs population"; so does a set `needs_population` flag over `Populated`.
enum PopState {
    /// The last population's scan was overlapped by no write. `generation`:
    /// the map's write generation the population read before its scan; every
    /// write bumped at or before it is in the index.
    Populated { generation: u64 },
    /// A population task runs; a search that needs population joins it.
    InFlight {
        id: u64,
        start_generation: u64,
        outcome: tokio::sync::watch::Receiver<Option<bool>>,
    },
}

// ---------------------------------------------------------------------------
// SearchMutationObserver
// ---------------------------------------------------------------------------

/// Implements `MutationObserver` for the search domain.
///
/// On data mutations:
///   1. Enqueues an `IndexOp` event to the background batch processor (non-blocking).
///   2. The background task indexes documents in batch (WRITE lock + commit once per map).
///   3. After commit, re-scores changed keys against standing subscriptions
///      and sends `SearchUpdate` messages (ENTER/UPDATE/LEAVE) via `ConnectionRegistry`.
pub struct SearchMutationObserver {
    map_name: String,
    /// Sender for the background batch processor.
    /// `UnboundedSender::send()` is synchronous, safe to call from sync trait methods.
    event_tx: mpsc::Sender<MutationEvent>,
    /// Shutdown signal for the background task.
    shutdown_tx: Arc<tokio::sync::watch::Sender<bool>>,
    /// Retained for per-enqueue subscription check — avoids indexing cost when
    /// no text-search subscriptions are active for this map.
    registry: Arc<SearchRegistry>,
    /// Retained for per-enqueue hybrid subscription check — ensures the tantivy
    /// index is kept current even when only hybrid subscriptions are active.
    hybrid_registry: Arc<HybridSearchRegistry>,
    /// Shared flag map: set to true when a write is skipped due to no active
    /// subscriptions, so `SearchService` knows to populate the index on first query.
    needs_population: Arc<DashMap<String, AtomicBool>>,
    /// Set once the link returned by `new` is attached to a service.
    link: Arc<OnceLock<Arc<SearchShared>>>,
    /// This map's write generation, looked up once after the link is attached.
    generation: OnceLock<Arc<AtomicU64>>,
}

impl SearchMutationObserver {
    /// Creates a new observer and spawns the background batch processor task.
    ///
    /// Returns `(Self, HybridLink)`. The caller hands the link to
    /// `SearchService::spawn_hybrid_notifier`, which attaches this observer and
    /// its batch processor to the service's write generations and hybrid dirty
    /// set, before the store serves a write. The link avoids giving the
    /// observer a reference to `SearchService`, which would create a circular
    /// `Arc` dependency.
    pub fn new(
        map_name: String,
        registry: Arc<SearchRegistry>,
        hybrid_registry: Arc<HybridSearchRegistry>,
        indexes: Arc<RwLock<HashMap<String, TantivyMapIndex>>>,
        connection_registry: Arc<ConnectionRegistry>,
        config: SearchConfig,
        needs_population: Arc<DashMap<String, AtomicBool>>,
    ) -> (Self, HybridLink) {
        // Bounded so a stalled batch processor applies backpressure instead of
        // growing memory without limit. Capacity 10_000 is large enough that
        // healthy sustained write throughput never reaches it; if it does,
        // try_send returns Err(Full) and the call site logs a warn so the
        // condition becomes observable rather than a silent OOM.
        let (event_tx, event_rx) = mpsc::channel::<MutationEvent>(10_000);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);

        let link: Arc<OnceLock<Arc<SearchShared>>> = Arc::new(OnceLock::new());

        // Clone the registry Arc so the struct retains a reference for the
        // subscription check in enqueue_index/enqueue_remove, while the batch
        // processor task receives its own clone for subscription notification.
        let registry_for_task = Arc::clone(&registry);

        // Spawn background batch processor — registry_for_task is moved into
        // the batch task; the struct holds the original registry for checks.
        tokio::spawn(run_batch_processor(
            event_rx,
            shutdown_rx,
            registry_for_task,
            indexes,
            connection_registry,
            Duration::from_millis(config.batch_interval_ms),
            config.batch_flush_threshold,
            Arc::clone(&link),
        ));

        let observer = Self {
            map_name,
            event_tx,
            shutdown_tx,
            registry,
            hybrid_registry,
            needs_population,
            link: Arc::clone(&link),
            generation: OnceLock::new(),
        };
        (observer, HybridLink { cell: link })
    }

    /// Returns a clone of the shutdown signal sender, so that `SearchService`
    /// can register it and flush all observer background tasks on shutdown.
    #[must_use]
    pub fn shutdown_signal(&self) -> Arc<tokio::sync::watch::Sender<bool>> {
        Arc::clone(&self.shutdown_tx)
    }

    /// Sends a shutdown signal to allow the background task to drain pending events.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        // Brief yield to allow background task to drain pending events.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// Records a non-backup event at callback time, before it is enqueued or
    /// skipped (`TG-READ-001`): a population that this write overlapped must
    /// not record the map as populated, also when the write is skipped and
    /// never reaches the batch processor. Unattached, the observer marks the
    /// map as needing population instead.
    ///
    /// Returns the generation of this event. Unattached, no index and no
    /// subscription can know that it holds the write: `u64::MAX`, which none
    /// leaves out.
    fn note_write(&self) -> u64 {
        if let Some(shared) = self.link.get() {
            // SeqCst: the writer's half of the Dekker pair with a subscribe's
            // coverage count increment and `covered_since` read
            // (`TG-LIVE-002`); the subscription check loads the count after
            // this bump. Downgrading it reopens the skipped-write race.
            self.generation
                .get_or_init(|| shared.generation(&self.map_name))
                .fetch_add(1, Ordering::SeqCst)
                + 1
        } else {
            self.mark_needs_population();
            u64::MAX
        }
    }

    /// Makes the next search read the map from the store: the index misses a
    /// write that no batch will bring, because it was skipped or found the queue
    /// full.
    fn mark_needs_population(&self) {
        self.needs_population
            .entry(self.map_name.clone())
            .or_insert_with(|| AtomicBool::new(false))
            .store(true, Ordering::Release);
    }

    /// Whether the write just noted needs no event because nobody searches the
    /// map live. The map is then marked as needing population, so that the next
    /// search rebuilds the index from the store.
    fn skip_write(&self) -> bool {
        let watched = self.registry.has_subscriptions_for_map(&self.map_name)
            || self
                .hybrid_registry
                .has_subscriptions_for_map(&self.map_name);
        if !watched {
            self.mark_needs_population();
        }
        !watched
    }

    /// Enqueues an index operation for the batch processor (no synchronous indexing).
    ///
    /// Skips enqueue when no text-search *or* hybrid subscriptions are active for
    /// this map, avoiding tantivy indexing cost for pure write workloads. Sets the
    /// `needs_population` flag so the index is rebuilt lazily on first search query.
    /// Hybrid subscriptions also require the tantivy index to be current so they
    /// are included in the "should we index?" check. The value is converted
    /// only after that check, so a write to a map nobody searches pays nothing
    /// for it.
    fn enqueue_index(&self, key: &str, value: &RecordValue) {
        let generation = self.note_write();
        if self.skip_write() {
            return;
        }
        if let Err(err) = self.event_tx.try_send(MutationEvent {
            map_name: self.map_name.clone(),
            generation,
            op: IndexOp::Index {
                key: key.to_owned(),
                written: Arc::new(WrittenValue::of(value)),
            },
        }) {
            self.mark_needs_population();
            tracing::warn!(
                map = %self.map_name,
                key,
                "search index queue saturated (10k capacity); event dropped — investigate stalled batch processor: {err}"
            );
        }
    }

    /// Enqueues a remove operation for the batch processor (no synchronous indexing).
    ///
    /// Skips enqueue when no text-search or hybrid subscriptions are active for
    /// this map. Sets the `needs_population` flag so the index is rebuilt lazily
    /// on first search query (ensuring removals are reflected when indexing resumes).
    fn enqueue_remove(&self, key: &str) {
        let generation = self.note_write();
        if self.skip_write() {
            return;
        }
        if let Err(err) = self.event_tx.try_send(MutationEvent {
            map_name: self.map_name.clone(),
            generation,
            op: IndexOp::Remove {
                key: key.to_owned(),
            },
        }) {
            self.mark_needs_population();
            tracing::warn!(
                map = %self.map_name,
                key,
                "search index queue saturated (10k capacity); remove dropped — investigate stalled batch processor: {err}"
            );
        }
    }
}

impl MutationObserver for SearchMutationObserver {
    fn on_put(
        &self,
        key: &str,
        record: &Record,
        _old_value: Option<&RecordValue>,
        is_backup: bool,
    ) {
        if is_backup {
            return;
        }
        self.enqueue_index(key, &record.value);
    }

    fn on_update(
        &self,
        key: &str,
        record: &Record,
        _old_value: &RecordValue,
        _new_value: &RecordValue,
        is_backup: bool,
    ) {
        if is_backup {
            return;
        }
        self.enqueue_index(key, &record.value);
    }

    fn on_remove(&self, key: &str, _record: &Record, is_backup: bool) {
        if is_backup {
            return;
        }
        self.enqueue_remove(key);
    }

    /// A delete of a key that was not resident. The index holds stored keys
    /// whatever their residency, so without this the deleted key would stay in
    /// it and search would return it.
    fn on_remove_key(&self, key: &str, is_backup: bool) {
        if is_backup {
            return;
        }
        self.enqueue_remove(key);
    }

    fn on_clear(&self) {
        let generation = self.note_write();
        if let Err(err) = self.event_tx.try_send(MutationEvent {
            map_name: self.map_name.clone(),
            generation,
            op: IndexOp::Clear,
        }) {
            self.mark_needs_population();
            tracing::warn!(
                map = %self.map_name,
                "search index queue saturated (10k capacity); clear dropped — investigate stalled batch processor: {err}"
            );
        }
    }

    fn on_reset(&self) {
        self.on_clear();
    }

    fn on_evict(&self, _key: &str, _record: &Record, _is_backup: bool) {}
    fn on_load(&self, _key: &str, _record: &Record, _is_backup: bool) {}
    fn on_replication_put(&self, _key: &str, _record: &Record, _populate_index: bool) {}
    fn on_destroy(&self, _is_shutdown: bool) {}
}

#[cfg(test)]
thread_local! {
    /// Conversions by `record_to_rmpv` on this thread.
    static CONVERSIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Encodings of a written value on this thread.
    static VALUE_ENCODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The keys `read_visible` has read on this thread.
    static READS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Rankings of a full-text index on this thread.
    static RANKINGS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Lists of matched words made for the hits of a ranking on this thread.
    static WORD_LISTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The most record bodies one hybrid search has held on this thread.
    static BODIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The most bytes one pass has shared on this thread.
    static SHARED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Converts a `RecordValue` to `rmpv::Value` for tantivy indexing.
fn record_to_rmpv(record_value: &RecordValue) -> rmpv::Value {
    #[cfg(test)]
    CONVERSIONS.set(CONVERSIONS.get() + 1);
    match record_value {
        RecordValue::Lww { value, .. } => value_to_rmpv(value),
        RecordValue::OrMap { records, .. } => {
            // OR-Map entries carry individual Values indexed by tag.
            // Wrap as an array of values for text extraction.
            let items: Vec<rmpv::Value> = records.iter().map(|e| value_to_rmpv(&e.value)).collect();
            rmpv::Value::Array(items)
        }
        RecordValue::OrTombstones { .. } => rmpv::Value::Nil,
    }
}

// ---------------------------------------------------------------------------
// Background batch processor
// ---------------------------------------------------------------------------

/// Runs as a tokio task, collecting mutation events and processing them in batches.
///
/// Flushes when either `batch_interval` elapses or `batch_flush_threshold` events
/// have been accumulated, whichever comes first. On shutdown signal, drains
/// remaining events before exiting.
///
/// The events of a batch that failed stay at the front of the next one, which
/// runs [`BATCH_RETRY`] later, so a live search gets them late and loses none
/// (`TG-LIVE-002`). With [`MAX_BATCH_EVENTS`] held the task takes no more from
/// the queue, whose bound is then the one that counts.
#[allow(clippy::too_many_arguments)]
async fn run_batch_processor(
    mut event_rx: mpsc::Receiver<MutationEvent>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    registry: Arc<SearchRegistry>,
    indexes: Arc<RwLock<HashMap<String, TantivyMapIndex>>>,
    connection_registry: Arc<ConnectionRegistry>,
    batch_interval: Duration,
    batch_flush_threshold: usize,
    link: Arc<OnceLock<Arc<SearchShared>>>,
) {
    let mut batch: Vec<MutationEvent> = Vec::new();
    // The last batch failed: `batch` starts with its events.
    let mut failing = false;
    let mut stopping = false;

    while !stopping {
        // Phase 1: Accumulate events (up to batch_interval or BATCH_FLUSH_THRESHOLD)
        if batch.is_empty() {
            // Nothing pending — wait for first event or shutdown.
            tokio::select! {
                Some(evt) = event_rx.recv() => batch.push(evt),
                // An error: the observer is gone and sends nothing more.
                _ = shutdown_rx.wait_for(|stop| *stop) => stopping = true,
            }
        }

        // Accumulate more events until timer or threshold.
        let (pause, enough) = if failing {
            (BATCH_RETRY, usize::MAX)
        } else {
            (batch_interval, batch_flush_threshold)
        };
        let sleep = tokio::time::sleep(pause);
        tokio::pin!(sleep);
        while !stopping && batch.len() < enough {
            tokio::select! {
                biased;

                Some(evt) = event_rx.recv(), if batch.len() < MAX_BATCH_EVENTS => batch.push(evt),
                () = &mut sleep => break,
                _ = shutdown_rx.wait_for(|stop| *stop) => stopping = true,
            }
        }

        // Drain any remaining buffered events without blocking.
        while stopping || batch.len() < MAX_BATCH_EVENTS {
            let Ok(evt) = event_rx.try_recv() else { break };
            batch.push(evt);
        }

        if batch.is_empty() {
            continue;
        }
        let map_name = batch[0].map_name.clone();
        match process_batch(
            std::mem::take(&mut batch),
            &registry,
            &indexes,
            &connection_registry,
            &link,
        ) {
            Ok(()) => failing = false,
            Err(FailedBatch { events, error }) => {
                if !failing {
                    tracing::error!(
                        map = ?map_name,
                        error,
                        "the full-text index could not be written; its live searches get these \
                         writes later, and this is not logged again until it can"
                    );
                }
                failing = true;
                batch = events;
            }
        }
    }
}

/// Sends a LEAVE `SearchUpdate` for the given subscription and key.
fn send_leave(conn_reg: &ConnectionRegistry, sub: &SearchSubscription, key: &str) {
    const NIL: &[u8] = b"\xc0";
    send_to_connection(
        conn_reg,
        sub.connection_id,
        &sub.map_name,
        "search_update",
        key,
        || {
            let leave = ChangeEventType::LEAVE;
            Ok::<_, std::convert::Infallible>(encode_search_update(
                &sub.subscription_id,
                key,
                NIL,
                0.0,
                &[],
                &leave,
            ))
        },
    );
}

/// Sends LEAVE for every key cached by `sub` and empties its cache.
fn leave_all(conn_reg: &ConnectionRegistry, sub: &SearchSubscription) {
    let keys: Vec<String> = sub
        .current_results
        .iter()
        .map(|e| e.key().clone())
        .collect();
    for key in keys {
        sub.current_results.remove(&key);
        send_leave(conn_reg, sub, &key);
    }
}

/// Notifies subscriptions about a Clear: sends LEAVE for every cached key and
/// clears `current_results`. A subscription whose subscribe has not closed
/// records the clear instead, and its close applies it. `generation` is that of
/// the clear.
fn notify_clear_subscriptions(
    subs: &[Arc<SearchSubscription>],
    connection_registry: &ConnectionRegistry,
    generation: u64,
) {
    for sub in subs {
        if let Some(capture) = sub.capture.lock().as_mut() {
            capture.cleared = capture.cleared.max(generation);
            // A value from before the clear must not be sent for a key written
            // again since. A later one, of another partition, stays: the close
            // may leave the clear out and keep the write.
            capture
                .writes
                .retain(|_, (written, _)| *written > generation);
            continue;
        }
        if generation > sub.covered_since.load(Ordering::Relaxed) {
            leave_all(connection_registry, sub);
        }
    }
}

/// Re-scores a single key against all subscriptions for a map and sends
/// ENTER/UPDATE/LEAVE deltas as appropriate. `written` is the value of the
/// write, `None` for a remove. A subscription whose subscribe has not closed
/// records the write instead, and its close notifies it; one whose snapshot
/// holds the write's `generation` leaves it out (`SearchSubscription::covered_since`).
fn notify_key_subscriptions(
    index: &TantivyMapIndex,
    subs: &[Arc<SearchSubscription>],
    connection_registry: &ConnectionRegistry,
    key: &str,
    (generation, written): (u64, Option<&Arc<WrittenValue>>),
    now: u64,
) {
    for sub in subs {
        if let Some(capture) = sub.capture.lock().as_mut() {
            capture
                .writes
                .insert(key.to_owned(), (generation, written.cloned()));
            continue;
        }
        // Relaxed: the close stored it before it released the capture lock
        // taken above.
        if generation <= sub.covered_since.load(Ordering::Relaxed) {
            continue;
        }
        notify_key(
            Some(index),
            sub,
            connection_registry,
            key,
            written.map(Arc::as_ref),
            now,
        );
    }
}

/// Re-scores `key` for one subscription against `index` (`None`: no match)
/// and sends its ENTER/UPDATE/LEAVE delta, an ENTER or UPDATE with the record
/// `written`. A remove (`None`) and a record that has expired at `now` are no
/// match, whatever the index holds: it may already hold a later write of the
/// key, whose own delta follows (`TG-LIVE-002`).
fn notify_key(
    index: Option<&TantivyMapIndex>,
    sub: &SearchSubscription,
    connection_registry: &ConnectionRegistry,
    key: &str,
    written: Option<&WrittenValue>,
    now: u64,
) {
    let min_score = sub.options.min_score.unwrap_or(0.0);
    let matched = written
        .filter(|written| written.is_live(now))
        .and_then(|written| Some((written, index?.score_single_document(key, &sub.query)?)))
        .filter(|(_, doc)| doc.score >= min_score);
    let Some((written, doc)) = matched else {
        if sub.current_results.remove(key).is_some() {
            send_leave(connection_registry, sub, key);
        }
        return;
    };

    let known = sub.current_results.insert(
        key.to_owned(),
        CachedSearchResult {
            score: doc.score,
            matched_terms: doc.matched_terms.clone(),
        },
    );
    let change_type = if known.is_some() {
        ChangeEventType::UPDATE
    } else {
        ChangeEventType::ENTER
    };
    send_to_connection(
        connection_registry,
        sub.connection_id,
        &sub.map_name,
        "search_update",
        key,
        || {
            written.encoded().map(|value| {
                encode_search_update(
                    &sub.subscription_id,
                    key,
                    value,
                    doc.score,
                    &doc.matched_terms,
                    &change_type,
                )
            })
        },
    );
}

/// The operations of one batch by map, each with the write generation of its
/// event.
type OpsByMap = HashMap<String, Vec<(u64, IndexOp)>>;

/// Phase 1 of `process_batch`: the generation of the last clear of each map
/// that was cleared, and the last operation of each key since it.
fn last_op_per_key(batch: Vec<MutationEvent>) -> (HashMap<String, u64>, OpsByMap) {
    let mut per_key_ops: HashMap<(String, String), (u64, IndexOp)> = HashMap::new();
    let mut cleared_maps: HashMap<String, u64> = HashMap::new();

    for evt in batch {
        match evt.op {
            IndexOp::Clear => {
                // A later write queued before the clear stays: a receiver may
                // hold the clear and not the write.
                per_key_ops.retain(|(m, _), (generation, _)| {
                    *m != evt.map_name || *generation > evt.generation
                });
                cleared_maps.insert(evt.map_name, evt.generation);
            }
            IndexOp::Index { ref key, .. } | IndexOp::Remove { ref key, .. } => {
                let map_key = (evt.map_name, key.clone());
                per_key_ops.insert(map_key, (evt.generation, evt.op));
            }
        }
    }

    // Group per-key ops by map_name.
    let mut ops_by_map = OpsByMap::new();
    for ((map_name, _), op) in per_key_ops {
        ops_by_map.entry(map_name).or_default().push(op);
    }
    for map_name in cleared_maps.keys() {
        ops_by_map.entry(map_name.clone()).or_default();
    }
    (cleared_maps, ops_by_map)
}

/// What a batch could not write to its index: the last event of each key, after
/// the clear if there was one. Nobody was notified of them.
struct FailedBatch {
    events: Vec<MutationEvent>,
    error: String,
}

/// Phase 2 of `process_batch` for one map: writes its clear and its operations
/// that `index` does not hold already. Returns the index to put in the place of
/// `index` when there was none or it was cleared; an error leaves `index` as it
/// was, or with all of the operations.
fn write_to_index(
    index: Option<&TantivyMapIndex>,
    clear: Option<u64>,
    ops: &[(u64, IndexOp)],
) -> tantivy::Result<Option<TantivyMapIndex>> {
    let covers = index.map_or(0, |index| index.covers);
    let kept = index.filter(|_| clear.is_none_or(|generation| generation <= covers));
    let fresh = match kept {
        Some(_) => None,
        None => Some(TantivyMapIndex {
            covers,
            ..TantivyMapIndex::new()?
        }),
    };
    let mut docs = ops
        .iter()
        .filter(|(generation, _)| *generation > covers)
        .filter_map(|(_, op)| match op {
            IndexOp::Index { key, written } => Some((key, Some(extract_all_text(&written.value)))),
            IndexOp::Remove { key } => Some((key, None)),
            IndexOp::Clear => None,
        })
        .peekable();
    if let Some(target) = kept.or(fresh.as_ref()) {
        if docs.peek().is_some() {
            target.write(true, docs)?;
        }
    }
    Ok(fresh)
}

/// Processes a batch of mutation events: indexes documents, then notifies subscribers.
///
/// Three phases:
///   1. Deduplicate per `(map_name, key)` keeping the last `IndexOp`. A `Clear` op
///      discards the per-key ops of that map from before it.
///   2. Acquire WRITE lock per map, apply index/remove/clear ops, commit once.
///      While a population of the map runs, log what is applied for its swap.
///   3. Acquire READ lock, re-score subscriptions, send ENTER/UPDATE/LEAVE deltas.
///      For `Clear` ops, send LEAVE for all cached keys and clear `current_results`.
///
/// Each receiver of an event leaves out one it already holds, by its write
/// generation (`TG-LIVE-002`, see `MutationEvent::generation`): the index and
/// the replay log in phase 2, each subscription in phase 3 or at its close.
///
/// # Errors
///
/// The index of a map could not be written, also by a panic. Its events come
/// back; processing them again does no harm.
fn process_batch(
    batch: Vec<MutationEvent>,
    registry: &Arc<SearchRegistry>,
    indexes: &Arc<RwLock<HashMap<String, TantivyMapIndex>>>,
    connection_registry: &Arc<ConnectionRegistry>,
    link: &OnceLock<Arc<SearchShared>>,
) -> Result<(), FailedBatch> {
    let (mut cleared_maps, mut ops_by_map) = last_op_per_key(batch);

    // --- Phase 2: Index documents (WRITE lock, one commit per map) ---
    let mut failed: Vec<(String, String)> = Vec::new();
    // Dropped after the lock is released: freeing a large index takes time.
    let mut replaced = Vec::new();
    {
        let mut indexes_w = indexes.write();
        // A population swaps in an index built from its scan; what is applied
        // here meanwhile is logged and replayed onto it (`TG-READ-001`).
        let mut replay = link.get().map(|shared| shared.replay.lock());
        for (map_name, ops) in &ops_by_map {
            let clear = cleared_maps.get(map_name).copied();
            // Logged also when the write below fails: a replay of what is
            // tried again later changes nothing.
            if let Some(log) = replay.as_mut().and_then(|logs| logs.get_mut(map_name)) {
                log.record(clear, ops);
            }
            let index = indexes_w.get(map_name);
            match caught(|| write_to_index(index, clear, ops)) {
                Ok(Ok(None)) => {}
                Ok(Ok(Some(index))) => replaced.push(indexes_w.insert(map_name.clone(), index)),
                Ok(Err(error)) => failed.push((map_name.clone(), error.to_string())),
                Err(panic) => failed.push((map_name.clone(), panic)),
            }
        }
    } // WRITE lock dropped
    drop(replaced);

    let mut events = Vec::new();
    for (map_name, _) in &failed {
        let clear = cleared_maps.remove(map_name);
        let ops = ops_by_map.remove(map_name).unwrap_or_default();
        events.extend(
            clear
                .map(|generation| (generation, IndexOp::Clear))
                .into_iter()
                .chain(ops)
                .map(|(generation, op)| MutationEvent {
                    map_name: map_name.clone(),
                    generation,
                    op,
                }),
        );
    }

    // --- Phase 3: Notify subscribers ---
    // A cleared map is in `ops_by_map` too.
    for (map_name, ops) in &ops_by_map {
        let subs = registry.get_subscriptions_for_map(map_name);
        let notify = || {
            #[cfg(test)]
            assert!(WRITE_FAULT.get().0 != Some(WriteFault::Notify), "injected");
            if let Some(generation) = cleared_maps.get(map_name) {
                notify_clear_subscriptions(&subs, connection_registry, *generation);
            }
            if subs.is_empty() {
                return;
            }

            let indexes_read = indexes.read();
            let Some(index) = indexes_read.get(map_name) else {
                return;
            };

            for (generation, op) in ops {
                let (key, written) = match op {
                    IndexOp::Index { key, written } => (key, Some(written)),
                    IndexOp::Remove { key } => (key, None),
                    IndexOp::Clear => continue,
                };
                // An observer is attached before its store serves a write, so only
                // a test meets the case without a clock: nothing has expired then.
                let now = link.get().map_or(0, |shared| shared.factory.now_ms());
                notify_key_subscriptions(
                    index,
                    &subs,
                    connection_registry,
                    key,
                    (*generation, written),
                    now,
                );
            }
        };
        // A panic must not end the task that brings every later write. The batch
        // is written, so it is not tried again.
        if let Err(error) = caught(notify) {
            tracing::error!(
                map = ?map_name,
                error,
                "the live searches of the map were not told of all writes of a batch"
            );
        }
    }

    // --- Phase 4: Notify hybrid subscribers ---
    // Mark each mutated map dirty (cleared maps are in `ops_by_map` too); the
    // one notifier task re-evaluates each dirty map once per pass.
    if let Some(shared) = link.get() {
        for map_name in ops_by_map.keys() {
            shared.mark_dirty(map_name);
        }
        #[cfg(test)]
        shared.batches.fetch_add(1, Ordering::SeqCst);
    }
    match failed.pop() {
        Some((_, error)) => Err(FailedBatch { events, error }),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Full-text index population
// ---------------------------------------------------------------------------

/// The message a search answers when the population it waited for failed.
const STORE_SCAN_FAILED: &str = "store scan failed";

/// Populates per-map full-text indexes from every stored record
/// (`TG-READ-001`).
///
/// A population runs in its own spawned task, at most one per map; a search
/// that needs population while one runs joins it. It reads through
/// `RecordStoreFactory::scan_merged_batches`, builds a new index on a blocking
/// thread, and takes the indexes' write lock only to swap it in. It records
/// the map as populated only when the map's write generation did not move
/// between the read before its resident snapshot and the swap.
///
/// At most [`MAX_POPULATIONS`] run at a time, the others wait their turn. A map
/// without a stored record gets no index, and a search of it leaves nothing
/// behind: its name is the caller's choice (`TG-SRCH-003`).
///
/// Lock order: `indexes`, then `states`, then `shared.replay`. A thread that
/// holds one of them takes no earlier one.
struct Populations {
    factory: Arc<RecordStoreFactory>,
    indexes: Arc<RwLock<HashMap<String, TantivyMapIndex>>>,
    needs_population: Arc<DashMap<String, AtomicBool>>,
    shared: Arc<SearchShared>,
    states: Mutex<HashMap<String, PopState>>,
    next_id: AtomicU64,
    permits: tokio::sync::Semaphore,
    /// One, for refills: searches keep the other places of `permits`.
    refill_permit: tokio::sync::Semaphore,
    /// Populations started so far.
    #[cfg(test)]
    started: AtomicU64,
    /// When set, the blocking indexer panics in its commit.
    #[cfg(test)]
    commit_panic: AtomicBool,
    /// Held after the scan and the indexer finish, before the swap; keyed by
    /// map name.
    #[cfg(test)]
    swap_hold: crate::service::domain::query::DrainHold,
    /// Calls of `ensure` that have begun to wait for a population's outcome.
    #[cfg(test)]
    waiting: AtomicU64,
}

impl Populations {
    /// Returns once `map_name`'s index answers from a completed population
    /// that started at write generation `min_generation` or later: at once when
    /// the map is populated from such a generation, else after the population
    /// this call joins or starts. A population in flight that started earlier
    /// is waited for, never doubled, and the state is then judged again.
    /// `min_generation` 0 accepts any completed population.
    ///
    /// # Errors
    ///
    /// The population failed or panicked: its store scan or its indexer.
    async fn ensure(self: &Arc<Self>, map_name: &str, min_generation: u64) -> anyhow::Result<()> {
        loop {
            let (mut outcome, joined) = {
                let mut states = self.states.lock();
                let flagged = self
                    .needs_population
                    .get(map_name)
                    .is_some_and(|flag| flag.load(Ordering::Acquire));
                match states.get(map_name) {
                    Some(PopState::Populated { generation })
                        if !flagged && *generation >= min_generation =>
                    {
                        return Ok(());
                    }
                    Some(PopState::InFlight {
                        start_generation,
                        outcome,
                        ..
                    }) => (outcome.clone(), *start_generation >= min_generation),
                    _ => (self.start(Some(&mut states), map_name), true),
                }
            };
            #[cfg(test)]
            self.waiting.fetch_add(1, Ordering::SeqCst);
            let succeeded = outcome
                .wait_for(Option::is_some)
                .await
                .is_ok_and(|done| *done == Some(true));
            if joined {
                return if succeeded {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!(STORE_SCAN_FAILED))
                };
            }
        }
    }

    /// Fills the index of `map_name` again, behind its searches, when batches
    /// have added too many segments, which no batch may merge. They are counted
    /// from the last filling: a large map has many by itself, and a filling that
    /// failed is not started by each batch.
    fn refill(self: &Arc<Self>, map_name: &str) {
        let indexes = self.indexes.read();
        let Some(index) = indexes.get(map_name) else {
            return;
        };
        let segments = index.segments();
        if segments > index.refill_above.load(Ordering::Relaxed) {
            let above = segments + MAX_ADDED_SEGMENTS;
            index.refill_above.store(above, Ordering::Relaxed);
            // Every population starts under this lock and has a log while it runs.
            let _states = self.states.lock();
            if !self.shared.replay.lock().contains_key(map_name) {
                self.start(None, map_name);
            }
        }
    }

    /// Starts a population of `map_name` under the `states` lock and returns
    /// the receiver of its outcome. Without `states` it is a refill: the map
    /// stays as populated as it is, because the old index answers until the swap
    /// and the new one then holds the same writes, and a population that a search
    /// needs meanwhile takes its place.
    fn start(
        self: &Arc<Self>,
        states: Option<&mut HashMap<String, PopState>>,
        map_name: &str,
    ) -> tokio::sync::watch::Receiver<Option<bool>> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // Both before the resident snapshot: a write the snapshot misses bumps
        // the generation after this read (the observer runs after the engine
        // reflects the write), so this population cannot record "populated".
        if let (Some(_), Some(flag)) = (&states, self.needs_population.get(map_name)) {
            flag.store(false, Ordering::Release);
        }
        // SeqCst: compared with a subscribe's `covered_since`, which is read in
        // the same single order (`TG-LIVE-002`). Downgrading it reopens the
        // skipped-write race: the population could be accepted by a
        // subscription whose coverage counts a write its scan missed.
        let start_generation = self.shared.generation(map_name).load(Ordering::SeqCst);
        // Before the spawn, so before the scan: phase 2 logs every write it
        // applies to the old index from here on.
        self.shared.replay.lock().insert(
            map_name.to_owned(),
            ReplayLog {
                population_id: id,
                start_generation,
                cleared: false,
                ops: HashMap::new(),
            },
        );
        let (tx, rx) = tokio::sync::watch::channel(None);
        let refill = states.is_none();
        if let Some(states) = states {
            states.insert(
                map_name.to_owned(),
                PopState::InFlight {
                    id,
                    start_generation,
                    outcome: rx.clone(),
                },
            );
        }
        // Spawned, not awaited in the request future: a request timeout that
        // drops the search cannot cut the population.
        tokio::spawn(Arc::clone(self).run(map_name.to_owned(), id, start_generation, tx, refill));
        rx
    }

    async fn run(
        self: Arc<Self>,
        map_name: String,
        id: u64,
        start_generation: u64,
        outcome: tokio::sync::watch::Sender<Option<bool>>,
        refill: bool,
    ) {
        // Publishes "failed" and releases the in-flight marker on every exit
        // that does not finish, a panic included.
        let guard = PopGuard {
            pops: Arc::clone(&self),
            map_name: map_name.clone(),
            id,
            outcome,
            finished: false,
        };
        #[cfg(test)]
        self.started.fetch_add(1, Ordering::SeqCst);
        // After the guard, so that every way out frees those who wait. Never
        // closed; they are given in the order they were asked for. A refill first
        // takes the one of the refills; asking for none does not wait.
        let _one = self.refill_permit.acquire_many(u32::from(refill)).await;
        let _permit = self.permits.acquire().await;
        if own_log(&mut self.shared.replay.lock(), &map_name, id).is_none() {
            return;
        }
        let generation = self.shared.generation(&map_name);

        // Capacity 1: back-pressure from the indexer to the scan, at most one
        // batch queued.
        let (batch_tx, mut batch_rx) = mpsc::channel::<Vec<(String, RecordValue)>>(1);
        #[cfg(test)]
        let commit_panic = self.commit_panic.load(Ordering::SeqCst);
        let (shared, name) = (Arc::clone(&self.shared), map_name.clone());
        // `None` when the scan gave no record.
        let indexer = tokio::task::spawn_blocking(move || {
            let mut docs = std::iter::from_fn(|| batch_rx.blocking_recv())
                .flatten()
                .map(|(key, value)| (key, Some(extract_all_text(&record_to_rmpv(&value)))))
                .peekable();
            if docs.peek().is_none() {
                return Ok(None);
            }
            let index = TantivyMapIndex::new()?;
            #[cfg(test)]
            let docs = docs.chain(std::iter::from_fn(|| {
                assert!(!commit_panic, "injected indexer commit panic");
                None
            }));
            index.write(false, docs)?;
            replay_most(&shared, &name, id, index).map(Some)
        });

        let scanned = {
            let batch_tx = &batch_tx;
            self.factory
                .scan_merged_batches(&map_name, move |batch| async move {
                    batch_tx
                        .send(batch)
                        .await
                        .map_err(|_| anyhow::anyhow!("the full-text indexer ended during the scan"))
                })
                .await
        };
        // The indexer cannot tell a finished scan from a failed one by the
        // channel closing, so it only builds; the swap is decided here.
        drop(batch_tx);
        let built = match indexer.await {
            Ok(built) => built.map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let built = match (scanned, built) {
            (Ok(()), Ok(built)) => built,
            // First: an indexer that ended is also what fails the scan.
            (_, Err(error)) => {
                tracing::warn!(map = %map_name, error, "full-text index population failed: the indexer did not finish");
                return;
            }
            (Err(error), _) => {
                tracing::warn!(map = %map_name, error = %error, "full-text index population failed: store scan failed");
                return;
            }
        };

        #[cfg(test)]
        self.swap_hold.pass(&map_name).await;
        let swapped = {
            let mut indexes_w = self.indexes.write();
            // Without its log it would lose writes: a later population of the map
            // has taken its place, or a reset has.
            let log = {
                let mut logs = self.shared.replay.lock();
                if own_log(&mut logs, &map_name, id).is_none() {
                    return;
                }
                logs.remove(&map_name)
            };
            // SeqCst, under the lock: a write that raises the generation after
            // this read is applied after this swap, to an index its batch makes.
            if built.is_none() && generation.load(Ordering::SeqCst) == 0 {
                Ok((indexes_w.remove(&map_name), false))
            } else {
                replay_onto(built, log, true).map(|mut index| {
                    index.covers = start_generation;
                    index.refill_above = AtomicUsize::new(index.segments() + MAX_ADDED_SEGMENTS);
                    (indexes_w.insert(map_name.clone(), index), true)
                })
            }
        };
        // Dropped after the write lock is released: freeing a large index
        // takes time.
        let (replaced, has_index) = match swapped {
            Ok(swapped) => swapped,
            Err(error) => {
                tracing::warn!(map = %map_name, error = %error, "full-text index population failed: the writes made meanwhile could not be added");
                return;
            }
        };
        drop(replaced);
        let overlapped = generation.load(Ordering::SeqCst) != start_generation;
        drop(generation);
        guard.finish((has_index && !overlapped).then_some(PopState::Populated {
            generation: start_generation,
        }));
    }

    #[cfg(test)]
    fn is_populated(&self, map_name: &str) -> bool {
        matches!(
            self.states.lock().get(map_name),
            Some(PopState::Populated { .. })
        )
    }

    #[cfg(test)]
    fn in_flight(&self, map_name: &str) -> bool {
        matches!(
            self.states.lock().get(map_name),
            Some(PopState::InFlight { .. })
        )
    }
}

/// Applies a population's replay log to the index built from its scan (`None`:
/// no record), the writes phase 2 applied to the old index while the population
/// ran (`TG-READ-001`), and returns the index to install. The last call is made
/// under the `indexes` write lock, before the swap.
fn replay_onto(
    built: Option<TantivyMapIndex>,
    log: Option<ReplayLog>,
    under_lock: bool,
) -> tantivy::Result<TantivyMapIndex> {
    let cleared = log.as_ref().is_some_and(|log| log.cleared);
    let index = match built.filter(|_| !cleared) {
        Some(index) => index,
        None => TantivyMapIndex::new()?,
    };
    let ops = log.map(|log| log.ops).unwrap_or_default();
    if !ops.is_empty() {
        let docs = ops
            .into_iter()
            .map(|(key, op)| (key, op.map(|written| extract_all_text(&written.value))));
        index.write(under_lock, docs)?;
    }
    Ok(index)
}

/// Adds the writes made since population `id` began to the index built from its
/// scan, as long as they are too many for the swap. Each round leaves those made
/// during it.
fn replay_most(
    shared: &SearchShared,
    map_name: &str,
    id: u64,
    mut index: TantivyMapIndex,
) -> tantivy::Result<TantivyMapIndex> {
    for _ in 0..8 {
        let log = match own_log(&mut shared.replay.lock(), map_name, id) {
            Some(log) if log.ops.len() > MAX_MERGED_UNDER_LOCK => log.take(),
            _ => break,
        };
        index = replay_onto(Some(index), Some(log), false)?;
    }
    Ok(index)
}

/// Ends one population: publishes its outcome and replaces its in-flight
/// marker, unless a later population or a reset already replaced it.
struct PopGuard {
    pops: Arc<Populations>,
    map_name: String,
    id: u64,
    outcome: tokio::sync::watch::Sender<Option<bool>>,
    finished: bool,
}

impl PopGuard {
    fn settle(&self, next: Option<PopState>) {
        let mut states = self.pops.states.lock();
        if matches!(states.get(&self.map_name), Some(PopState::InFlight { id, .. }) if *id == self.id)
        {
            match next {
                Some(state) => {
                    states.insert(self.map_name.clone(), state);
                }
                None => {
                    states.remove(&self.map_name);
                }
            }
        }
        drop(states);
        // A counter still at 0 that nobody else holds is what the next use
        // would make, so a search need not leave one for each name it was asked
        // for. One that an observer holds stays: a write would raise a counter
        // that nobody reads, and an old index would pass for complete.
        self.pops
            .shared
            .generations
            .remove_if(&self.map_name, |_, counter| {
                Arc::strong_count(counter) == 1 && counter.load(Ordering::SeqCst) == 0
            });
    }

    /// The swap happened. `next` is `Populated` when no write overlapped the
    /// scan; otherwise `None`, and the map stays "needs population" and the
    /// swapped-in index serves only the searches that waited. `None` too for a
    /// map without a record, which has no index.
    fn finish(mut self, next: Option<PopState>) {
        self.settle(next);
        self.finished = true;
        self.outcome.send_replace(Some(true));
    }
}

impl Drop for PopGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.settle(None);
        // Without a swap nothing consumes the log, and phase 2 would keep
        // filling it. Only this population's: after a reset a later population
        // of the map may own the entry.
        {
            let mut logs = self.pops.shared.replay.lock();
            if own_log(&mut logs, &self.map_name, self.id).is_some() {
                logs.remove(&self.map_name);
            }
        }
        self.outcome.send_replace(Some(false));
    }
}

/// Removes a subscription registered by a subscribe handler unless the
/// handler disarms it before its success answer: an error answer, a pipeline
/// timeout or a dropped handler future leave no registration, and so no
/// coverage count, behind. A later registration of the same
/// `(connection, id)` is left alone.
struct RegistrationGuard<'a, S: RegistryEntry> {
    registry: &'a SubscriptionRegistry<S>,
    connection_id: ConnectionId,
    subscription_id: String,
    /// What the handler has registered. Until it has, the guard removes the older
    /// subscription this one was to take the place of: its client is told that
    /// it has none.
    registered: Option<Arc<S>>,
    armed: bool,
}

impl<'a, S: RegistryEntry> RegistrationGuard<'a, S> {
    fn new(
        registry: &'a SubscriptionRegistry<S>,
        connection_id: ConnectionId,
        subscription_id: String,
        registered: Option<Arc<S>>,
    ) -> Self {
        Self {
            registry,
            connection_id,
            subscription_id,
            registered,
            armed: true,
        }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl<S: RegistryEntry> Drop for RegistrationGuard<'_, S> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (connection_id, id) = (self.connection_id, &self.subscription_id);
        match &self.registered {
            Some(sub) => {
                self.registry.unregister_if_same(connection_id, id, sub);
            }
            None => drop(self.registry.unregister(connection_id, id)),
        }
    }
}

// ---------------------------------------------------------------------------
// SearchService
// ---------------------------------------------------------------------------

/// Full-text search domain service backed by per-map tantivy indexes.
///
/// Handles `Operation::Search`, `Operation::SearchSubscribe`,
/// `Operation::SearchUnsubscribe`, `Operation::HybridSearch`,
/// `Operation::HybridSearchSubscribe`, and `Operation::HybridSearchUnsubscribe`.
/// Returns `OperationError::WrongService` for all other operations.
pub struct SearchService {
    registry: Arc<SearchRegistry>,
    hybrid_registry: Arc<HybridSearchRegistry>,
    indexes: Arc<RwLock<HashMap<String, TantivyMapIndex>>>,
    /// Used by hybrid search handler to resolve `IndexRegistry` per map.
    index_observer_factory: Arc<IndexObserverFactory>,
    /// Connection registry used to push hybrid search update deltas.
    connection_registry: Arc<ConnectionRegistry>,
    /// Shutdown signals collected from registered `SearchMutationObserver`s.
    /// Sending `true` on each channel tells the background batch processor to
    /// drain pending events and exit.
    observer_shutdown_signals: RwLock<Vec<Arc<tokio::sync::watch::Sender<bool>>>>,
    /// Shared with `SearchMutationObserver`: set to true when `enqueue_index`/
    /// `enqueue_remove` skips a write due to no active subscriptions. Cleared
    /// by a population before its resident snapshot.
    needs_population: Arc<DashMap<String, AtomicBool>>,
    /// `HybridSearchEngine` wired after construction (two-phase `OnceLock` to break
    /// the circular Arc: `SearchService` -> `HybridSearchEngine` -> `SearchService`).
    hybrid_engine: OnceLock<Arc<HybridSearchEngine>>,
    /// Write generations and the hybrid dirty set, shared with every attached
    /// observer.
    shared: Arc<SearchShared>,
    populations: Arc<Populations>,
    /// Set when the one hybrid notifier task has been spawned.
    notifier_started: AtomicBool,
    waiting_answers: WaitingAnswers,
    /// Maps whose notifier pass has finished, its updates sent.
    #[cfg(test)]
    notifier_passes: AtomicU64,
    /// A notifier pass panics in the evaluation of a subscription with one of
    /// these ids, and in the shared `exact` scan of a map with one of these
    /// names.
    #[cfg(test)]
    panic_at: Mutex<HashSet<String>>,
    /// Full-text subscribe, keyed by subscription id: after `register`, before
    /// the `covered_since` read.
    #[cfg(test)]
    cover_hold: crate::service::domain::query::DrainHold,
    /// Full-text subscribe: after the covering population, before the snapshot.
    #[cfg(test)]
    pre_snapshot_hold: crate::service::domain::query::DrainHold,
    /// Full-text subscribe: after the ranking, before the hits are read.
    #[cfg(test)]
    rank_hold: crate::service::domain::query::DrainHold,
    /// Full-text subscribe: after the snapshot, before the close; hybrid
    /// subscribe: after the snapshot, before the seeding; the evaluation of a
    /// hybrid subscription in a pass: at its start.
    #[cfg(test)]
    subscribe_hold: crate::service::domain::query::DrainHold,
    /// Hybrid subscribe: after the seeding, before the return.
    #[cfg(test)]
    seeded_hold: crate::service::domain::query::DrainHold,
}

/// What a predicate of a live hybrid search may use of the scan it shares in a
/// notifier pass: one task serves every live hybrid search of the node.
const MAX_SCAN_TIME: Duration = Duration::from_secs(1);

/// What the compiled patterns of a shared scan may take before it is given no more
/// predicates. The live searches of a map that need more are served by several scans,
/// because a client may hold any number of them. With one predicate more, of 8 MiB at the
/// most, and 20 for what matching keeps, a scan stays below 32 MiB.
pub(super) const MAX_SCAN_PATTERN_BYTES: usize = 4 * 1024 * 1024;

/// How many changes of its rows a live hybrid search is sent one by one in a pass. The
/// queue of its connection has room for 256 frames, and all its rows may change at once.
const MAX_SINGLE_CHANGES: usize = 50;

/// How many bytes of answers to live hybrid searches may wait for one connection when a
/// pass adds another. The queue counts messages, and an answer can hold 200 large records.
const MAX_WAITING_ANSWERS: usize = 16 * 1024 * 1024;

/// How many bytes of these answers wait for each connection that has any.
type WaitingAnswers = Arc<DashMap<ConnectionId, usize>>;

/// The frame of an answer. It counts as waiting until the writer of its connection has
/// written it, or it is dropped with the connection.
struct WaitingAnswer {
    frame: Vec<u8>,
    connection: ConnectionId,
    waiting: WaitingAnswers,
}

impl AsRef<[u8]> for WaitingAnswer {
    fn as_ref(&self) -> &[u8] {
        &self.frame
    }
}

impl Drop for WaitingAnswer {
    fn drop(&mut self) {
        let left = |_: &ConnectionId, bytes: &mut usize| {
            *bytes -= self.frame.len();
            *bytes == 0
        };
        self.waiting.remove_if_mut(&self.connection, left);
    }
}

/// How long the evaluation of one live hybrid search may take in a pass, as long as
/// a search that is asked once. Its `fullText` part does not give way, but the
/// limits of the text bound it.
const MAX_EVALUATION_TIME: Duration = Duration::from_secs(5);

/// What a live hybrid search is told whose rows a pass could not bring up to date.
const NOT_UP_TO_DATE: &str = "the live search could not be brought up to date";

/// The answer to a `SEARCH` / `SEARCH_SUB` that failed or is refused.
fn search_failed(request_id: String, error: &str) -> SearchRespPayload {
    SearchRespPayload {
        request_id,
        results: Vec::new(),
        total_count: 0,
        error: Some(error.to_string()),
    }
}

/// The record of `key` in `map_name` when a reader may see it at `now`
/// (TG-TTL-001), by the ordinary point read: it loads the key into its store,
/// cost-accounted and evictable (`TG-EVI-001`). `None` when the key is absent,
/// not visible, or its read failed: a hit whose liveness cannot be decided is
/// never served, and one unreadable key does not fail the whole search.
pub(crate) async fn read_visible(
    factory: &RecordStoreFactory,
    map_name: &str,
    key: &str,
    now: u64,
) -> Option<RecordValue> {
    #[cfg(test)]
    READS.with_borrow_mut(|reads| reads.push(key.to_string()));
    let store = factory.get_or_create(map_name, topgun_core::hash_to_partition(key));
    match store.get(key, false).await {
        Ok(record) => record
            .map(|record| record.value)
            .filter(|value| is_visible(value, now)),
        Err(error) => {
            tracing::warn!(map = %map_name, key, error = %error, "search: point read of a hit failed; the hit is left out");
            None
        }
    }
}

/// The predicate that a scan of the map answers for `sub`, if it has the method `exact`.
fn exact_condition(sub: &HybridSearchSubscription) -> Option<&PredicateNode> {
    let exact = sub.methods.contains(&SearchMethod::Exact);
    sub.predicate.as_ref().filter(|_| exact)
}

/// Notes a row as its client has it, or will have it with the answer to its subscribe.
fn note(sub: &HybridSearchSubscription, row: &HybridSearchResult) {
    let noted = CachedHybridResult {
        score: row.score,
        method_scores: row.method_scores.clone(),
        value: row.value.clone(),
    };
    sub.current_results.insert(row.key.clone(), noted);
}

/// Results as an answer carries them.
fn wire_entries(results: Vec<HybridSearchResult>) -> Vec<HybridSearchResultEntry> {
    results
        .into_iter()
        .map(|r| HybridSearchResultEntry {
            key: r.key,
            score: r.score,
            method_scores: wire_scores(&r.method_scores),
            value: r.value,
        })
        .collect()
}

/// The frame of an answer to a live hybrid search, which nothing overtakes on its
/// connection.
fn encode_answer(
    sub: &HybridSearchSubscription,
    results: Vec<HybridSearchResultEntry>,
    search_time_ms: u64,
    error: Option<&str>,
) -> Result<Vec<u8>, OwedLoss> {
    // How a message begins whose type has 18 letters, as a short string and as a longer
    // one, which every reader takes for the same.
    const SHORT: &[u8] = b"\x82\xa4type\xb2";
    const LONG: &[u8] = b"\x82\xa4type\xd9\x12";
    let answer = Message::HybridSearchResp {
        payload: HybridSearchRespPayload {
            request_id: sub.subscription_id.clone(),
            results,
            search_time_ms,
            error: error.map(str::to_string),
        },
    };
    let mut frame = rmp_serde::to_vec_named(&answer).map_err(|error| {
        tracing::error!(
            map = %sub.map_name,
            %error,
            "the answer to a live hybrid search could not be encoded"
        );
        OwedLoss::EncodeFailed
    })?;
    // The writer of a connection lets small messages pass an answer whose type is written
    // as a short string (`TG-WS-004` (a)). Here that would undo what they tell, or let the
    // answer of a pass come before that of the subscribe.
    if frame.starts_with(SHORT) {
        frame.splice(..SHORT.len(), LONG.iter().copied());
    }
    Ok(frame)
}

fn wire_scores(scores: &HashMap<SearchMethod, f64>) -> HashMap<WireSearchMethod, f64> {
    let scores = scores.iter().map(|(method, score)| {
        let method = match method {
            SearchMethod::Exact => WireSearchMethod::Exact,
            SearchMethod::FullText => WireSearchMethod::FullText,
            SearchMethod::Semantic => WireSearchMethod::Semantic,
        };
        (method, *score)
    });
    scores.collect()
}

/// Whether a hybrid search is refused for its text. A text that is only
/// embedded may have any length.
fn hybrid_text_too_long(methods: &[WireSearchMethod], text: &str) -> bool {
    methods.contains(&WireSearchMethod::FullText) && text.len() > MAX_SEARCH_TEXT_BYTES
}

/// Awaits one part of a hybrid notifier pass. A panic in it is an error like
/// any other, so it ends that part and not the one task that serves every live
/// hybrid search (`TG-SRCH-003`).
async fn attempt<T>(part: impl Future<Output = Result<T, HybridSearchError>>) -> Result<T, String> {
    let mut part = pin!(part);
    std::future::poll_fn(|cx| {
        // It is not polled again after a panic, and a row is sent before it is
        // noted.
        match caught(|| part.as_mut().poll(cx)) {
            Ok(poll) => poll.map_err(for_log),
            Err(panic) => Poll::Ready(Err(panic)),
        }
    })
    .await
}

/// `error` with all that caused it, cut: a provider answers what it likes.
fn for_log(error: HybridSearchError) -> String {
    let error = anyhow::Error::new(error);
    format!("{error:#}").chars().take(1_000).collect()
}

/// The answer to a hybrid search. The client is told what failed, and the log why, if
/// there is more to say.
fn hybrid_answer(
    request_id: &str,
    map_name: &str,
    start: std::time::Instant,
    found: Result<Vec<HybridSearchResult>, HybridSearchError>,
) -> OperationResponse {
    let search_time_ms = elapsed_ms(start);
    let (results, error) = match found {
        Ok(results) => (wire_entries(results), None),
        Err(error) => {
            let text = error.to_string();
            if std::error::Error::source(&error).is_some() {
                tracing::warn!(map = ?map_name, error = ?for_log(error), "a hybrid search failed");
            }
            (Vec::new(), Some(text))
        }
    };
    OperationResponse::Message(Box::new(Message::HybridSearchResp {
        payload: HybridSearchRespPayload {
            request_id: request_id.to_string(),
            results,
            search_time_ms,
            error,
        },
    }))
}

/// The floats of a query vector as it comes over the wire: little-endian, four bytes
/// each.
fn decode_query_vector(bytes: &[u8]) -> Result<Vec<f32>, HybridSearchError> {
    let (floats, rest) = bytes.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(HybridSearchError::VectorBytes);
    }
    Ok(floats.iter().map(|b| f32::from_le_bytes(*b)).collect())
}

fn search_methods(methods: &[WireSearchMethod]) -> Vec<SearchMethod> {
    methods
        .iter()
        .map(|method| match method {
            WireSearchMethod::Exact => SearchMethod::Exact,
            WireSearchMethod::FullText => SearchMethod::FullText,
            WireSearchMethod::Semantic => SearchMethod::Semantic,
        })
        .collect()
}

/// Runs `part` and gives a panic in it as an error text. Unwind-safe for its
/// callers: every guard `part` holds is released by the unwind, and none goes on
/// with what it left half done.
fn caught<T>(part: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(part)).map_err(|payload| {
        // Cut: it may hold a client's value.
        let message: String = panic_payload_message(payload.as_ref())
            .chars()
            .take(256)
            .collect();
        // A payload's own `Drop` may panic, and so may the one that yields.
        if let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
            std::mem::forget(second);
        }
        format!("panicked: {message}")
    })
}

/// Convert an `Instant` elapsed duration to milliseconds, saturating at `u64::MAX`.
fn elapsed_ms(start: std::time::Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl SearchService {
    /// Creates a new `SearchService`.
    ///
    /// `hybrid_registry` must be the same `Arc` shared with `SearchObserverFactory`
    /// so that mutations indexed by the observer are visible to hybrid subscribers.
    #[must_use]
    pub fn new(
        registry: Arc<SearchRegistry>,
        hybrid_registry: Arc<HybridSearchRegistry>,
        indexes: Arc<RwLock<HashMap<String, TantivyMapIndex>>>,
        record_store_factory: Arc<RecordStoreFactory>,
        connection_registry: Arc<ConnectionRegistry>,
        needs_population: Arc<DashMap<String, AtomicBool>>,
        index_observer_factory: Arc<IndexObserverFactory>,
    ) -> Self {
        let shared = Arc::new(SearchShared::new(Arc::clone(&record_store_factory)));
        let populations = Arc::new(Populations {
            factory: record_store_factory,
            indexes: Arc::clone(&indexes),
            needs_population: Arc::clone(&needs_population),
            shared: Arc::clone(&shared),
            states: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            permits: tokio::sync::Semaphore::new(MAX_POPULATIONS),
            refill_permit: tokio::sync::Semaphore::new(1),
            #[cfg(test)]
            started: AtomicU64::new(0),
            #[cfg(test)]
            commit_panic: AtomicBool::new(false),
            #[cfg(test)]
            swap_hold: crate::service::domain::query::DrainHold::default(),
            #[cfg(test)]
            waiting: AtomicU64::new(0),
        });
        Self {
            registry,
            hybrid_registry,
            indexes,
            index_observer_factory,
            connection_registry,
            observer_shutdown_signals: RwLock::new(Vec::new()),
            needs_population,
            hybrid_engine: OnceLock::new(),
            shared,
            populations,
            notifier_started: AtomicBool::new(false),
            waiting_answers: Arc::default(),
            #[cfg(test)]
            notifier_passes: AtomicU64::new(0),
            #[cfg(test)]
            panic_at: Mutex::new(HashSet::new()),
            #[cfg(test)]
            cover_hold: crate::service::domain::query::DrainHold::default(),
            #[cfg(test)]
            pre_snapshot_hold: crate::service::domain::query::DrainHold::default(),
            #[cfg(test)]
            rank_hold: crate::service::domain::query::DrainHold::default(),
            #[cfg(test)]
            subscribe_hold: crate::service::domain::query::DrainHold::default(),
            #[cfg(test)]
            seeded_hold: crate::service::domain::query::DrainHold::default(),
        }
    }

    /// Wires the `HybridSearchEngine` after construction (two-phase `OnceLock`
    /// to break the circular Arc: `SearchService` -> `HybridSearchEngine` -> `SearchService`).
    ///
    /// # Panics
    ///
    /// Panics if called more than once (prevents accidental double-wiring).
    pub fn set_hybrid_engine(&self, engine: Arc<HybridSearchEngine>) {
        assert!(
            self.hybrid_engine.set(engine).is_ok(),
            "hybrid_engine set twice"
        );
    }

    /// Registers an observer's shutdown signal so that `ManagedService::shutdown()`
    /// can flush all background batch processors.
    pub fn register_observer_shutdown(&self, signal: Arc<tokio::sync::watch::Sender<bool>>) {
        self.observer_shutdown_signals.write().push(signal);
    }

    /// Attaches the observer behind `link` to this service (its write
    /// generations and hybrid dirty set) and, on the first call, spawns the one
    /// hybrid notifier task.
    ///
    /// A pass of the notifier takes the whole dirty set and re-evaluates each
    /// map in it once; passes are sequential, and wakes that arrive while a pass
    /// runs are served by the next one. The task holds an `Arc<SearchService>`;
    /// it lives as long as the process.
    pub fn spawn_hybrid_notifier(self: &Arc<Self>, link: HybridLink) {
        let HybridLink { cell } = link;
        let _ = cell.set(Arc::clone(&self.shared));
        if self.notifier_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                svc.shared.dirty_wake.notified().await;
                for map_name in svc.shared.take_dirty() {
                    svc.populations.refill(&map_name);
                    svc.notify_hybrid_subscriptions_for_map(&map_name).await;
                    #[cfg(test)]
                    svc.notifier_passes.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
    }

    /// Executes a search against the index for a map and builds `SearchResultEntry` list.
    ///
    /// Each hit is checked by a point read and kept only when its record is
    /// visible at `now`, read once per request (TG-TTL-001). Stated limits: the
    /// page may hold fewer than `limit` hits until the expiry sweep removes an
    /// expired key from the index, and a hit whose point read fails is left out
    /// of that page.
    async fn execute_search(
        &self,
        map_name: &str,
        query_str: &str,
        options: &SearchOptions,
    ) -> anyhow::Result<Vec<SearchResultEntry>> {
        self.populations.ensure(map_name, 0).await?;
        let scored_docs = self.search_current_index(map_name, query_str, options);
        Ok(self.visible_entries(map_name, scored_docs).await)
    }

    /// The entries of `scored_docs` whose record is visible, by the point read
    /// of `read_visible` at one `now` for the whole request, each with the
    /// record that read returned (`TG-SRCH-001`). It may be newer than the
    /// score beside it.
    async fn visible_entries(
        &self,
        map_name: &str,
        scored_docs: Vec<ScoredDoc>,
    ) -> Vec<SearchResultEntry> {
        let factory = &self.populations.factory;
        let now = factory.now_ms();
        let mut results = Vec::with_capacity(scored_docs.len());
        for doc in scored_docs {
            let Some(record) = read_visible(factory, map_name, &doc.key, now).await else {
                continue;
            };
            results.push(SearchResultEntry {
                key: doc.key,
                value: match &record {
                    RecordValue::Lww { value, .. } => value_to_rmpv(value),
                    // An OR-Map key has several values and is no row of a query.
                    RecordValue::OrMap { .. } | RecordValue::OrTombstones { .. } => {
                        rmpv::Value::Nil
                    }
                },
                score: doc.score,
                matched_terms: doc.matched_terms,
            });
        }
        results
    }

    /// Ends the subscribe of `sub` (`TG-LIVE-002`): seeds its cache with the
    /// snapshot, applies a captured clear, sends every captured write through
    /// the live path, scored against the current index, and ends the capture.
    /// It holds the `indexes` read guard and then `sub.capture`, so no phase 3
    /// of the map interleaves with it. The snapshot holds every write up to
    /// `covered_since`; a captured event at or below it is left out.
    fn close_subscribe(
        &self,
        sub: &SearchSubscription,
        covered_since: u64,
        snapshot: &[SearchResultEntry],
    ) {
        let indexes = self.indexes.read();
        let mut capture = sub.capture.lock();
        sub.covered_since.store(covered_since, Ordering::Relaxed);
        for entry in snapshot {
            sub.current_results.insert(
                entry.key.clone(),
                CachedSearchResult {
                    score: entry.score,
                    matched_terms: entry.matched_terms.clone(),
                },
            );
        }
        let Some(captured) = capture.take() else {
            return;
        };
        if captured.cleared > covered_since {
            leave_all(&self.connection_registry, sub);
        }
        let index = indexes.get(&sub.map_name);
        let now = self.shared.factory.now_ms();
        for (key, (generation, written)) in &captured.writes {
            if *generation <= covered_since {
                continue;
            }
            notify_key(
                index,
                sub,
                &self.connection_registry,
                key,
                written.as_deref(),
                now,
            );
        }
    }

    /// Searches `map_name`'s current index as it is; no index: no hit.
    fn search_current_index(
        &self,
        map_name: &str,
        query_str: &str,
        options: &SearchOptions,
    ) -> Vec<ScoredDoc> {
        self.indexes
            .read()
            .get(map_name)
            .map(|index| index.search(query_str, options))
            .unwrap_or_default()
    }

    async fn handle(&self, op: Operation) -> Result<OperationResponse, OperationError> {
        match op {
            Operation::Search { ctx: _, payload } => {
                if payload.query.len() > MAX_SEARCH_TEXT_BYTES {
                    return Ok(OperationResponse::Message(Box::new(Message::SearchResp {
                        payload: search_failed(payload.request_id, SEARCH_TEXT_TOO_LONG),
                    })));
                }
                let options = payload.options.unwrap_or_default();
                let resp_payload = match self
                    .execute_search(&payload.map_name, &payload.query, &options)
                    .await
                {
                    Ok(results) => SearchRespPayload {
                        request_id: payload.request_id,
                        total_count: u32::try_from(results.len()).unwrap_or(u32::MAX),
                        results,
                        error: None,
                    },
                    Err(_) => search_failed(payload.request_id, STORE_SCAN_FAILED),
                };
                Ok(OperationResponse::Message(Box::new(Message::SearchResp {
                    payload: resp_payload,
                })))
            }

            Operation::SearchSubscribe { ctx, payload } => {
                let connection_id = ctx.connection_id.ok_or_else(|| {
                    OperationError::Internal(anyhow::anyhow!(
                        "SearchSubscribe requires connection_id in OperationContext"
                    ))
                })?;
                if payload.query.len() > MAX_SEARCH_TEXT_BYTES {
                    return Ok(OperationResponse::Message(Box::new(Message::SearchResp {
                        payload: search_failed(payload.subscription_id, SEARCH_TEXT_TOO_LONG),
                    })));
                }
                let options = payload.options.unwrap_or_default();
                // Registered before the snapshot, capturing: until the close
                // below, phase 3 records each write it processes for this
                // subscription, so no write falls between the snapshot and
                // the registration (`TG-LIVE-002`).
                let mut sub = SearchSubscription::new(
                    payload.subscription_id.clone(),
                    connection_id,
                    payload.map_name.clone(),
                    payload.query.clone(),
                    options.clone(),
                );
                sub.capture = Mutex::new(Some(Capture::default()));
                let sub = self.registry.register(sub);
                let guard = RegistrationGuard::new(
                    &self.registry,
                    connection_id,
                    payload.subscription_id.clone(),
                    Some(Arc::clone(&sub)),
                );
                #[cfg(test)]
                self.cover_hold.pass(&payload.subscription_id).await;

                // The index must hold every write skipped before the
                // registration. A failed population is answered as an error
                // and leaves no registration: a subscription seeded from an
                // incomplete index would look complete to the client.
                let covered_since = self.registry.covered_since(
                    &payload.map_name,
                    &self.shared.generation(&payload.map_name),
                );
                if self
                    .populations
                    .ensure(&payload.map_name, covered_since)
                    .await
                    .is_err()
                {
                    return Ok(OperationResponse::Message(Box::new(Message::SearchResp {
                        payload: search_failed(payload.subscription_id, STORE_SCAN_FAILED),
                    })));
                }
                #[cfg(test)]
                self.pre_snapshot_hold.pass(&payload.subscription_id).await;
                let docs = self.search_current_index(&payload.map_name, &payload.query, &options);
                #[cfg(test)]
                self.rank_hold.pass(&payload.subscription_id).await;
                let results = self.visible_entries(&payload.map_name, docs).await;
                #[cfg(test)]
                self.subscribe_hold.pass(&payload.subscription_id).await;
                self.close_subscribe(&sub, covered_since, &results);
                guard.disarm();

                let total_count = u32::try_from(results.len()).unwrap_or(u32::MAX);
                let resp_payload = SearchRespPayload {
                    request_id: payload.subscription_id,
                    results,
                    total_count,
                    error: None,
                };
                Ok(OperationResponse::Message(Box::new(Message::SearchResp {
                    payload: resp_payload,
                })))
            }

            Operation::SearchUnsubscribe { ctx, payload } => Ok(handle_unsubscribe(
                &self.registry,
                ctx.connection_id,
                &payload.subscription_id,
            )),

            _ => Err(OperationError::WrongService),
        }
    }

    /// The indexes of `map_name`; none for a map that was given none. Only `semantic`
    /// needs one.
    fn index_registry(&self, map_name: &str) -> Arc<IndexRegistry> {
        self.index_observer_factory
            .get_registry(map_name)
            .unwrap_or_default()
    }

    /// Serves a hybrid search that is asked once.
    async fn handle_hybrid_search(
        &self,
        payload: &HybridSearchPayload,
    ) -> Result<Vec<HybridSearchResult>, HybridSearchError> {
        if hybrid_text_too_long(&payload.methods, &payload.query_text) {
            return Err(HybridSearchError::TextTooLong);
        }
        let query_vector = payload.query_vector.as_ref();
        let query_vector = query_vector
            .map(|bytes| decode_query_vector(bytes))
            .transpose()?;
        let engine = self.hybrid_engine.get();
        let engine = engine.ok_or(HybridSearchError::NoEngine)?;
        let mut results = engine
            .hybrid_search(HybridSearchParams {
                map_name: &payload.map_name,
                index_registry: &self.index_registry(&payload.map_name),
                query_text: &payload.query_text,
                query_vector: query_vector.as_deref(),
                predicate: payload.predicate.as_ref(),
                methods: &search_methods(&payload.methods),
                k: payload.k as usize,
                include_value: payload.include_value.unwrap_or(true),
            })
            .await?;
        if let Some(min_score) = payload.min_score {
            results.retain(|r| r.score >= min_score);
        }
        Ok(results)
    }

    /// Opens a live hybrid search and gives its first rows.
    ///
    /// Embeds its text once, before it is registered, and keeps the vector in the
    /// subscription, so no notifier pass asks the provider (`TG-SRCH-002`). Registers
    /// the subscription unseeded, makes sure a fullText leg reads an index that covers
    /// the registration, evaluates the snapshot and seeds the subscription with it.
    ///
    /// Queues the answer itself, before any pass may evaluate the subscription, so none
    /// overtakes it (`TG-LIVE-002`), and gives `None`. Where the queue has no room it gives
    /// the rows, to be answered as every other request: a subscribe neither waits here,
    /// where it would hold every search of the node, nor ends its connection.
    ///
    /// # Errors
    ///
    /// Whatever the error, no live search with this id is left on this connection: a
    /// subscription seeded empty would look complete, and an older one with this id
    /// would send its rows for a search the client has replaced.
    async fn handle_hybrid_search_subscribe(
        &self,
        connection_id: ConnectionId,
        payload: &HybridSearchSubPayload,
    ) -> Result<Option<Vec<HybridSearchResult>>, HybridSearchError> {
        let start = std::time::Instant::now();
        let mut guard = RegistrationGuard::new(
            &self.hybrid_registry,
            connection_id,
            payload.subscription_id.clone(),
            None,
        );
        if hybrid_text_too_long(&payload.methods, &payload.query_text) {
            return Err(HybridSearchError::TextTooLong);
        }
        let query_vector = payload.query_vector.as_ref();
        let query_vector = query_vector
            .map(|bytes| decode_query_vector(bytes))
            .transpose()?;
        let engine = self.hybrid_engine.get();
        let engine = engine.ok_or(HybridSearchError::NoEngine)?;
        let index_registry = self.index_registry(&payload.map_name);
        let methods = search_methods(&payload.methods);
        let params = HybridSearchParams {
            map_name: &payload.map_name,
            index_registry: &index_registry,
            query_text: &payload.query_text,
            query_vector: query_vector.as_deref(),
            predicate: payload.predicate.as_ref(),
            methods: &methods,
            k: payload.k as usize,
            include_value: payload.include_value.unwrap_or(true),
        };
        let mut prepared = engine.prepare(&params, true).await?;

        // Registered before the snapshot and unseeded: notifier passes skip it
        // until it is seeded below, and a skipped pass is made up for by one
        // more (`TG-LIVE-002`).
        let mut sub = HybridSearchSubscription::new(
            payload.subscription_id.clone(),
            connection_id,
            payload.map_name.clone(),
            payload.query_text.clone(),
            methods.clone(),
            params.k,
            prepared.embedded.take().or_else(|| query_vector.clone()),
            payload.predicate.clone(),
            params.include_value,
            payload.min_score,
        );
        sub.seed = AtomicU8::new(UNSEEDED);
        let sub = self.hybrid_registry.register(sub);
        guard.registered = Some(Arc::clone(&sub));

        // The fullText leg reads an index that holds every write skipped
        // before the registration. An empty query reads no index.
        if sub.methods.contains(&SearchMethod::FullText) && !sub.query_text.is_empty() {
            let covered_since = self.hybrid_registry.covered_since(
                &payload.map_name,
                &self.shared.generation(&payload.map_name),
            );
            self.populations
                .ensure(&payload.map_name, covered_since)
                .await
                .map_err(HybridSearchError::Store)?;
        }

        // An index can be made again while the provider is asked. From the registration on
        // a pass follows each write, so the one that is there now misses none.
        let index_registry = self.index_registry(&payload.map_name);
        let params = HybridSearchParams {
            index_registry: &index_registry,
            query_vector: sub.query_vector.as_deref(),
            ..params
        };
        prepared.index = engine.check(&params, true)?;
        let mut results = engine.search_prepared(params, prepared).await?;
        if let Some(min_score) = payload.min_score {
            results.retain(|r| r.score >= min_score);
        }

        #[cfg(test)]
        self.subscribe_hold.pass(&payload.subscription_id).await;
        for r in &results {
            note(&sub, r);
        }
        let queued = self
            .connection_registry
            .get(connection_id)
            .is_some_and(|handle| {
                let results = wire_entries(results.clone());
                let frame = encode_answer(&sub, results, elapsed_ms(start), None);
                // Counted, but queued however many bytes wait: it would wait there all the
                // same if it were returned, and an answer of a pass could pass it.
                frame.is_ok_and(|frame| handle.try_send(self.counted(connection_id, frame)))
            });
        // AcqRel: the seeding above happens-before a pass that reads SEEDED.
        if sub.seed.swap(SEEDED, Ordering::AcqRel) == MISSED {
            // A pass skipped the subscription, so a write it would have
            // delivered may be missing: one more pass reconciles it. Unseeded,
            // no pass looked at it, and every later pass evaluates it.
            self.shared.mark_dirty(&payload.map_name);
        }
        #[cfg(test)]
        self.seeded_hold.pass(&payload.subscription_id).await;
        guard.disarm();
        Ok((!queued).then_some(results))
    }

    /// Handle a hybrid search unsubscribe request.
    fn handle_hybrid_search_unsubscribe(
        &self,
        ctx: &OperationContext,
        payload: &HybridSearchUnsubPayload,
    ) -> OperationResponse {
        handle_unsubscribe(
            &self.hybrid_registry,
            ctx.connection_id,
            &payload.subscription_id,
        )
    }

    /// Re-evaluate all hybrid subscriptions for a map on data mutation.
    ///
    /// Compares new results against cached results and emits ENTER/UPDATE/LEAVE
    /// deltas to each subscriber's connection. Called by the hybrid notifier task
    /// spawned in `spawn_hybrid_notifier`.
    ///
    /// A map without an index registry is searched with an empty one, and no pass asks
    /// the embedding provider: a subscription keeps the vector of its text
    /// (`TG-SRCH-002`).
    ///
    /// The `exact` legs of all the map's subscriptions share one store scan, and all of
    /// them the records they read and the ranking of a text (`TG-SRCH-002` (g)). The
    /// `fullText` legs read the current index and never start or join a population.
    ///
    /// The scan and the evaluation of each subscription end on their own,
    /// also by a panic (`TG-SRCH-003`): a subscription whose part fails or takes
    /// too long keeps its rows and gets no delta in this pass (the next write marks
    /// the map dirty again), and the others are served. Its client is told once. The
    /// first evaluation that succeeds again sends its deltas, which take the rows
    /// that left out of any client's list, and then the whole answer, which ends the
    /// error also where no row changed.
    pub async fn notify_hybrid_subscriptions_for_map(&self, map_name: &str) {
        // An unseeded subscription is skipped and marked as missed; its
        // subscribe handler starts one more pass after seeding it
        // (`TG-LIVE-002`).
        let mut subs: Vec<Arc<HybridSearchSubscription>> = self
            .hybrid_registry
            .get_subscriptions_for_map(map_name)
            .into_iter()
            .filter(|sub| {
                matches!(
                    sub.seed.compare_exchange(
                        UNSEEDED,
                        MISSED,
                        Ordering::AcqRel,
                        Ordering::Acquire
                    ),
                    Err(SEEDED)
                )
            })
            .collect();
        if subs.is_empty() {
            return;
        }

        let Some(engine_ref) = self.hybrid_engine.get() else {
            return;
        };
        let engine = Arc::clone(engine_ref);

        let registry = self.index_registry(map_name);
        // Those with one text follow each other, so only the rankings of one are held.
        subs.sort_by(|a, b| a.query_text.cmp(&b.query_text));
        let mut shared = engine.shared(subs.len());
        let mut scanned = VecDeque::new();
        for (at, sub) in subs.iter().enumerate() {
            let start = std::time::Instant::now();
            let exact = if exact_condition(sub).is_some() {
                if scanned.is_empty() {
                    scanned = self.exact_lists(&engine, map_name, &subs[at..]).await;
                }
                scanned.pop_front().transpose()
            } else {
                Ok(None)
            };
            let outcome = match exact {
                Ok(exact) => {
                    let evaluation = tokio::time::timeout(
                        MAX_EVALUATION_TIME,
                        self.evaluate_hybrid_subscription(
                            &engine,
                            &registry,
                            sub,
                            exact,
                            &mut shared,
                        ),
                    );
                    attempt(async { evaluation.await.unwrap_or(Err(HybridSearchError::TooSlow)) })
                        .await
                }
                Err(error) => Err(error),
            };
            if let Err(error) = outcome {
                // The id of one that was left or replaced may be that of another search.
                if self.hybrid_registry.is_registered(sub)
                    && !sub.failing.swap(true, Ordering::Relaxed)
                {
                    self.send_answer(sub, vec![], elapsed_ms(start), Some(NOT_UP_TO_DATE));
                    tracing::error!(
                        map = ?map_name,
                        ?error,
                        "a live hybrid search could not be brought up to date; it keeps its \
                         rows, and this is not logged again until it can"
                    );
                }
            }
            tokio::task::yield_now().await;
        }
    }

    /// The matches of the `exact` subscriptions of `subs`, in their order, each with the
    /// compiled patterns of its predicate, or why it has none.
    ///
    /// They are those of one scan of the map, which serves all of them, or the first
    /// ones where the patterns are large: the pass asks again once it has served these,
    /// so no more patterns are held than those of one scan.
    async fn exact_lists(
        &self,
        engine: &HybridSearchEngine,
        map_name: &str,
        subs: &[Arc<HybridSearchSubscription>],
    ) -> VecDeque<Result<(Vec<String>, QueryPatterns), String>> {
        let mut lists = VecDeque::new();
        let (mut scanned, mut conditions, mut bytes) = (Vec::new(), Vec::new(), 0);
        let budget = Arc::default();
        for predicate in subs.iter().filter_map(|sub| exact_condition(sub)) {
            let Some(patterns) = QueryPatterns::compile_with(predicate, &budget).await else {
                lists.push_back(Err(HybridSearchError::Pattern.to_string()));
                continue;
            };
            bytes += patterns.bytes();
            scanned.push(lists.len());
            conditions.push((predicate, patterns));
            lists.push_back(Err(HybridSearchError::TooSlow.to_string()));
            if bytes >= MAX_SCAN_PATTERN_BYTES {
                break;
            }
        }
        if scanned.is_empty() {
            return lists;
        }
        let scan = attempt(async {
            #[cfg(test)]
            self.panic_if_asked(map_name);
            engine
                .exact_matches(map_name, &conditions, MAX_SCAN_TIME)
                .await
        })
        .await;
        match scan {
            Ok(found) => {
                for ((at, list), (_, patterns)) in scanned.into_iter().zip(found).zip(conditions) {
                    // Else those of the others leave this one no room when it matches.
                    patterns.drop_caches();
                    if let Some(list) = list {
                        lists[at] = Ok((list, patterns));
                    }
                }
            }
            Err(error) => {
                for at in scanned {
                    lists[at] = Err(error.clone());
                }
            }
        }
        lists
    }

    /// Sends a live hybrid search an answer outside its subscribe, owed as its
    /// updates are (`TG-LIVE-003`). It is lost, too, if too many bytes of answers wait for
    /// the connection. One alone may have any size.
    fn send_answer(
        &self,
        sub: &Arc<HybridSearchSubscription>,
        results: Vec<HybridSearchResultEntry>,
        search_time_ms: u64,
        error: Option<&str>,
    ) {
        let connection = sub.connection_id;
        let Some(handle) = self.connection_registry.get(connection) else {
            return;
        };
        if handle.owed_closed() {
            return;
        }
        let frame = encode_answer(sub, results, search_time_ms, error);
        // Looked up after the encoding, which can take a while: a search that was left
        // meanwhile is owed nothing, and its loss would end the others of the connection.
        if !self.hybrid_registry.is_registered(sub) {
            return;
        }
        let waiting = (self.waiting_answers.get(&connection)).map_or(0, |bytes| *bytes);
        match frame {
            Ok(frame) if waiting == 0 || waiting + frame.len() <= MAX_WAITING_ANSWERS => {
                handle.try_send_owed(self.counted(connection, frame));
            }
            Ok(_) => {
                handle.owed_event_lost(OwedLoss::ChannelFull);
            }
            Err(loss) => {
                handle.owed_event_lost(loss);
            }
        }
    }

    /// The message of an encoded answer to a live hybrid search, which counts among those
    /// that wait for `connection`.
    fn counted(&self, connection: ConnectionId, frame: Vec<u8>) -> OutboundMessage {
        *self.waiting_answers.entry(connection).or_default() += frame.len();
        OutboundMessage::Shared(bytes::Bytes::from_owner(WaitingAnswer {
            frame,
            connection,
            waiting: Arc::clone(&self.waiting_answers),
        }))
    }

    #[cfg(test)]
    fn panic_if_asked(&self, at: &str) {
        assert!(!self.panic_at.lock().contains(at), "injected");
    }

    /// Evaluates one hybrid subscription in a notifier pass and sends the rows that
    /// changed since its last evaluation (`TG-SRCH-002` (g)). `exact` is what
    /// [`exact_lists`](Self::exact_lists) gave for it. Nothing is awaited once the first
    /// change is sent, so a time limit cannot cut between two.
    ///
    /// # Errors
    ///
    /// The search failed; nothing was sent.
    async fn evaluate_hybrid_subscription(
        &self,
        engine: &HybridSearchEngine,
        registry: &IndexRegistry,
        sub: &Arc<HybridSearchSubscription>,
        exact: Option<(Vec<String>, QueryPatterns)>,
        shared: &mut Shared,
    ) -> Result<(), HybridSearchError> {
        let start = std::time::Instant::now();
        #[cfg(test)]
        self.panic_if_asked(&sub.subscription_id);
        #[cfg(test)]
        self.subscribe_hold.pass(&sub.subscription_id).await;
        let params = HybridSearchParams {
            map_name: &sub.map_name,
            index_registry: registry,
            query_text: &sub.query_text,
            query_vector: sub.query_vector.as_deref(),
            predicate: sub.predicate.as_ref(),
            methods: &sub.methods,
            k: sub.k,
            include_value: sub.include_value,
        };
        let index = engine.check(&params, true)?;
        let (exact, patterns) = match (exact, params.predicate) {
            (Some((exact, patterns)), _) => (Some(exact), Some(patterns)),
            (None, Some(predicate)) => {
                let patterns = QueryPatterns::compile(predicate).await;
                (None, Some(patterns.ok_or(HybridSearchError::Pattern)?))
            }
            (None, None) => (None, None),
        };
        let condition: Option<Condition<'_>> = params.predicate.zip(patterns);
        let mut results = engine
            .search_parts(params, condition.as_ref(), exact, index.as_ref(), shared)
            .await?;
        if let Some(min_score) = sub.min_score {
            results.retain(|r| r.score >= min_score);
        }
        if !self.hybrid_registry.is_registered(sub) {
            // Its id may be that of another search by now, whose client would take these
            // rows for its own.
            return Ok(());
        }

        let keys: HashSet<&str> = results.iter().map(|r| r.key.as_str()).collect();
        let left: Vec<String> = (sub.current_results.iter())
            .filter(|row| !keys.contains(row.key().as_str()))
            .map(|row| row.key().clone())
            .collect();
        let changed: Vec<(&HybridSearchResult, ChangeEventType)> = (results.iter())
            .filter_map(|result| match sub.current_results.get(&result.key) {
                None => Some((result, ChangeEventType::ENTER)),
                Some(row) => ((row.score, &row.method_scores, &row.value)
                    != (result.score, &result.method_scores, &result.value))
                    .then_some((result, ChangeEventType::UPDATE)),
            })
            .collect();
        let many = left.len() + changed.len() > MAX_SINGLE_CHANGES;

        // A row is noted only once it is sent, so a panic between the two sends it again.
        for key in left {
            self.send_update(sub, &key, None, ChangeEventType::LEAVE);
            sub.current_results.remove(&key);
        }
        if !many {
            for (result, change) in &changed {
                self.send_update(sub, &result.key, Some(result), change.clone());
                note(sub, result);
            }
        }
        // An error ends with an answer of all rows, also where none changed.
        if sub.failing.swap(false, Ordering::Relaxed) || many {
            self.send_answer(sub, wire_entries(results.clone()), elapsed_ms(start), None);
        }
        if many {
            for (result, _) in changed {
                note(sub, result);
            }
        }
        Ok(())
    }

    /// Sends a live hybrid search the change of one row, `None` for one that left.
    fn send_update(
        &self,
        sub: &HybridSearchSubscription,
        key: &str,
        row: Option<&HybridSearchResult>,
        change_type: ChangeEventType,
    ) {
        let update = Message::HybridSearchUpdate {
            payload: HybridSearchUpdatePayload {
                subscription_id: sub.subscription_id.clone(),
                key: key.to_string(),
                score: row.map_or(0.0, |row| row.score),
                method_scores: row
                    .map(|row| wire_scores(&row.method_scores))
                    .unwrap_or_default(),
                value: row.and_then(|row| row.value.clone()),
                change_type,
            },
        };
        send_to_connection(
            &self.connection_registry,
            sub.connection_id,
            &sub.map_name,
            "hybrid_search_update",
            key,
            || rmp_serde::to_vec_named(&update),
        );
    }

    /// Returns a clone of the inner `Arc<SearchRegistry>`.
    ///
    /// Used by production wiring in `build_app()` so `AppState` can hold the
    /// text-search registry directly and release standing subscriptions at
    /// disconnect time without going through the service (avoids racing with
    /// service shutdown).
    #[must_use]
    pub fn search_registry_arc(&self) -> Arc<SearchRegistry> {
        Arc::clone(&self.registry)
    }

    /// Returns a clone of the inner `Arc<HybridSearchRegistry>`.
    ///
    /// Used by production wiring in `build_app()` so `AppState` can hold the
    /// hybrid-search registry directly and release standing subscriptions at
    /// disconnect time without going through the service (avoids racing with
    /// service shutdown).
    #[must_use]
    pub fn hybrid_search_registry_arc(&self) -> Arc<HybridSearchRegistry> {
        Arc::clone(&self.hybrid_registry)
    }
}

#[async_trait]
impl ManagedService for SearchService {
    fn name(&self) -> &'static str {
        service_names::SEARCH
    }

    async fn init(&self, _ctx: &ServiceContext) -> anyhow::Result<()> {
        Ok(())
    }

    async fn reset(&self) -> anyhow::Result<()> {
        // Clear all indexes, subscriptions, and population flags.
        self.indexes.write().clear();
        self.registry.clear();
        self.hybrid_registry.clear();
        self.needs_population.clear();
        self.populations.states.lock().clear();
        self.shared.replay.lock().clear();
        Ok(())
    }

    async fn shutdown(&self, _terminate: bool) -> anyhow::Result<()> {
        // Signal all registered observer background tasks to drain pending
        // events and exit. Indexes are in-memory only — no persistent flush.
        let has_signals = {
            let signals = self.observer_shutdown_signals.read();
            for signal in signals.iter() {
                let _ = signal.send(true);
            }
            !signals.is_empty()
        }; // guard dropped before await
           // Brief yield to allow background tasks to drain.
        if has_signals {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }
}

impl Service<Operation> for Arc<SearchService> {
    type Response = OperationResponse;
    type Error = OperationError;
    type Future = Pin<Box<dyn Future<Output = Result<OperationResponse, OperationError>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, op: Operation) -> Self::Future {
        let svc = Arc::clone(self);
        let service_name = op.ctx().service_name;
        let call_id = op.ctx().call_id;
        let caller_origin = format!("{:?}", op.ctx().caller_origin);

        let span = tracing::info_span!(
            "domain_op",
            service = service_name,
            call_id = call_id,
            caller_origin = %caller_origin,
        );

        Box::pin(
            async move {
                match op {
                    Operation::HybridSearch { ref payload, .. } => {
                        let start = std::time::Instant::now();
                        let found = svc.handle_hybrid_search(payload).await;
                        let (id, map) = (&payload.request_id, &payload.map_name);
                        Ok(hybrid_answer(id, map, start, found))
                    }
                    Operation::HybridSearchSubscribe {
                        ref ctx,
                        ref payload,
                    } => {
                        let connection_id = ctx.connection_id.ok_or_else(|| {
                            OperationError::Internal(anyhow::anyhow!(
                                "HybridSearchSubscribe requires connection_id in OperationContext"
                            ))
                        })?;
                        let start = std::time::Instant::now();
                        let found = svc.handle_hybrid_search_subscribe(connection_id, payload);
                        let Some(found) = found.await.transpose() else {
                            return Ok(OperationResponse::Empty);
                        };
                        let (id, map) = (&payload.subscription_id, &payload.map_name);
                        Ok(hybrid_answer(id, map, start, found))
                    }
                    Operation::HybridSearchUnsubscribe {
                        ref ctx,
                        ref payload,
                    } => Ok(svc.handle_hybrid_search_unsubscribe(ctx, payload)),
                    _ => svc.handle(op).await,
                }
            }
            .instrument(span),
        )
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use parking_lot::RwLock;
    use topgun_core::hlc::Timestamp;
    use topgun_core::messages::search::{
        SearchOptions, SearchPayload, SearchSubPayload, SearchUnsubPayload,
    };
    use tower::ServiceExt;

    use super::*;
    use crate::network::connection::ConnectionRegistry;
    use crate::service::operation::{service_names, Operation, OperationContext, OperationError};
    use crate::storage::datastores::NullDataStore;
    use crate::storage::impls::StorageConfig;
    use crate::storage::RecordStoreFactory;

    fn make_rmpv_map(pairs: &[(&str, &str)]) -> rmpv::Value {
        rmpv::Value::Map(
            pairs
                .iter()
                .map(|(k, v)| {
                    (
                        rmpv::Value::String((*k).into()),
                        rmpv::Value::String((*v).into()),
                    )
                })
                .collect(),
        )
    }

    /// Writes one record's text to `idx`, as a batch does.
    fn put(idx: &TantivyMapIndex, key: &str, value: &rmpv::Value) {
        idx.write(true, [(key, Some(extract_all_text(value)))])
            .unwrap();
    }

    fn make_op_gc(service_name: &'static str) -> Operation {
        let ctx = OperationContext::new(
            1,
            service_name,
            Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
        Operation::GarbageCollect { ctx }
    }

    fn make_factory() -> Arc<RecordStoreFactory> {
        Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ))
    }

    fn make_service() -> Arc<SearchService> {
        let reg = Arc::new(SearchRegistry::new());
        let hybrid_reg = Arc::new(HybridSearchRegistry::new());
        let indexes = Arc::new(RwLock::new(HashMap::new()));
        let conn_reg = Arc::new(ConnectionRegistry::new());
        let store_factory = make_factory();
        let needs_population = Arc::new(DashMap::new());
        let index_factory = Arc::new(crate::service::domain::index::IndexObserverFactory::new());
        Arc::new(SearchService::new(
            reg,
            hybrid_reg,
            indexes,
            store_factory,
            conn_reg,
            needs_population,
            index_factory,
        ))
    }

    fn make_service_with_engine() -> Arc<SearchService> {
        let svc = make_service();
        let engine = HybridSearchEngine::new(Arc::clone(&svc), make_factory(), None);
        svc.set_hybrid_engine(Arc::new(engine));
        svc
    }

    fn make_search_op(map_name: &str, query: &str) -> Operation {
        let mut ctx = OperationContext::new(
            42,
            service_names::SEARCH,
            Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
        ctx.connection_id = Some(ConnectionId(1));
        Operation::Search {
            ctx,
            payload: SearchPayload {
                request_id: "req-1".to_string(),
                map_name: map_name.to_string(),
                query: query.to_string(),
                options: None,
            },
        }
    }

    fn make_subscribe_op(map_name: &str, query: &str) -> Operation {
        let mut ctx = OperationContext::new(
            43,
            service_names::SEARCH,
            Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
        ctx.connection_id = Some(ConnectionId(1));
        Operation::SearchSubscribe {
            ctx,
            payload: SearchSubPayload {
                subscription_id: "sub-1".to_string(),
                map_name: map_name.to_string(),
                query: query.to_string(),
                options: None,
            },
        }
    }

    fn make_unsubscribe_op(connection: ConnectionId, subscription_id: &str) -> Operation {
        let mut ctx = OperationContext::new(
            44,
            service_names::SEARCH,
            Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
        ctx.connection_id = Some(connection);
        Operation::SearchUnsubscribe {
            ctx,
            payload: SearchUnsubPayload {
                subscription_id: subscription_id.to_string(),
            },
        }
    }

    // --- TantivyMapIndex tests ---

    #[test]
    fn tantivy_index_new_creates_empty_index() {
        let idx = TantivyMapIndex::new().unwrap();
        assert_eq!(idx.doc_count(), 0);
    }

    #[test]
    fn tantivy_index_document_adds_and_makes_searchable() {
        let idx = TantivyMapIndex::new().unwrap();
        let doc = make_rmpv_map(&[("title", "hello world"), ("body", "foo bar")]);
        put(&idx, "key-1", &doc);

        let opts = SearchOptions::default();
        let results = idx.search("hello", &opts);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "key-1");
    }

    #[test]
    fn tantivy_index_update_replaces_document() {
        let idx = TantivyMapIndex::new().unwrap();
        let doc1 = make_rmpv_map(&[("text", "alpha beta")]);
        let doc2 = make_rmpv_map(&[("text", "gamma delta")]);
        put(&idx, "key-1", &doc1);
        put(&idx, "key-1", &doc2);

        // Should not find original content.
        let opts = SearchOptions::default();
        let results_alpha = idx.search("alpha", &opts);
        assert!(results_alpha.is_empty(), "old content should be replaced");

        // Should find updated content.
        let results_gamma = idx.search("gamma", &opts);
        assert_eq!(results_gamma.len(), 1);
        assert_eq!(results_gamma[0].key, "key-1");
    }

    #[test]
    fn tantivy_index_remove_document() {
        let idx = TantivyMapIndex::new().unwrap();
        let doc = make_rmpv_map(&[("text", "remove me")]);
        put(&idx, "key-1", &doc);
        assert_eq!(idx.doc_count(), 1);

        idx.write::<&str>(true, [("key-1", None)]).unwrap();
        assert_eq!(idx.doc_count(), 0);

        let opts = SearchOptions::default();
        let results = idx.search("remove", &opts);
        assert!(results.is_empty());
    }

    #[test]
    fn tantivy_index_clear() {
        let idx = TantivyMapIndex::new().unwrap();
        for i in 0..5 {
            let doc = make_rmpv_map(&[("text", &format!("document {i}"))]);
            put(&idx, &format!("key-{i}"), &doc);
        }
        assert_eq!(idx.doc_count(), 5);

        let written = Arc::new(WrittenValue::of(&RecordValue::OrTombstones {
            tags: Vec::new(),
        }));
        let after = [(
            3,
            IndexOp::Index {
                key: "after".to_string(),
                written,
            },
        )];
        assert!(write_to_index(Some(&idx), None, &after).unwrap().is_none());
        assert_eq!(idx.doc_count(), 6);
        let cleared = write_to_index(Some(&idx), Some(2), &after).unwrap();
        assert_eq!(cleared.expect("another index").doc_count(), 1);

        let log = ReplayLog {
            population_id: 0,
            start_generation: 0,
            cleared: true,
            ops: HashMap::new(),
        };
        assert_eq!(
            replay_onto(Some(idx), Some(log), true).unwrap().doc_count(),
            0
        );
    }

    #[test]
    fn tantivy_index_search_respects_limit() {
        let idx = TantivyMapIndex::new().unwrap();
        for i in 0..10 {
            let doc = make_rmpv_map(&[("text", "common word here")]);
            put(&idx, &format!("key-{i}"), &doc);
        }

        let opts = SearchOptions {
            limit: Some(3),
            ..Default::default()
        };
        let results = idx.search("common", &opts);
        assert!(results.len() <= 3);
    }

    #[test]
    fn tantivy_index_search_with_limit_zero_is_empty() {
        let idx = TantivyMapIndex::new().unwrap();
        put(&idx, "k", &make_rmpv_map(&[("text", "needle")]));
        let limit = |limit| SearchOptions {
            limit: Some(limit),
            ..SearchOptions::default()
        };
        assert!(idx.search("needle", &limit(0)).is_empty());
        assert_eq!(idx.search("needle", &limit(u32::MAX)).len(), 1);
    }

    #[test]
    fn tantivy_index_score_single_document_returns_none_for_no_match() {
        let idx = TantivyMapIndex::new().unwrap();
        let doc = make_rmpv_map(&[("text", "something unrelated")]);
        put(&idx, "key-1", &doc);

        let result = idx.score_single_document("key-1", "totally different query zzz");
        assert!(result.is_none());
    }

    #[test]
    fn tantivy_index_score_single_document_finds_match() {
        let idx = TantivyMapIndex::new().unwrap();
        let doc = make_rmpv_map(&[("text", "tantivy search engine")]);
        put(&idx, "key-1", &doc);

        let result = idx.score_single_document("key-1", "tantivy");
        assert!(result.is_some());
        let scored = result.unwrap();
        assert_eq!(scored.key, "key-1");
        assert!(scored.score > 0.0);
    }

    /// TG-SRCH-003 (a): what a text finds, by ranking and by scoring each
    /// document alone, and the terms it reports.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn a_search_text_is_read_as_documented_or_as_its_words() {
        // A text, the keys it finds, its words when it is searched as words.
        type Case<'a> = (String, &'a [&'a str], Option<&'a [&'a str]>);
        const DOCS: [(&str, &str); 9] = [
            ("ml", "machine learning"),
            ("mz", "machine zebra"),
            ("lz", "learning zebra"),
            ("node", "a node.js server"),
            ("js", "js node"),
            ("greek", "ΟΔΟΣ ΑΘΗΝΑ"),
            ("turkish", "İSTANBUL Belediyesi"),
            ("chinese", "机器学习 入门"),
            ("mail", "mail the team an e"),
        ];
        let idx = TantivyMapIndex::new().unwrap();
        idx.write(true, DOCS.map(|(key, text)| (key, Some(text.to_string()))))
            .unwrap();
        let numbered: Vec<String> = (0..64).map(|i| format!("w{i}")).collect();
        let cases: Vec<Case> = [
            // As its words.
            ("machine's", &["ml", "mz"][..], Some(&["machine", "s"][..])),
            ("machine’s", &["ml", "mz"], Some(&["machine", "s"])),
            (
                "machine \"learn",
                &["ml", "mz"],
                Some(&["machine", "learn"]),
            ),
            ("machine (", &["ml", "mz"], Some(&["machine"])),
            ("title:machine", &["ml", "mz"], Some(&["title", "machine"])),
            ("http://machine", &["ml", "mz"], Some(&["http", "machine"])),
            (
                "machine NOT learning",
                &["lz", "ml", "mz"],
                Some(&["machine", "not", "learning"]),
            ),
            // A phrase with a distance would find `ml` alone.
            (
                "\"learning machine\"~9",
                &["lz", "ml", "mz"],
                Some(&["learning", "machine", "9"]),
            ),
            ("(machine) Machine", &["ml", "mz"], Some(&["machine"])),
            ("ΟΔΟΣ (", &["greek"], Some(&["οδοσ"])),
            ("İSTANBUL (", &["turkish"], Some(&["i̇stanbul"])),
            ("机器学习 (", &["chinese"], Some(&["机器学习"])),
            // As documented.
            ("machine learning", &["lz", "ml", "mz"], None),
            ("\"machine learning\"", &["ml"], None),
            ("machine -learning", &["mz"], None),
            ("machine AND zebra", &["mz"], None),
            ("machine OR zebra", &["lz", "ml", "mz"], None),
            ("node.js", &["node"], None),
            // The parser cannot read these, so a sign loses its meaning.
            ("-zebra -", &["lz", "mz"], Some(&["zebra"])),
            (
                "machine - learning -zebra",
                &["lz", "ml", "mz"],
                Some(&["machine", "learning", "zebra"]),
            ),
            ("--zebra", &["lz", "mz"], Some(&["zebra"])),
            ("machine AND", &["ml", "mz"], Some(&["machine", "and"])),
            ("OR machine", &["ml", "mz"], Some(&["or", "machine"])),
            (
                "team IN mail -machine",
                &["mail", "ml", "mz"],
                Some(&["team", "in", "mail", "machine"]),
            ),
            (
                "machine AND\nzebra",
                &["lz", "ml", "mz"],
                Some(&["machine", "and", "zebra"]),
            ),
            // Nothing.
            ("-machine", &[], None),
            ("-e-mail", &[], None),
            ("-machine -learning", &[], None),
            ("\"", &[], None),
            ("()", &[], None),
            ("", &[], None),
        ]
        .into_iter()
        .map(|(text, keys, words)| (text.to_owned(), keys, words))
        .chain([
            // 16 words keep the meaning of a sign, 17 lose it; a word that is
            // repeated is searched once; 64 different ones are searched.
            (
                format!("{}-learning", "machine ".repeat(15)),
                &["mz"][..],
                None,
            ),
            (
                format!("{}-learning", "machine ".repeat(16)),
                &["lz", "ml", "mz"],
                Some(&["machine", "learning"][..]),
            ),
            (
                format!("{}zebra", "machine ".repeat(64)),
                &["lz", "ml", "mz"],
                Some(&["machine", "zebra"]),
            ),
            (
                format!("{} zebra", numbered[1..].join(" ")),
                &["lz", "mz"],
                None,
            ),
            (format!("{} zebra", numbered.join(" ")), &[], None),
        ])
        .collect();
        for (text, keys, words) in cases {
            let mut found = idx.search(&text, &SearchOptions::default());
            found.sort_by(|a, b| a.key.cmp(&b.key));
            let found_keys: Vec<&str> = found.iter().map(|doc| doc.key.as_str()).collect();
            assert_eq!(found_keys, keys, "{text:?}");
            for (key, _) in DOCS {
                let scored = idx.score_single_document(key, &text);
                assert_eq!(scored.is_some(), keys.contains(&key), "{key} for {text:?}");
                found.extend(scored);
            }
            if let Some(words) = words {
                for doc in found {
                    assert_eq!(doc.matched_terms, words, "{text:?}");
                }
            }
        }
    }

    /// TG-SRCH-003 (a): the longest any text of 4,096 bytes takes, by ranking
    /// and by scoring one long document, on 200,021 records. For a release build:
    /// `cargo test --release -p topgun-server --lib -- --ignored every_search_text_takes`
    #[test]
    #[ignore = "a time limit of a release build"]
    fn every_search_text_takes_less_than_a_second() {
        const LIMIT: Duration = Duration::from_secs(1);
        const MAX_TEXT: usize = 4_096;
        #[rustfmt::skip]
        const PARTS: [&str; 40] = [
            "a", "a ", "b ", "w1 ", "c1 ", "c2", "\"", "'", "(", ")", "[", "]", "{", "}", ":", "*",
            "^", "~", "\\", "+", "-", " ", " AND ", " OR ", "NOT ", " TO ", "IN [", "_key:",
            "_all_text:", "<", ">=", "1", ".", "/", "a.a ", "\"a a\" ", "\t", "é", "!", "`",
        ];
        let idx = TantivyMapIndex::new().unwrap();
        let common: Vec<String> = (0..64).map(|i| format!("c{i}")).collect();
        let short = (0..100_000).map(|i| (format!("s{i}"), format!("a b w{}", i % 1_000)));
        let of_common = (0..100_000).map(|i| (format!("c{i}"), common.join(" ")));
        let big = (0..20).map(|i| (format!("big{i}"), "a ".repeat(500_000)));
        let ab = [("ab".to_string(), "a b ".repeat(250_000))];
        let docs = short.chain(of_common).chain(big).chain(ab);
        idx.write(false, docs.map(|(key, text)| (key, Some(text))))
            .unwrap();

        let phrase = |words: usize| format!("\"{}\" ", "a ".repeat(words).trim_end());
        let fill = |part: &str| part.repeat(MAX_TEXT / part.len());
        let pairs: Vec<String> = common[..9]
            .windows(2)
            .map(|pair| format!("\"{} {}\"", pair[0], pair[1]))
            .collect();
        let mut texts = vec![
            ("a, 2,048 times", fill("a ")),
            ("a.a, 1,024 times", fill("a.a ")),
            ("a.a, 8 times", "a.a ".repeat(8)),
            ("phrases of 32 words", fill(&phrase(32))),
            ("phrases of 16 words", fill(&phrase(16))),
            ("a phrase of 32 words", phrase(32)),
            ("a phrase of 16 words", phrase(16)),
            ("two phrases of 8 words", phrase(8).repeat(2)),
            ("four phrases of four words", phrase(4).repeat(4)),
            (
                "a phrase of 16 different words",
                format!("\"{}\"", common[..16].join(" ")),
            ),
            ("8 phrases of two words", pairs.join(" ")),
            ("64 different words", common.join(" ")),
            ("16 words by AND", common[..16].join(" AND ")),
            ("a phrase with a distance", "\"a a a\"~9".to_owned()),
            (
                "a phrase of 16 words with a distance",
                format!("\"{}\"~4294967295", "a b ".repeat(8).trim_end()),
            ),
        ];
        let mut seed = 7_u64;
        let mut random = |below: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(seed >> 33).unwrap() % below
        };
        for i in 0..2_000 {
            let parts = 1 + random(if i % 10 == 0 { 2_000 } else { 40 });
            let mut text = String::new();
            for _ in 0..parts {
                let part = PARTS[random(PARTS.len())];
                if text.len() + part.len() <= MAX_TEXT {
                    text.push_str(part);
                }
            }
            texts.push(("generated", text));
        }
        let mut longest = (Duration::ZERO, String::new());
        for (name, text) in texts {
            let start = std::time::Instant::now();
            let _ = idx.search(&text, &SearchOptions::default());
            let ranked = start.elapsed();
            let start = std::time::Instant::now();
            let _ = idx.score_single_document("big3", &text);
            let scored = start.elapsed();
            let head: String = text.chars().take(60).collect();
            if name == "generated" {
                longest = longest.max((ranked.max(scored), head.clone()));
            } else {
                println!("{name}: ranked in {ranked:?}, one document scored in {scored:?}");
            }
            assert!(ranked < LIMIT, "{name}: ranked in {ranked:?}: {head:?}");
            assert!(scored < LIMIT, "{name}: scored in {scored:?}: {head:?}");
        }
        println!("the longest of the generated texts: {longest:?}");
    }

    // --- SearchRegistry tests ---

    #[test]
    fn search_registry_register_and_get_by_map() {
        let reg = SearchRegistry::new();
        let sub = SearchSubscription::new(
            "sub-1".to_string(),
            ConnectionId(42),
            "my-map".to_string(),
            "hello".to_string(),
            SearchOptions::default(),
        );
        reg.register(sub);

        let subs = reg.get_subscriptions_for_map("my-map");
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].subscription_id, "sub-1");
    }

    #[test]
    fn search_registry_unregister_removes_subscription() {
        let reg = SearchRegistry::new();
        let sub = SearchSubscription::new(
            "sub-1".to_string(),
            ConnectionId(42),
            "my-map".to_string(),
            "hello".to_string(),
            SearchOptions::default(),
        );
        reg.register(sub);
        assert_eq!(reg.get_subscriptions_for_map("my-map").len(), 1);

        assert!(reg.unregister(ConnectionId(7), "sub-1").is_none());
        let removed = reg.unregister(ConnectionId(42), "sub-1");
        assert!(removed.is_some());
        assert!(reg.get_subscriptions_for_map("my-map").is_empty());
    }

    #[test]
    fn search_registry_unregister_by_connection() {
        let reg = SearchRegistry::new();
        for i in 0..3u64 {
            let sub = SearchSubscription::new(
                format!("sub-{i}"),
                if i < 2 {
                    ConnectionId(10)
                } else {
                    ConnectionId(20)
                },
                "my-map".to_string(),
                "hello".to_string(),
                SearchOptions::default(),
            );
            reg.register(sub);
        }

        let removed = reg.unregister_by_connection(ConnectionId(10));
        assert_eq!(removed.len(), 2);
        // Only subscription from connection 20 remains.
        assert_eq!(reg.get_subscriptions_for_map("my-map").len(), 1);
    }

    #[test]
    fn search_registry_get_subscriptions_for_map_filters_correctly() {
        let reg = SearchRegistry::new();
        let sub_a = SearchSubscription::new(
            "a".to_string(),
            ConnectionId(1),
            "map-a".to_string(),
            "q".to_string(),
            SearchOptions::default(),
        );
        let sub_b = SearchSubscription::new(
            "b".to_string(),
            ConnectionId(2),
            "map-b".to_string(),
            "q".to_string(),
            SearchOptions::default(),
        );
        reg.register(sub_a);
        reg.register(sub_b);

        assert_eq!(reg.get_subscriptions_for_map("map-a").len(), 1);
        assert_eq!(reg.get_subscriptions_for_map("map-b").len(), 1);
        assert!(reg.get_subscriptions_for_map("map-c").is_empty());
    }

    // --- SearchService tests ---

    #[tokio::test]
    async fn search_service_returns_message_for_search_op() {
        let svc = make_service();
        let op = make_search_op("my-map", "hello");
        let resp = svc.oneshot(op).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Message(ref msg) if matches!(**msg, Message::SearchResp { .. })),
            "expected OperationResponse::Message(SearchResp), got {resp:?}"
        );
    }

    #[tokio::test]
    async fn search_service_returns_message_for_subscribe_op() {
        let svc = make_service();
        let op = make_subscribe_op("my-map", "hello");
        let resp = svc.oneshot(op).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Message(ref msg) if matches!(**msg, Message::SearchResp { .. })),
            "expected OperationResponse::Message(SearchResp), got {resp:?}"
        );
    }

    #[tokio::test]
    async fn search_service_subscribe_registers_subscription() {
        let reg = Arc::new(SearchRegistry::new());
        let hybrid_reg = Arc::new(HybridSearchRegistry::new());
        let indexes = Arc::new(RwLock::new(HashMap::new()));
        let conn_reg = Arc::new(ConnectionRegistry::new());
        let store_factory = make_factory();
        let needs_population = Arc::new(DashMap::new());
        let index_factory = Arc::new(crate::service::domain::index::IndexObserverFactory::new());
        let svc = Arc::new(SearchService::new(
            Arc::clone(&reg),
            hybrid_reg,
            indexes,
            store_factory,
            conn_reg,
            needs_population,
            index_factory,
        ));

        let op = make_subscribe_op("my-map", "hello");
        svc.clone().oneshot(op).await.unwrap();

        let subs = reg.get_subscriptions_for_map("my-map");
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].subscription_id, "sub-1");
    }

    #[tokio::test]
    async fn search_service_unsubscribe_removes_subscription() {
        let reg = Arc::new(SearchRegistry::new());
        let hybrid_reg = Arc::new(HybridSearchRegistry::new());
        let indexes = Arc::new(RwLock::new(HashMap::new()));
        let conn_reg = Arc::new(ConnectionRegistry::new());
        let store_factory = make_factory();
        let needs_population = Arc::new(DashMap::new());
        let index_factory = Arc::new(crate::service::domain::index::IndexObserverFactory::new());
        let svc = Arc::new(SearchService::new(
            Arc::clone(&reg),
            hybrid_reg,
            indexes,
            store_factory,
            conn_reg,
            needs_population,
            index_factory,
        ));

        svc.clone()
            .oneshot(make_subscribe_op("my-map", "hello"))
            .await
            .unwrap();
        assert_eq!(reg.get_subscriptions_for_map("my-map").len(), 1);

        let resp = svc
            .clone()
            .oneshot(make_unsubscribe_op(ConnectionId(1), "sub-1"))
            .await
            .unwrap();
        assert!(reg.get_subscriptions_for_map("my-map").is_empty());
        // An unsubscribe is not an op batch: an acknowledgement of it would name
        // no operation the client sent, so it must produce no frame.
        assert!(
            matches!(resp, OperationResponse::Empty),
            "an unsubscribe must be answered with no frame, got {resp:?}"
        );
    }

    #[tokio::test]
    async fn search_service_returns_wrong_service_for_non_search_ops() {
        let svc = make_service();
        let err = svc
            .oneshot(make_op_gc(service_names::SEARCH))
            .await
            .unwrap_err();
        assert!(matches!(err, OperationError::WrongService));
    }

    #[tokio::test]
    async fn search_service_name_is_search() {
        let svc = make_service();
        assert_eq!(svc.name(), "search");
    }

    #[tokio::test]
    async fn search_service_creates_index_lazily_on_first_search() {
        let indexes = Arc::new(RwLock::new(HashMap::<String, TantivyMapIndex>::new()));
        let reg = Arc::new(SearchRegistry::new());
        let hybrid_reg = Arc::new(HybridSearchRegistry::new());
        let conn_reg = Arc::new(ConnectionRegistry::new());
        let store_factory = make_factory();
        store_factory
            .get_or_create("lazy-map", topgun_core::hash_to_partition("k"))
            .put(
                &crate::storage::key_writer::KeyWriteToken::for_test("lazy-map", "k"),
                "k",
                RecordValue::Lww {
                    value: topgun_core::types::Value::String("hello".to_string()),
                    timestamp: Timestamp {
                        millis: 1_000,
                        counter: 0,
                        node_id: "test".to_string(),
                    },
                    ttl_ms: None,
                },
                crate::storage::record_store::CallerProvenance::Client,
            )
            .await
            .unwrap();
        let needs_population = Arc::new(DashMap::new());
        let index_factory = Arc::new(crate::service::domain::index::IndexObserverFactory::new());
        let svc = Arc::new(SearchService::new(
            reg,
            hybrid_reg,
            Arc::clone(&indexes),
            store_factory,
            conn_reg,
            needs_population,
            index_factory,
        ));

        assert!(indexes.read().is_empty(), "no index before first search");
        svc.clone()
            .oneshot(make_search_op("lazy-map", "hello"))
            .await
            .unwrap();
        assert!(
            indexes.read().contains_key("lazy-map"),
            "index created after search"
        );
    }

    // --- Helper tests ---

    #[test]
    fn extract_all_text_collects_string_values() {
        let val = make_rmpv_map(&[("name", "Alice"), ("bio", "loves rust")]);
        let text = extract_all_text(&val);
        assert!(text.contains("Alice"));
        assert!(text.contains("loves rust"));
    }

    #[test]
    fn extract_all_text_skips_non_string_values() {
        let val = rmpv::Value::Map(vec![
            (
                rmpv::Value::String("name".into()),
                rmpv::Value::String("Bob".into()),
            ),
            (
                rmpv::Value::String("age".into()),
                rmpv::Value::Integer(30.into()),
            ),
            (
                rmpv::Value::String("active".into()),
                rmpv::Value::Boolean(true),
            ),
        ]);
        let text = extract_all_text(&val);
        assert!(text.contains("Bob"));
        assert!(!text.contains("30"));
    }

    #[test]
    fn extract_query_terms_splits_and_lowercases() {
        let terms = extract_query_terms("Hello World FOO");
        assert_eq!(terms, vec!["hello", "world", "foo"]);
    }

    // --- HybridSearchRegistry tests ---

    #[test]
    fn hybrid_registry_register_and_get_by_map() {
        let reg = HybridSearchRegistry::new();
        let sub = HybridSearchSubscription::new(
            "hsub-1".to_string(),
            ConnectionId(99),
            "my-map".to_string(),
            "hello".to_string(),
            vec![SearchMethod::FullText],
            10,
            None,
            None,
            true,
            None,
        );
        reg.register(sub);

        let subs = reg.get_subscriptions_for_map("my-map");
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].subscription_id, "hsub-1");
        assert!(reg.get_subscriptions_for_map("other-map").is_empty());
    }

    #[test]
    fn hybrid_registry_unregister_removes_subscription() {
        let reg = HybridSearchRegistry::new();
        let sub = HybridSearchSubscription::new(
            "hsub-1".to_string(),
            ConnectionId(99),
            "my-map".to_string(),
            "hello".to_string(),
            vec![SearchMethod::Exact],
            5,
            None,
            None,
            true,
            None,
        );
        reg.register(sub);
        assert_eq!(reg.get_subscriptions_for_map("my-map").len(), 1);

        let removed = reg.unregister(ConnectionId(99), "hsub-1");
        assert!(removed.is_some());
        assert!(reg.get_subscriptions_for_map("my-map").is_empty());

        // Second unregister of the same ID returns None.
        let removed2 = reg.unregister(ConnectionId(99), "hsub-1");
        assert!(removed2.is_none());
    }

    // --- Hybrid search handler tests ---

    fn make_hybrid_search_op(map_name: &str, query_text: &str) -> Operation {
        let mut ctx = OperationContext::new(
            50,
            service_names::SEARCH,
            topgun_core::hlc::Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
        ctx.connection_id = Some(ConnectionId(1));
        Operation::HybridSearch {
            ctx,
            payload: HybridSearchPayload {
                request_id: "req-h1".to_string(),
                map_name: map_name.to_string(),
                query_text: query_text.to_string(),
                methods: vec![WireSearchMethod::FullText],
                k: 5,
                query_vector: None,
                predicate: None,
                include_value: None,
                min_score: None,
            },
        }
    }

    fn make_hybrid_sub_op(map_name: &str, query_text: &str, sub_id: &str) -> Operation {
        let mut ctx = OperationContext::new(
            51,
            service_names::SEARCH,
            topgun_core::hlc::Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
        ctx.connection_id = Some(ConnectionId(1));
        Operation::HybridSearchSubscribe {
            ctx,
            payload: HybridSearchSubPayload {
                subscription_id: sub_id.to_string(),
                map_name: map_name.to_string(),
                query_text: query_text.to_string(),
                methods: vec![WireSearchMethod::FullText],
                k: 5,
                query_vector: None,
                predicate: None,
                include_value: None,
                min_score: None,
            },
        }
    }

    fn make_hybrid_unsub_op(connection: ConnectionId, sub_id: &str) -> Operation {
        let mut ctx = OperationContext::new(
            52,
            service_names::SEARCH,
            topgun_core::hlc::Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
        ctx.connection_id = Some(connection);
        Operation::HybridSearchUnsubscribe {
            ctx,
            payload: HybridSearchUnsubPayload {
                subscription_id: sub_id.to_string(),
            },
        }
    }

    #[tokio::test]
    async fn hybrid_search_without_engine_returns_error_resp() {
        // When hybrid_engine is not configured, handler returns HybridSearchResp with error.
        let svc = make_service();
        let op = make_hybrid_search_op("my-map", "hello");
        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::HybridSearchResp { payload } = *msg {
                    assert!(
                        payload.error.is_some(),
                        "expected error when engine not set"
                    );
                } else {
                    panic!("expected HybridSearchResp, got different message");
                }
            }
            other => panic!("expected OperationResponse::Message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn hybrid_search_subscribe_registers_subscription_returns_resp() {
        // Of a map without a record: registered, and answered with no rows.
        let svc = make_service_with_engine();
        let op = make_hybrid_sub_op("my-map", "hello", "sub-h1");
        let resp = svc.clone().oneshot(op).await.unwrap();

        // Expect HybridSearchResp (initial snapshot).
        match resp {
            OperationResponse::Message(msg) => {
                assert!(
                    matches!(*msg, Message::HybridSearchResp { .. }),
                    "expected HybridSearchResp initial snapshot"
                );
            }
            other => panic!("expected Message response, got {other:?}"),
        }

        // Subscription must be registered.
        let subs = svc.hybrid_registry.get_subscriptions_for_map("my-map");
        assert_eq!(subs.len(), 1, "subscription should be registered");
        assert_eq!(subs[0].subscription_id, "sub-h1");
    }

    #[tokio::test]
    async fn hybrid_search_unsubscribe_removes_subscription_and_answers_with_no_frame() {
        let svc = make_service_with_engine();

        // Subscribe first.
        svc.clone()
            .oneshot(make_hybrid_sub_op("my-map", "hello", "sub-h1"))
            .await
            .unwrap();
        assert_eq!(
            svc.hybrid_registry
                .get_subscriptions_for_map("my-map")
                .len(),
            1
        );

        // Unsubscribe.
        let resp = svc
            .clone()
            .oneshot(make_hybrid_unsub_op(ConnectionId(1), "sub-h1"))
            .await
            .unwrap();
        assert!(
            matches!(resp, OperationResponse::Empty),
            "a hybrid unsubscribe must be answered with no frame, got {resp:?}"
        );

        // Subscription removed.
        assert!(svc
            .hybrid_registry
            .get_subscriptions_for_map("my-map")
            .is_empty());
    }

    /// A search or hybrid-search subscription belongs to the connection that
    /// made it: another connection choosing the same id gets a subscription of
    /// its own, and an unsubscribe removes only the caller's.
    #[tokio::test]
    async fn search_subscriptions_are_owned_by_the_connection_that_made_them() {
        let svc = make_service_with_engine();
        let (a, b) = (ConnectionId(1), ConnectionId(2));
        let as_connection = |op: Operation, connection: ConnectionId| match op {
            Operation::SearchSubscribe { mut ctx, payload } => {
                ctx.connection_id = Some(connection);
                Operation::SearchSubscribe { ctx, payload }
            }
            Operation::HybridSearchSubscribe { mut ctx, payload } => {
                ctx.connection_id = Some(connection);
                Operation::HybridSearchSubscribe { ctx, payload }
            }
            other => panic!("unexpected op {other:?}"),
        };
        let owners = |svc: &SearchService| {
            let mut text: Vec<ConnectionId> = svc
                .registry
                .get_subscriptions_for_map("my-map")
                .iter()
                .map(|sub| sub.connection_id)
                .collect();
            let mut hybrid: Vec<ConnectionId> = svc
                .hybrid_registry
                .get_subscriptions_for_map("my-map")
                .iter()
                .map(|sub| sub.connection_id)
                .collect();
            text.sort_unstable_by_key(|c| c.0);
            hybrid.sort_unstable_by_key(|c| c.0);
            (text, hybrid)
        };

        for connection in [a, b] {
            svc.clone()
                .oneshot(as_connection(
                    make_subscribe_op("my-map", "hello"),
                    connection,
                ))
                .await
                .unwrap();
            svc.clone()
                .oneshot(as_connection(
                    make_hybrid_sub_op("my-map", "hello", "sub-h1"),
                    connection,
                ))
                .await
                .unwrap();
        }
        assert_eq!(owners(&svc), (vec![a, b], vec![a, b]));

        svc.clone()
            .oneshot(make_unsubscribe_op(b, "sub-1"))
            .await
            .unwrap();
        svc.clone()
            .oneshot(make_hybrid_unsub_op(b, "sub-h1"))
            .await
            .unwrap();
        assert_eq!(owners(&svc), (vec![a], vec![a]));

        // A second unsubscribe by B finds nothing of its own and leaves A's.
        svc.clone()
            .oneshot(make_unsubscribe_op(b, "sub-1"))
            .await
            .unwrap();
        svc.clone()
            .oneshot(make_hybrid_unsub_op(b, "sub-h1"))
            .await
            .unwrap();
        assert_eq!(owners(&svc), (vec![a], vec![a]));
    }

    #[tokio::test]
    async fn hybrid_search_unsubscribe_of_an_unknown_subscription_answers_with_no_frame() {
        // Unsubscribing a subscription the server does not hold is a no-op, and a
        // no-op has even less to acknowledge than a real removal.
        let svc = make_service();
        let resp = svc
            .oneshot(make_hybrid_unsub_op(ConnectionId(1), "no-such-sub"))
            .await
            .unwrap();
        assert!(
            matches!(resp, OperationResponse::Empty),
            "unsubscribing an unknown subscription must be answered with no frame, got {resp:?}"
        );
    }

    // --- Hybrid delta delivery tests (AC1, AC2, AC3) ---

    /// Builds a `SearchService` backed by a real `ConnectionRegistry` with one
    /// registered test connection. Returns the service, a receiver for that
    /// connection's outbound messages, and the `ConnectionId`.
    fn make_service_with_connection() -> (
        Arc<SearchService>,
        tokio::sync::mpsc::Receiver<OutboundMessage>,
        ConnectionId,
    ) {
        use crate::network::config::ConnectionConfig;
        use crate::network::connection::ConnectionKind;

        let reg = Arc::new(SearchRegistry::new());
        let hybrid_reg = Arc::new(HybridSearchRegistry::new());
        let indexes = Arc::new(RwLock::new(HashMap::new()));
        let conn_reg = Arc::new(ConnectionRegistry::new());
        let store_factory = make_factory();
        let needs_population = Arc::new(DashMap::new());
        let index_factory = Arc::new(crate::service::domain::index::IndexObserverFactory::new());

        let (handle, rx) = conn_reg.register(ConnectionKind::Client, &ConnectionConfig::default());
        let conn_id = handle.id;

        let svc = Arc::new(SearchService::new(
            reg,
            hybrid_reg,
            indexes,
            store_factory,
            Arc::clone(&conn_reg),
            needs_population,
            index_factory,
        ));
        (svc, rx, conn_id)
    }

    /// Wires a `HybridSearchEngine` (FullText-only) onto the service, stores a
    /// record for each document (a fused key is served only when its record
    /// exists and is visible), then populates the tantivy index with them.
    async fn wire_engine_and_index(
        svc: &Arc<SearchService>,
        map_name: &str,
        docs: &[(&str, &str)], // key -> text
    ) {
        use crate::storage::key_writer::KeyWriteToken;
        use crate::storage::record_store::CallerProvenance;

        let store_factory = make_factory();
        for (key, text) in docs {
            store_factory
                .get_or_create(map_name, topgun_core::hash_to_partition(key))
                .put(
                    &KeyWriteToken::for_test(map_name, key),
                    key,
                    RecordValue::Lww {
                        value: topgun_core::types::Value::String((*text).to_string()),
                        timestamp: Timestamp {
                            millis: 1_000,
                            counter: 0,
                            node_id: "test".to_string(),
                        },
                        ttl_ms: None,
                    },
                    CallerProvenance::Client,
                )
                .await
                .unwrap();
        }
        let engine = HybridSearchEngine::new(Arc::clone(svc), store_factory, None);
        svc.set_hybrid_engine(Arc::new(engine));

        // Populate the tantivy index directly.
        let index = TantivyMapIndex::new().unwrap();
        let docs = docs
            .iter()
            .map(|(key, text)| (key, Some((*text).to_string())));
        index.write(true, docs).unwrap();
        svc.indexes.write().insert(map_name.to_owned(), index);
    }

    /// Decodes a `HybridSearchUpdate` payload from a received `OutboundMessage`.
    fn decode_hybrid_update(msg: OutboundMessage) -> Option<HybridSearchUpdatePayload> {
        if let OutboundMessage::Binary(bytes) = msg {
            if let Ok(Message::HybridSearchUpdate { payload }) =
                rmp_serde::from_slice::<Message>(&bytes)
            {
                return Some(payload);
            }
        }
        None
    }

    #[tokio::test]
    async fn hybrid_delta_enter_delivered_when_record_matches_new_subscription() {
        // AC1: A record that matches the query after indexing delivers ENTER.
        let (svc, mut rx, conn_id) = make_service_with_connection();
        wire_engine_and_index(&svc, "map1", &[("k1", "hello world")]).await;

        // Register subscription with empty initial cache (k1 not yet in cache).
        let sub = HybridSearchSubscription::new(
            "hsub-ac1".to_string(),
            conn_id,
            "map1".to_string(),
            "hello".to_string(),
            vec![SearchMethod::FullText],
            10,
            None,
            None,
            false,
            None,
        );
        svc.hybrid_registry.register(sub);

        // Trigger notification (simulate batch processor sending map name).
        svc.notify_hybrid_subscriptions_for_map("map1").await;

        // Expect ENTER for k1.
        let msg = rx.try_recv().expect("expected HybridSearchUpdate message");
        let payload = decode_hybrid_update(msg).expect("expected HybridSearchUpdate payload");
        assert_eq!(payload.key, "k1", "wrong key in ENTER");
        assert_eq!(
            payload.change_type,
            ChangeEventType::ENTER,
            "expected ENTER change_type"
        );
    }

    #[tokio::test]
    async fn hybrid_delta_leave_delivered_when_record_removed_from_index() {
        // AC2: A key in cache that no longer matches delivers LEAVE.
        let (svc, mut rx, conn_id) = make_service_with_connection();
        // Index is empty — k1 will not be found in search results.
        wire_engine_and_index(&svc, "map2", &[]).await;

        // Subscription with k1 already in cache.
        let sub = HybridSearchSubscription::new(
            "hsub-ac2".to_string(),
            conn_id,
            "map2".to_string(),
            "hello".to_string(),
            vec![SearchMethod::FullText],
            10,
            None,
            None,
            false,
            None,
        );
        sub.current_results.insert(
            "k1".to_string(),
            CachedHybridResult {
                score: 1.0,
                method_scores: HashMap::new(),
                value: None,
            },
        );
        svc.hybrid_registry.register(sub);

        // Trigger notification — k1 won't be found in empty index.
        svc.notify_hybrid_subscriptions_for_map("map2").await;

        // Expect LEAVE for k1.
        let msg = rx.try_recv().expect("expected HybridSearchUpdate message");
        let payload = decode_hybrid_update(msg).expect("expected HybridSearchUpdate payload");
        assert_eq!(payload.key, "k1", "wrong key in LEAVE");
        assert_eq!(
            payload.change_type,
            ChangeEventType::LEAVE,
            "expected LEAVE change_type"
        );
    }

    #[tokio::test]
    async fn hybrid_delta_update_delivered_when_record_still_matches_but_score_changes() {
        // AC3: A key already in cache that still matches delivers UPDATE.
        let (svc, mut rx, conn_id) = make_service_with_connection();
        wire_engine_and_index(&svc, "map3", &[("k1", "hello world rust")]).await;

        // Subscription with k1 already in cache (from a prior notification).
        let sub = HybridSearchSubscription::new(
            "hsub-ac3".to_string(),
            conn_id,
            "map3".to_string(),
            "hello".to_string(),
            vec![SearchMethod::FullText],
            10,
            None,
            None,
            false,
            None,
        );
        sub.current_results.insert(
            "k1".to_string(),
            CachedHybridResult {
                score: 0.5,
                method_scores: HashMap::new(),
                value: None,
            },
        );
        svc.hybrid_registry.register(sub);

        // Trigger notification — k1 is still in the index and matches "hello".
        svc.notify_hybrid_subscriptions_for_map("map3").await;

        // Expect UPDATE for k1 (already cached, still matches).
        let msg = rx.try_recv().expect("expected HybridSearchUpdate message");
        let payload = decode_hybrid_update(msg).expect("expected HybridSearchUpdate payload");
        assert_eq!(payload.key, "k1", "wrong key in UPDATE");
        assert_eq!(
            payload.change_type,
            ChangeEventType::UPDATE,
            "expected UPDATE change_type"
        );
    }

    /// A spliced frame is the frame the named encoding of the message gives,
    /// for each kind of written value, at the lengths where msgpack changes a
    /// string's or a list's header.
    #[test]
    fn the_spliced_search_update_equals_the_named_encoding() {
        use topgun_core::messages::search::SearchUpdatePayload;
        use topgun_core::types::Value;

        let lww = |value| {
            WrittenValue::of(&RecordValue::Lww {
                value,
                timestamp: topgun_core::hlc::Timestamp {
                    millis: 1,
                    counter: 0,
                    node_id: "n".to_string(),
                },
                ttl_ms: None,
            })
        };
        let or = WrittenValue::of(&RecordValue::OrMap {
            records: Vec::new(),
            tombstones: Vec::new(),
        });
        let mut values = vec![
            (lww(Value::Null), rmpv::Value::Nil),
            (or, rmpv::Value::Nil),
            (lww(Value::Int(-7)), rmpv::Value::from(-7)),
        ];
        let lengths = [0, 15, 16, 31, 32, 255, 256, 65_535, 65_536];
        for len in lengths {
            let text = "v".repeat(len);
            values.push((
                lww(Value::String(text.clone())),
                rmpv::Value::from(text.as_str()),
            ));
            values.push((
                lww(Value::Map(
                    [("title".to_string(), Value::String(text.clone()))].into(),
                )),
                rmpv::Value::Map(vec![("title".into(), text.as_str().into())]),
            ));
        }
        let check = |id: &str, key: &str, terms: &[String], score: f64| {
            for (written, value) in &values {
                for change_type in [
                    ChangeEventType::ENTER,
                    ChangeEventType::UPDATE,
                    ChangeEventType::LEAVE,
                ] {
                    let named = rmp_serde::to_vec_named(&Message::SearchUpdate {
                        payload: SearchUpdatePayload {
                            subscription_id: id.to_string(),
                            key: key.to_string(),
                            value: value.clone(),
                            score,
                            matched_terms: terms.to_vec(),
                            change_type: change_type.clone(),
                        },
                    })
                    .expect("encodes");
                    let value = written.encoded().expect("encodes");
                    assert!(
                        encode_search_update(id, key, value, score, terms, &change_type) == named,
                        "id {}, key {}, {} terms, {change_type:?}",
                        id.len(),
                        key.len(),
                        terms.len()
                    );
                }
            }
        };
        check("s", "k", &[], 0.0);
        for len in lengths {
            let text = "x".repeat(len);
            check(&text, "k", &["alpha".to_string()], 1.5);
            check("s", &text, std::slice::from_ref(&text), f64::MIN_POSITIVE);
            check("s", "k", &vec!["t".to_string(); len], 0.1);
        }
    }

    // --- TG-READ-001: population, notifier passes and failures ---

    mod stored_read_tests {
        use std::collections::{BTreeMap, BTreeSet};
        use std::sync::OnceLock;
        use std::time::Duration;

        use topgun_core::hash_to_partition;
        use topgun_core::messages::base::{PredicateNode, PredicateOp};
        use topgun_core::types::Value;
        use tower::Service as _;

        use super::*;
        use crate::network::config::ConnectionConfig;
        use crate::network::connection::ConnectionKind;
        use crate::service::domain::index::vector_index::VectorIndex;
        use crate::service::domain::index::{Index as _, IndexObserverFactory};
        use crate::storage::factory::test_store::TestStore;
        use crate::storage::factory::ObserverFactory;
        use crate::storage::key_writer::KeyWriteToken;
        use crate::storage::record_store::CallerProvenance;

        const M: &str = "m";
        const TERM: &str = "alpha";

        /// Mirrors the binary's `SearchObserverFactory::create_observer`: the
        /// observer's link is attached to the service before the store serves
        /// a write.
        struct TestSearchObservers {
            registry: Arc<SearchRegistry>,
            hybrid_registry: Arc<HybridSearchRegistry>,
            indexes: Arc<RwLock<HashMap<String, TantivyMapIndex>>>,
            connection_registry: Arc<ConnectionRegistry>,
            needs_population: Arc<DashMap<String, AtomicBool>>,
            svc: OnceLock<Arc<SearchService>>,
        }

        impl ObserverFactory for TestSearchObservers {
            fn create_observer(
                &self,
                map_name: &str,
                _partition_id: u32,
            ) -> Option<Arc<dyn MutationObserver>> {
                let (observer, link) = SearchMutationObserver::new(
                    map_name.to_string(),
                    Arc::clone(&self.registry),
                    Arc::clone(&self.hybrid_registry),
                    Arc::clone(&self.indexes),
                    Arc::clone(&self.connection_registry),
                    SearchConfig {
                        batch_interval_ms: 16,
                        batch_flush_threshold: 100,
                    },
                    Arc::clone(&self.needs_population),
                );
                if let Some(svc) = self.svc.get() {
                    svc.spawn_hybrid_notifier(link);
                }
                Some(Arc::new(observer))
            }
        }

        /// The outbound queue of the harness connection.
        struct Inbox {
            queue: Mutex<tokio::sync::mpsc::Receiver<OutboundMessage>>,
            /// Frames passed over by `answer`, which come first.
            passed: Mutex<std::collections::VecDeque<OutboundMessage>>,
        }

        impl Inbox {
            fn new(queue: tokio::sync::mpsc::Receiver<OutboundMessage>) -> Self {
                let (queue, passed) = (Mutex::new(queue), Mutex::default());
                Self { queue, passed }
            }

            fn try_recv(&self) -> Result<OutboundMessage, tokio::sync::mpsc::error::TryRecvError> {
                let passed = self.passed.lock().pop_front();
                passed.map_or_else(|| self.queue.lock().try_recv(), Ok)
            }

            /// Takes the first answer for `id` out of the queue.
            fn answer(&self, id: &str) -> HybridSearchRespPayload {
                let mut passed = std::collections::VecDeque::new();
                let answer = loop {
                    let frame = self.try_recv().expect("an answer in the queue");
                    let message = frame.payload().map(rmp_serde::from_slice::<Message>);
                    match message {
                        Some(Ok(Message::HybridSearchResp { payload }))
                            if payload.request_id == id =>
                        {
                            break payload;
                        }
                        _ => passed.push_back(frame),
                    }
                };
                passed.append(&mut self.passed.lock());
                *self.passed.lock() = passed;
                answer
            }
        }

        struct Harness {
            svc: Arc<SearchService>,
            factory: Arc<RecordStoreFactory>,
            store: Arc<TestStore>,
            index_factory: Arc<IndexObserverFactory>,
            observers: Arc<TestSearchObservers>,
            rx: Inbox,
            conn: ConnectionId,
        }

        fn harness() -> Harness {
            harness_at(Arc::new(topgun_core::hlc::SystemClock))
        }

        /// A harness whose factory judges expiry by `clock`.
        fn harness_at(clock: Arc<dyn topgun_core::hlc::ClockSource>) -> Harness {
            harness_with(clock, None)
        }

        fn harness_with(
            clock: Arc<dyn topgun_core::hlc::ClockSource>,
            provider: Option<Arc<dyn crate::service::domain::embedding::EmbeddingProvider>>,
        ) -> Harness {
            let store = Arc::new(TestStore::new(1000));
            let registry = Arc::new(SearchRegistry::new());
            let hybrid_registry = Arc::new(HybridSearchRegistry::new());
            let indexes = Arc::new(RwLock::new(HashMap::new()));
            let connection_registry = Arc::new(ConnectionRegistry::new());
            let needs_population = Arc::new(DashMap::new());
            let observers = Arc::new(TestSearchObservers {
                registry: Arc::clone(&registry),
                hybrid_registry: Arc::clone(&hybrid_registry),
                indexes: Arc::clone(&indexes),
                connection_registry: Arc::clone(&connection_registry),
                needs_population: Arc::clone(&needs_population),
                svc: OnceLock::new(),
            });
            let factory = Arc::new(
                RecordStoreFactory::new(
                    StorageConfig::default(),
                    Arc::clone(&store) as Arc<dyn crate::storage::MapDataStore>,
                    Vec::new(),
                )
                .with_observer_factories(vec![Arc::clone(&observers) as Arc<dyn ObserverFactory>])
                .with_clock(clock),
            );
            let index_factory = Arc::new(IndexObserverFactory::new());
            let svc = Arc::new(SearchService::new(
                registry,
                hybrid_registry,
                indexes,
                Arc::clone(&factory),
                Arc::clone(&connection_registry),
                needs_population,
                Arc::clone(&index_factory),
            ));
            let _ = observers.svc.set(Arc::clone(&svc));
            svc.set_hybrid_engine(Arc::new(HybridSearchEngine::new(
                Arc::clone(&svc),
                Arc::clone(&factory),
                provider,
            )));
            let (handle, rx) =
                connection_registry.register(ConnectionKind::Client, &ConnectionConfig::default());
            Harness {
                svc,
                factory,
                store,
                index_factory,
                observers,
                rx: Inbox::new(rx),
                conn: handle.id,
            }
        }

        fn doc(text: &str) -> RecordValue {
            RecordValue::Lww {
                value: Value::Map(BTreeMap::from([
                    ("text".to_string(), Value::String(text.to_string())),
                    ("status".to_string(), Value::String("open".to_string())),
                ])),
                timestamp: Timestamp {
                    millis: 1_000,
                    counter: 0,
                    node_id: "n".to_string(),
                },
                ttl_ms: None,
            }
        }

        /// Stores `n` rows holding `TERM` out of band: none is resident.
        fn store_rows(h: &Harness, n: usize) {
            for i in 0..n {
                h.store
                    .put_row(M, &format!("s{i}"), doc(&format!("{TERM} stored {i}")));
            }
        }

        /// A write through the record store: engine put, observer callback,
        /// data-store add.
        async fn write(h: &Harness, key: &str, text: &str) {
            let store = h.factory.get_or_create(M, hash_to_partition(key));
            store
                .put(
                    &KeyWriteToken::for_test(M, key),
                    key,
                    doc(text),
                    CallerProvenance::Client,
                )
                .await
                .unwrap();
        }

        async fn call(svc: &Arc<SearchService>, op: Operation) -> Message {
            let mut svc = Arc::clone(svc);
            let id = match &op {
                Operation::HybridSearchSubscribe { payload, .. } => payload.subscription_id.clone(),
                _ => String::new(),
            };
            match svc.call(op).await.expect("the search service answers") {
                OperationResponse::Message(msg) => *msg,
                // Its answer is in the queue of the connection: see `opened`.
                OperationResponse::Empty => Message::HybridSearchUnsub {
                    payload: HybridSearchUnsubPayload {
                        subscription_id: id,
                    },
                },
                other => panic!("unexpected response: {other:?}"),
            }
        }

        /// The first answer of a live hybrid search, returned or queued.
        fn opened(h: &Harness, msg: Message) -> HybridSearchRespPayload {
            match msg {
                Message::HybridSearchUnsub { payload } => h.rx.answer(&payload.subscription_id),
                msg => hybrid_resp(msg),
            }
        }

        async fn search(svc: &Arc<SearchService>) -> SearchRespPayload {
            match call(svc, make_search_op(M, TERM)).await {
                Message::SearchResp { payload } => payload,
                other => panic!("unexpected message: {other:?}"),
            }
        }

        fn keys(payload: &SearchRespPayload) -> Vec<String> {
            let mut keys: Vec<String> = payload.results.iter().map(|r| r.key.clone()).collect();
            keys.sort();
            keys
        }

        fn hybrid_resp(msg: Message) -> HybridSearchRespPayload {
            match msg {
                Message::HybridSearchResp { payload } => payload,
                other => panic!("unexpected message: {other:?}"),
            }
        }

        fn status_open() -> PredicateNode {
            PredicateNode {
                op: PredicateOp::Eq,
                attribute: Some("status".to_string()),
                value: Some(rmpv::Value::String("open".into())),
                ..PredicateNode::default()
            }
        }

        fn exact_sub_op(sub_id: &str) -> Operation {
            let mut op = make_hybrid_sub_op(M, "", sub_id);
            if let Operation::HybridSearchSubscribe { payload, .. } = &mut op {
                payload.methods = vec![WireSearchMethod::Exact];
                payload.predicate = Some(status_open());
            }
            op
        }

        async fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !cond() {
                assert!(std::time::Instant::now() < deadline, "timed out: {what}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        fn old_index_has(h: &Harness, key: &str) -> bool {
            h.svc
                .indexes
                .read()
                .get(M)
                .is_some_and(|index| index.score_single_document(key, TERM).is_some())
        }

        /// A write converts its value for the index only when its map has a
        /// text or hybrid subscription.
        #[tokio::test]
        async fn a_write_to_a_map_with_no_search_subscription_converts_nothing() {
            let h = harness();
            let observer = h
                .observers
                .create_observer(M, 0)
                .expect("the factory makes an observer");
            let record = Record {
                value: doc(TERM),
                metadata: crate::storage::record::RecordMetadata::new(1_000, 64),
            };
            let conversions = |write: &dyn Fn()| {
                let before = CONVERSIONS.get();
                write();
                CONVERSIONS.get() - before
            };
            let put = || observer.on_put("k", &record, None, false);
            let update = || observer.on_update("k", &record, &record.value, &record.value, false);

            assert_eq!(conversions(&put), 0);
            assert_eq!(conversions(&update), 0);

            let text = h.svc.registry.register(SearchSubscription::new(
                "t".to_string(),
                h.conn,
                M.to_string(),
                TERM.to_string(),
                SearchOptions::default(),
            ));
            assert_eq!(conversions(&put), 1);
            assert_eq!(conversions(&update), 1);
            assert!(h.svc.registry.unregister_if_same(h.conn, "t", &text));
            assert_eq!(conversions(&put), 0);

            h.svc
                .hybrid_registry
                .register(HybridSearchSubscription::new(
                    "h".to_string(),
                    h.conn,
                    M.to_string(),
                    TERM.to_string(),
                    vec![SearchMethod::FullText],
                    10,
                    None,
                    None,
                    true,
                    None,
                ));
            assert_eq!(conversions(&put), 1);
        }

        /// AC18(a): a population survives the search that started it being
        /// dropped, records the map as populated, and serves the next search
        /// without a further scan.
        #[tokio::test(flavor = "multi_thread")]
        async fn tg_read_001_population_survives_a_dropped_search() {
            let h = harness();
            store_rows(&h, 3);
            h.store.close_gate();
            let svc = Arc::clone(&h.svc);
            let dropped = tokio::spawn(async move { search(&svc).await });
            eventually("the population's scan parks", || h.store.parked() == 1).await;
            dropped.abort();
            let _ = dropped.await;
            h.store.open_gate();

            eventually("the population ends", || !h.svc.populations.in_flight(M)).await;
            assert!(
                h.svc.populations.is_populated(M),
                "the population must finish in its own task and record the map"
            );
            assert_eq!(h.store.scans(M), 1);

            let resp = search(&h.svc).await;
            assert_eq!(keys(&resp), vec!["s0", "s1", "s2"]);
            assert_eq!(
                h.store.scans(M),
                1,
                "a populated map is searched without a scan"
            );
        }

        /// AC18(b): a write skipped for lack of subscriptions while the scan is
        /// parked leaves the map "needs population"; the next search returns it.
        #[tokio::test(flavor = "multi_thread")]
        async fn tg_read_001_a_skipped_write_during_population_blocks_populated() {
            let h = harness();
            store_rows(&h, 2);
            h.store.close_gate();
            let svc = Arc::clone(&h.svc);
            let first = tokio::spawn(async move { search(&svc).await });
            eventually("the population's scan parks", || h.store.parked() == 1).await;
            write(&h, "x", &format!("{TERM} written while parked")).await;
            h.store.open_gate();
            let _ = first.await.unwrap();

            eventually("the population ends", || !h.svc.populations.in_flight(M)).await;
            assert!(
                !h.svc.populations.is_populated(M),
                "a population a write overlapped must not record the map as populated"
            );
            let resp = search(&h.svc).await;
            assert!(keys(&resp).contains(&"x".to_string()), "{resp:?}");
        }

        /// AC18(c): with a text subscription the overlapping write is enqueued
        /// and applied to the old index before the swap; the swap must not
        /// leave the map recorded as populated without it.
        #[tokio::test(flavor = "multi_thread")]
        async fn tg_read_001_an_enqueued_write_during_population_blocks_populated() {
            let h = harness();
            store_rows(&h, 2);
            match call(&h.svc, make_subscribe_op(M, TERM)).await {
                Message::SearchResp { payload } => assert!(payload.error.is_none()),
                other => panic!("unexpected message: {other:?}"),
            }
            assert!(h.svc.registry.has_subscriptions_for_map(M));
            h.svc
                .needs_population
                .entry(M.to_string())
                .or_insert_with(|| AtomicBool::new(false))
                .store(true, Ordering::Release);

            h.store.close_gate();
            let svc = Arc::clone(&h.svc);
            let first = tokio::spawn(async move { search(&svc).await });
            eventually("the population's scan parks", || h.store.parked() == 1).await;
            write(&h, "x", &format!("{TERM} written while parked")).await;
            eventually("the batch processor applies x to the old index", || {
                old_index_has(&h, "x")
            })
            .await;
            h.store.open_gate();
            let _ = first.await.unwrap();

            eventually("the population ends", || !h.svc.populations.in_flight(M)).await;
            assert!(!h.svc.populations.is_populated(M));
            let resp = search(&h.svc).await;
            assert!(keys(&resp).contains(&"x".to_string()), "{resp:?}");
        }

        /// AC19: while the notifier's scan is parked, five further dirty
        /// inserts for the map cause exactly one further scan, shared by both
        /// exact subscriptions.
        #[tokio::test(flavor = "multi_thread")]
        async fn tg_read_001_notifier_scans_each_dirty_map_once_per_pass() {
            let h = harness();
            store_rows(&h, 2);
            h.index_factory.register_map(M);
            for id in ["e1", "e2"] {
                h.svc
                    .hybrid_registry
                    .register(HybridSearchSubscription::new(
                        id.to_string(),
                        h.conn,
                        M.to_string(),
                        String::new(),
                        vec![SearchMethod::Exact],
                        10,
                        None,
                        Some(status_open()),
                        false,
                        None,
                    ));
            }

            h.store.close_gate();
            write(&h, "w", "trigger").await;
            eventually("the notifier's scan parks", || h.store.parked() == 1).await;
            for _ in 0..5 {
                h.svc.shared.mark_dirty(M);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            h.store.open_gate();

            eventually("the further scan runs", || h.store.scans(M) >= 2).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(
                h.store.scans(M),
                2,
                "one parked scan and exactly one further"
            );
        }

        /// AC21(a): a failed population is answered as an error by every
        /// request path, registers no subscription, leaves the map "needs
        /// population", and the healed store serves the next search.
        #[tokio::test(flavor = "multi_thread")]
        async fn tg_read_001_a_failed_population_answers_errors_and_registers_nothing() {
            let h = harness();
            store_rows(&h, 2);
            h.index_factory.register_map(M);
            h.store.fail_scans(M, true);

            let resp = search(&h.svc).await;
            assert!(resp.error.is_some() && resp.results.is_empty(), "{resp:?}");
            assert!(!h.svc.populations.is_populated(M) && !h.svc.populations.in_flight(M));
            assert!(
                !h.svc.shared.replay.lock().contains_key(M),
                "a population that ends without a swap leaves no replay log"
            );

            let hybrid = hybrid_resp(call(&h.svc, make_hybrid_search_op(M, TERM)).await);
            assert!(
                hybrid.error.is_some() && hybrid.results.is_empty(),
                "{hybrid:?}"
            );

            let sub = hybrid_resp(call(&h.svc, make_hybrid_sub_op(M, TERM, "hft")).await);
            assert!(sub.error.is_some() && sub.results.is_empty(), "{sub:?}");
            let sub = hybrid_resp(call(&h.svc, exact_sub_op("hex")).await);
            assert!(sub.error.is_some() && sub.results.is_empty(), "{sub:?}");
            assert!(
                !h.svc.hybrid_registry.has_subscriptions_for_map(M),
                "a failed initial evaluation must not register the subscription"
            );

            match call(&h.svc, make_subscribe_op(M, TERM)).await {
                Message::SearchResp { payload } => {
                    assert!(payload.error.is_some() && payload.results.is_empty());
                }
                other => panic!("unexpected message: {other:?}"),
            }
            assert!(
                !h.svc.registry.has_subscriptions_for_map(M),
                "a failed population must not register the text subscription"
            );
            assert!(
                h.rx.try_recv().is_err(),
                "nothing is pushed for a refused subscription"
            );

            h.store.fail_scans(M, false);
            let resp = search(&h.svc).await;
            assert!(resp.error.is_none());
            assert_eq!(keys(&resp), vec!["s0", "s1"]);
        }

        /// AC21(b): a panicking scan answers the waiting search with an error
        /// and releases the in-flight marker; the healed store is searched.
        #[tokio::test(flavor = "multi_thread")]
        async fn tg_read_001_a_panicked_population_releases_the_map() {
            let h = harness();
            store_rows(&h, 2);
            h.store.panic_scans(true);

            let resp = tokio::time::timeout(Duration::from_secs(10), search(&h.svc))
                .await
                .expect("the waiting search must not hang");
            assert!(resp.error.is_some() && resp.results.is_empty(), "{resp:?}");
            assert!(!h.svc.populations.in_flight(M));
            assert!(
                !h.svc.shared.replay.lock().contains_key(M),
                "a panicked population leaves no replay log"
            );

            h.store.panic_scans(false);
            let resp = tokio::time::timeout(Duration::from_secs(10), search(&h.svc))
                .await
                .expect("a new population must start");
            assert_eq!(keys(&resp), vec!["s0", "s1"]);
        }

        /// AC21(c): an indexer that panics in its commit after the last batch
        /// fails the population: no swap, nothing recorded, marker released.
        #[tokio::test(flavor = "multi_thread")]
        async fn tg_read_001_an_indexer_panic_after_the_last_batch_swaps_nothing() {
            let h = harness();
            store_rows(&h, 2);
            {
                let old = TantivyMapIndex::new().unwrap();
                put(&old, "sentinel", &make_rmpv_map(&[("text", TERM)]));
                h.svc.indexes.write().insert(M.to_string(), old);
            }
            h.svc.populations.commit_panic.store(true, Ordering::SeqCst);

            let resp = search(&h.svc).await;
            assert!(resp.error.is_some() && resp.results.is_empty(), "{resp:?}");
            assert!(old_index_has(&h, "sentinel"), "the old index must stay");
            assert!(!old_index_has(&h, "s0"));
            assert!(!h.svc.populations.is_populated(M) && !h.svc.populations.in_flight(M));

            h.svc
                .populations
                .commit_panic
                .store(false, Ordering::SeqCst);
            let resp = search(&h.svc).await;
            assert_eq!(keys(&resp), vec!["s0", "s1"]);
        }

        /// AC24: notifier passes read the current index; they start no
        /// population and no store scan, and still deliver fullText deltas.
        #[tokio::test(flavor = "multi_thread")]
        async fn tg_read_001_notifier_passes_run_no_population() {
            let h = harness();
            store_rows(&h, 2);
            h.index_factory.register_map(M);

            h.store.close_gate();
            let svc = Arc::clone(&h.svc);
            let registration =
                tokio::spawn(async move { call(&svc, make_hybrid_sub_op(M, TERM, "hsub")).await });
            eventually("the registration's scan parks", || h.store.parked() == 1).await;
            write(&h, "w0", &format!("{TERM} overlapping")).await;
            h.store.open_gate();
            let resp = opened(&h, registration.await.unwrap());
            assert!(resp.error.is_none(), "{resp:?}");
            assert!(
                !h.svc.populations.is_populated(M),
                "the population was overlapped"
            );

            let passes_before = h.svc.notifier_passes.load(Ordering::SeqCst);
            for i in 1..=5 {
                write(&h, &format!("w{i}"), &format!("{TERM} steady {i}")).await;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            let mut delivered = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline && delivered.is_empty() {
                while let Ok(msg) = h.rx.try_recv() {
                    if let Some(update) = decode_hybrid_update(msg) {
                        if (1..=5).any(|i| update.key == format!("w{i}")) {
                            delivered.push(update.key);
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;

            assert!(
                h.svc.notifier_passes.load(Ordering::SeqCst) > passes_before,
                "a pass over the map ran after registration"
            );
            assert!(
                !delivered.is_empty(),
                "the passes delivered a fullText delta"
            );
            assert_eq!(
                h.svc.populations.started.load(Ordering::SeqCst),
                1,
                "only registration populated"
            );
            assert_eq!(h.store.scans(M), 1, "only registration scanned");
        }

        /// Registers a seeded hybrid subscription of `map`: `exact` on
        /// `text == wanted`, or `fullText` for `wanted`.
        fn register_live(h: &Harness, map: &str, id: &str, method: SearchMethod, wanted: &str) {
            let predicate = (method == SearchMethod::Exact).then(|| PredicateNode {
                op: PredicateOp::Eq,
                attribute: Some("text".to_string()),
                value: Some(rmpv::Value::String(wanted.into())),
                ..PredicateNode::default()
            });
            h.svc
                .hybrid_registry
                .register(HybridSearchSubscription::new(
                    id.to_string(),
                    h.conn,
                    map.to_string(),
                    wanted.to_string(),
                    vec![method],
                    100,
                    None,
                    predicate,
                    false,
                    None,
                ));
        }

        async fn write_to(h: &Harness, map: &str, key: &str, text: &str) {
            h.factory
                .get_or_create(map, hash_to_partition(key))
                .put(
                    &KeyWriteToken::for_test(map, key),
                    key,
                    doc(text),
                    CallerProvenance::Client,
                )
                .await
                .unwrap();
        }

        /// The updates that have arrived, as `subscription change key`.
        fn arrived(h: &mut Harness, into: &mut BTreeSet<String>) {
            while let Ok(msg) = h.rx.try_recv() {
                if let Some(update) = decode_hybrid_update(msg) {
                    into.insert(format!(
                        "{} {:?} {}",
                        update.subscription_id, update.change_type, update.key
                    ));
                }
            }
        }

        /// Waits for each of `wanted`, for two seconds at most.
        async fn arrive(h: &mut Harness, seen: &mut BTreeSet<String>, wanted: &[String]) {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                arrived(h, seen);
                let missing: Vec<_> = wanted.iter().filter(|w| !seen.contains(*w)).collect();
                if missing.is_empty() {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "these updates did not come: {missing:?}"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        fn on_text(op: PredicateOp, value: &str) -> PredicateNode {
            PredicateNode {
                op,
                attribute: Some("text".to_string()),
                value: Some(value.into()),
                ..PredicateNode::default()
            }
        }

        /// A hybrid search by `exact` alone, live under the id `live` or once.
        async fn ask_exact(
            h: &Harness,
            live: Option<&str>,
            predicate: PredicateNode,
        ) -> HybridSearchRespPayload {
            let mut op = exact_sub_op(live.unwrap_or("once"));
            let Operation::HybridSearchSubscribe { ctx, payload } = &mut op else {
                unreachable!()
            };
            ctx.connection_id = Some(h.conn);
            payload.predicate = Some(predicate);
            payload.k = 100;
            if live.is_none() {
                op = Operation::HybridSearch {
                    ctx: ctx.clone(),
                    payload: HybridSearchPayload {
                        request_id: "once".to_string(),
                        map_name: M.to_string(),
                        query_text: String::new(),
                        methods: vec![WireSearchMethod::Exact],
                        k: 100,
                        query_vector: None,
                        predicate: payload.predicate.clone(),
                        include_value: None,
                        min_score: None,
                    },
                };
            }
            opened(h, call(&h.svc, op).await)
        }

        /// TG-PRED-001: `exact` compiles each pattern once for a search and once for
        /// a pass of a live one, whatever the number of records.
        #[tokio::test]
        async fn an_exact_search_compiles_its_patterns_once_for_each_scan() {
            let compilations = |pattern: &str| {
                let counts = &crate::service::domain::predicate::CLIENT_COMPILATIONS;
                counts.get(pattern).map_or(0, |count| *count)
            };
            let mut h = harness();
            h.index_factory.register_map(M);
            store_rows(&h, 200);
            for (live, pattern) in [(None, "stored 1\\d$"), (Some("sub"), "stored 2\\d$|new")] {
                let found = ask_exact(&h, live, on_text(PredicateOp::Regex, pattern)).await;
                assert_eq!((found.error, found.results.len()), (None, 10));
                assert_eq!(compilations(pattern), 1, "{pattern}");
            }
            for pass in 1..=3 {
                let key = format!("k{pass}");
                write_to(&h, M, &key, "new").await;
                arrive(&mut h, &mut BTreeSet::new(), &[format!("sub ENTER {key}")]).await;
            }
            // At most one pass more for each write: the store tells the notifier of
            // a write once.
            let count = compilations("stored 2\\d$|new");
            assert!((4..=7).contains(&count), "{count}");
        }

        /// TG-PRED-001: a refused pattern is an error before anything is read, once
        /// and live, and nothing is registered.
        #[tokio::test]
        async fn a_hybrid_search_with_a_refused_pattern_is_an_error() {
            let h = harness();
            h.index_factory.register_map(M);
            store_rows(&h, 3);
            let referring = |op| PredicateNode {
                value_ref: Some("data.text".to_string()),
                ..on_text(op, "a")
            };
            let reads = h.store.calls();
            for refused in [
                on_text(PredicateOp::Regex, "("),
                on_text(PredicateOp::Regex, r"\w{400}"),
                on_text(PredicateOp::Like, &"_".repeat(4_000)),
                referring(PredicateOp::Regex),
                referring(PredicateOp::Like),
            ] {
                let not = PredicateNode {
                    op: PredicateOp::Not,
                    children: Some(vec![refused.clone()]),
                    ..PredicateNode::default()
                };
                for predicate in [refused, not] {
                    for live in [None, Some("sub")] {
                        let answer = ask_exact(&h, live, predicate.clone()).await;
                        assert_eq!(
                            answer.error.as_deref(),
                            Some(
                                "a regular expression of the predicate is invalid, or its patterns \
                                 are too many or too large"
                            ),
                            "{live:?} {predicate:?}"
                        );
                        assert!(answer.results.is_empty());
                    }
                }
            }
            assert_eq!(h.store.calls(), reads, "nothing was read");
            assert!(!h.svc.hybrid_registry.has_any_subscriptions());
            for live in [None, Some("sub")] {
                let answer = ask_exact(&h, live, referring(PredicateOp::Eq)).await;
                assert_eq!((answer.error, answer.results.len()), (None, 3));
            }
        }

        /// TG-SRCH-003 (c): a subscription whose evaluation panics in every
        /// pass keeps its rows and is logged once until it succeeds again. The
        /// others, also of the same shared scan and of another map, get their
        /// own rows.
        #[tokio::test]
        async fn a_panic_ends_the_turn_of_one_live_hybrid_search() {
            let mut h = harness();
            for map in [M, "other"] {
                h.index_factory.register_map(map);
            }
            for name in ["one", "two", "three"] {
                register_live(&h, M, name, SearchMethod::Exact, name);
            }
            register_live(&h, "other", "else", SearchMethod::Exact, "one");
            let mut seen = BTreeSet::new();
            write_to(&h, M, "two-0", "two").await;
            arrive(&mut h, &mut seen, &["two ENTER two-0".to_string()]).await;

            // Each in turn, because the order of a pass is that of the registry
            // and the ones after the panic are those at risk.
            let names = ["one", "two", "three"];
            for victim in names {
                *h.svc.panic_at.lock() = HashSet::from([victim.to_string()]);
                for name in names {
                    write_to(&h, M, &format!("{name}-after-{victim}"), name).await;
                }
                let row = |name: &str| format!("{name} ENTER {name}-after-{victim}");
                let others: Vec<_> = names.into_iter().filter(|n| *n != victim).collect();
                let wanted: Vec<_> = others.iter().map(|name| row(name)).collect();
                arrive(&mut h, &mut seen, &wanted).await;
                assert!(!seen.contains(&row(victim)), "{victim} was evaluated");
                h.svc.panic_at.lock().clear();
                write_to(&h, M, &format!("{victim}-again"), victim).await;
                arrive(&mut h, &mut seen, &[row(victim)]).await;
            }

            let log = crate::network::handlers::auth::refusal_log::LogCapture::start(
                tracing::Level::WARN,
            );
            h.svc.panic_at.lock().insert("two".to_string());
            for pass in 1..=10 {
                for name in names {
                    write_to(&h, M, &format!("{name}-{pass}"), name).await;
                }
                write_to(&h, "other", &format!("else-{pass}"), "one").await;
                let wanted = ["one", "three", "else"].map(|n| format!("{n} ENTER {n}-{pass}"));
                arrive(&mut h, &mut seen, &wanted).await;
            }
            for update in &seen {
                let (sub, rest) = update.split_once(' ').unwrap();
                let (change, key) = rest.split_once(' ').unwrap();
                assert!(key.starts_with(sub), "a row of another search: {update}");
                assert_ne!(change, "LEAVE", "{update}");
                let while_it_panics = key
                    .strip_prefix("two-")
                    .is_some_and(|n| n.parse::<u32>().is_ok_and(|pass| pass > 0));
                assert!(!while_it_panics, "{update}");
            }
            let line = log.one_line("ten passes with a panic each");
            assert!(
                line.contains("ERROR") && line.contains("map=\"m\""),
                "{line}"
            );
            assert!(line.contains("panicked: injected"), "{line}");

            h.svc.panic_at.lock().clear();
            write_to(&h, M, "two-11", "two").await;
            let missed: Vec<_> = (1..=11).map(|i| format!("two ENTER two-{i}")).collect();
            arrive(&mut h, &mut seen, &missed).await;
            h.svc.panic_at.lock().insert("two".to_string());
            write_to(&h, M, "one-12", "one").await;
            arrive(&mut h, &mut seen, &["one ENTER one-12".to_string()]).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            log.one_line("a panic after a pass that succeeded");
        }

        /// The frames of the live search `id` that have come, in order: an update as
        /// its change and key, an answer as its error or its keys.
        fn told(h: &mut Harness, id: &str) -> Vec<String> {
            let mut told = Vec::new();
            while let Ok(frame) = h.rx.try_recv() {
                match rmp_serde::from_slice::<Message>(frame.payload().expect("a message")) {
                    Ok(Message::HybridSearchUpdate { payload })
                        if payload.subscription_id == id =>
                    {
                        told.push(format!("{:?} {}", payload.change_type, payload.key));
                    }
                    Ok(Message::HybridSearchResp { payload }) if payload.request_id == id => {
                        let mut keys = hybrid_keys(&payload);
                        keys.sort();
                        told.push(payload.error.unwrap_or_else(|| format!("all {keys:?}")));
                    }
                    _ => {}
                }
            }
            told
        }

        /// A pass that nothing but the test starts: no observer belongs to `M` here.
        async fn pass(h: &Harness) {
            h.svc.notify_hybrid_subscriptions_for_map(M).await;
        }

        /// TG-SRCH-003 (c): a search that has used its second of the shared scan is
        /// left out of the rest of it, so the others get their own rows. It keeps its
        /// rows and is told once. The first pass that succeeds sends what changed, a
        /// `LEAVE` too, and then all rows, also when none changed.
        #[tokio::test]
        async fn a_live_search_out_of_time_is_told_once_and_then_gets_all_rows() {
            const ERROR: &str = "the live search could not be brought up to date";
            let mut h = harness();
            h.index_factory.register_map(M);
            for name in ["one", "two", "three"] {
                register_live(&h, M, name, SearchMethod::Exact, name);
                h.store.put_row(M, &format!("{name}-0"), doc(name));
            }
            pass(&h).await;
            assert_eq!(told(&mut h, "two"), ["ENTER two-0"]);

            let engine = Arc::clone(h.svc.hybrid_engine.get().unwrap());
            let slow = |part: u64| {
                let slowed = HashMap::from([("two".to_string(), Duration::from_millis(part))]);
                *engine.slowed.lock() = slowed;
            };
            slow(400);
            // Newer than the copy the pass before has read.
            let mut gone = doc("gone");
            if let RecordValue::Lww { timestamp, .. } = &mut gone {
                timestamp.millis += 1;
            }
            h.store.put_row(M, "two-0", gone);
            for n in 1..=10 {
                for name in ["one", "two", "three"] {
                    h.store.put_row(M, &format!("{name}-{n}"), doc(name));
                }
                pass(&h).await;
                let rows = &h.svc.hybrid_registry.get_subscriptions_for_map(M);
                let count = |id: &str| {
                    let sub = rows.iter().find(|sub| sub.subscription_id == id).unwrap();
                    sub.current_results.len()
                };
                assert_eq!(
                    (count("one"), count("two"), count("three")),
                    (n + 1, 1, n + 1)
                );
            }
            let frames: Vec<_> = std::iter::from_fn(|| h.rx.try_recv().ok()).collect();
            let of = |id: &str, h: &mut Harness| {
                let (tx, rx) = tokio::sync::mpsc::channel(1_000);
                for frame in &frames {
                    let bytes = frame.payload().expect("a message").to_vec();
                    tx.try_send(OutboundMessage::Binary(bytes)).unwrap();
                }
                let own = std::mem::replace(&mut h.rx, Inbox::new(rx));
                let told = told(h, id);
                h.rx = own;
                told
            };
            assert_eq!(of("two", &mut h), [ERROR]);
            for name in ["one", "three"] {
                let told = of(name, &mut h);
                assert!(
                    told.iter()
                        .all(|frame| frame.contains(&format!(" {name}-"))),
                    "{told:?}"
                );
                assert!(told.contains(&format!("ENTER {name}-10")), "{told:?}");
            }

            engine.slowed.lock().clear();
            pass(&h).await;
            let frames = told(&mut h, "two");
            let mut entered: Vec<_> = (1..=10).map(|n| format!("two-{n}")).collect();
            entered.sort();
            assert_eq!(frames[0], "LEAVE two-0");
            let mut changes = frames[1..11].to_vec();
            changes.sort();
            assert_eq!(
                changes,
                entered
                    .iter()
                    .map(|k| format!("ENTER {k}"))
                    .collect::<Vec<_>>()
            );
            assert_eq!(frames[11..], [format!("all {entered:?}")]);

            // Nothing changes in between: the error ends all the same.
            slow(1_000);
            pass(&h).await;
            assert_eq!(told(&mut h, "two"), [ERROR]);
            engine.slowed.lock().clear();
            pass(&h).await;
            assert_eq!(
                told(&mut h, "two").last(),
                Some(&format!("all {entered:?}"))
            );
            pass(&h).await;
            assert!(told(&mut h, "two")
                .iter()
                .all(|frame| frame.starts_with("UPDATE")));
        }

        /// TG-SRCH-003 (c): the patterns of the live searches of a map are compiled for
        /// one scan at a time, some 4 MiB of them, so their number does not fill the
        /// memory.
        #[tokio::test]
        async fn live_searches_with_large_patterns_share_several_scans() {
            let h = harness();
            h.index_factory.register_map(M);
            let names: Vec<_> = (0..5).map(|n| format!("name{n:02}")).collect();
            for name in &names {
                let pattern = format!("^{name}$|\\w{{39}}");
                let sub = HybridSearchSubscription::new(
                    name.clone(),
                    h.conn,
                    M.to_string(),
                    String::new(),
                    vec![SearchMethod::Exact],
                    10,
                    None,
                    Some(on_text(PredicateOp::Regex, &pattern)),
                    false,
                    None,
                );
                h.svc.hybrid_registry.register(sub);
                h.store.put_row(M, name, doc(name));
            }
            pass(&h).await;
            assert_eq!(h.store.scans(M), 3, "two patterns of some 2.8 MiB for each");
            for sub in h.svc.hybrid_registry.get_subscriptions_for_map(M) {
                let rows: Vec<_> = sub
                    .current_results
                    .iter()
                    .map(|r| r.key().clone())
                    .collect();
                assert_eq!(rows, std::slice::from_ref(&sub.subscription_id));
            }
            assert!(h.rx.try_recv().is_ok());
        }

        /// TG-PRED-001 (e): a match without room for its cache makes the scan drop those that
        /// wait, once, so later matches find room again.
        #[tokio::test]
        async fn the_scan_of_many_live_searches_drops_the_caches_that_wait() {
            let h = harness();
            h.index_factory.register_map(M);
            for n in 0..3 {
                h.store.put_row(M, &format!("k{n}"), doc("ab@cd"));
            }
            let budget = Arc::default();
            let mut nodes = Vec::new();
            for n in 0..64 {
                nodes.push(on_text(PredicateOp::Regex, &format!(r"\w+@\w+[a-f]\w+{n}")));
            }
            let mut predicates = Vec::new();
            for node in &nodes {
                let patterns = QueryPatterns::compile_with(node, &budget).await.unwrap();
                predicates.push((node, patterns));
            }
            let engine = Arc::clone(h.svc.hybrid_engine.get().unwrap());
            let scan = engine.exact_matches(M, &predicates, Duration::MAX);
            assert_eq!(scan.await.unwrap(), vec![Some(Vec::new()); 64]);
            let holding = |range: std::ops::Range<usize>| {
                predicates[range]
                    .iter()
                    .filter(|(_, patterns)| patterns.keep_some())
                    .count()
            };
            // 64 do not fit; without the drops only the first ones would ever be kept.
            assert!(holding(0..64) < 60, "{} fit", holding(0..64));
            assert!(holding(48..64) > 8, "{} of the last", holding(48..64));
        }

        /// TG-SRCH-003 (c): an evaluation ends after five seconds, for this pass and
        /// this subscription.
        #[tokio::test(start_paused = true)]
        async fn an_evaluation_that_takes_too_long_ends_its_own_turn() {
            let mut h = harness();
            register_live(&h, M, "slow", SearchMethod::Exact, "slow");
            register_live(&h, M, "one", SearchMethod::Exact, "one");
            h.store.put_row(M, "k", doc("one"));
            let _held = h.svc.subscribe_hold.arm("slow");
            let started = tokio::time::Instant::now();
            pass(&h).await;
            assert_eq!(started.elapsed().as_secs(), 5);
            let mut all = told(&mut h, "slow");
            assert_eq!(all, ["the live search could not be brought up to date"]);
            h.store.put_row(M, "k2", doc("one"));
            pass(&h).await;
            all = told(&mut h, "one");
            assert!(all.contains(&"ENTER k2".to_string()), "{all:?}");
        }

        /// TG-LIVE-003: the error and the whole answer are owed. A client whose queue
        /// is full is disconnected, so it asks again and does not keep a view it was
        /// not told about.
        #[tokio::test]
        async fn a_live_search_whose_queue_is_full_is_not_left_untold() {
            let h = harness();
            h.index_factory.register_map(M);
            let engine = Arc::clone(h.svc.hybrid_engine.get().unwrap());
            for recovers in [false, true] {
                let config = ConnectionConfig {
                    outbound_channel_capacity: 1,
                    ..ConnectionConfig::default()
                };
                let conns = &h.svc.connection_registry;
                let (handle, mut rx) = conns.register(ConnectionKind::Client, &config);
                let sub = HybridSearchSubscription::new(
                    format!("sub {recovers}"),
                    handle.id,
                    M.to_string(),
                    String::new(),
                    vec![SearchMethod::Exact],
                    10,
                    None,
                    Some(on_text(PredicateOp::Eq, "two")),
                    false,
                    None,
                );
                h.svc.hybrid_registry.register(sub);
                h.store.put_row(M, "other", doc("one"));
                let slowed = HashMap::from([("two".to_string(), Duration::from_secs(1))]);
                *engine.slowed.lock() = slowed;
                if recovers {
                    pass(&h).await;
                    assert!(!handle.owed_closed(), "the error had room");
                    let _ = rx.try_recv().expect("the error");
                    engine.slowed.lock().clear();
                }
                assert!(handle.try_send(OutboundMessage::Binary(vec![0])));
                pass(&h).await;
                assert!(handle.owed_closed(), "recovers: {recovers}");
            }
        }

        /// TG-SRCH-003: the scan of `exact` lets other tasks run after each costly
        /// evaluation, so the limit of the operation can end it.
        #[tokio::test]
        async fn a_costly_exact_search_gives_way() {
            let h = harness();
            h.index_factory.register_map(M);
            let (mut predicate, text) = crate::service::domain::predicate::costly_match();
            predicate.children.as_mut().unwrap()[0].attribute = Some("text".to_string());
            for n in 0..4 {
                h.store.put_row(M, &format!("k{n}"), doc(&text));
            }
            let turns = async |predicate| {
                let search = ask_exact(&h, None, predicate);
                let (found, turns) =
                    crate::service::domain::predicate::turns_of_others(search).await;
                assert_eq!((found.error, found.results.len()), (None, 4));
                turns
            };
            let cheap = turns(status_open()).await;
            let costly = turns(predicate).await;
            assert!(
                costly >= cheap + 3,
                "{cheap} turns, {costly} with the pattern"
            );
        }

        /// TG-SRCH-003 (c): a panic in the shared scan ends the turn of the
        /// `exact` searches of that map only, and they catch up afterwards.
        #[tokio::test]
        async fn a_panic_in_the_shared_scan_ends_the_turn_of_the_exact_searches() {
            let mut h = harness();
            for map in [M, "other"] {
                h.index_factory.register_map(map);
            }
            register_live(&h, M, "exact", SearchMethod::Exact, "one");
            register_live(&h, M, "text", SearchMethod::FullText, "one");
            register_live(&h, "other", "else", SearchMethod::Exact, "one");
            h.svc.panic_at.lock().insert(M.to_string());
            let mut seen = BTreeSet::new();
            for key in ["k1", "k2"] {
                write_to(&h, M, key, "one").await;
                write_to(&h, "other", key, "one").await;
                let wanted = ["text", "else"].map(|sub| format!("{sub} ENTER {key}"));
                arrive(&mut h, &mut seen, &wanted).await;
            }
            assert!(!seen.iter().any(|update| update.starts_with("exact")));

            h.svc.panic_at.lock().clear();
            write_to(&h, M, "k3", "one").await;
            let wanted = ["k1", "k2", "k3"].map(|key| format!("exact ENTER {key}"));
            arrive(&mut h, &mut seen, &wanted).await;
        }

        /// `op` as the harness connection's, with `change` made to its payload.
        fn changed(
            h: &Harness,
            mut op: Operation,
            change: impl FnOnce(&mut HybridSearchSubPayload),
        ) -> Operation {
            let Operation::HybridSearchSubscribe { ctx, payload } = &mut op else {
                unreachable!()
            };
            ctx.connection_id = Some(h.conn);
            change(payload);
            op
        }

        /// The bytes of a query vector as they come over the wire.
        fn wire_vector(values: &[f32]) -> Vec<u8> {
            values.iter().flat_map(|v| v.to_le_bytes()).collect()
        }

        /// TG-SRCH-002 (a): a map without an index registry is searched as any other,
        /// once, live and in a pass.
        #[tokio::test]
        async fn a_map_without_an_index_registry_is_searched_as_any_other() {
            use WireSearchMethod::{Exact, FullText};
            let mut h = harness();
            store_rows(&h, 3);
            assert!(h.index_factory.get_registry(M).is_none());
            for methods in [vec![FullText], vec![Exact], vec![Exact, FullText]] {
                let id = format!("{methods:?}");
                let sub = changed(&h, make_hybrid_sub_op(M, TERM, &id), |payload| {
                    payload.methods.clone_from(&methods);
                    payload.predicate = Some(status_open());
                });
                let mut once = make_hybrid_search_op(M, TERM);
                if let Operation::HybridSearch { payload, .. } = &mut once {
                    payload.methods.clone_from(&methods);
                    payload.predicate = Some(status_open());
                }
                for op in [once, sub] {
                    let answer = opened(&h, call(&h.svc, op).await);
                    assert_eq!(answer.error, None);
                    let mut keys = hybrid_keys(&answer);
                    keys.sort();

                    assert_eq!(keys, ["s0", "s1", "s2"], "{id}");
                }
            }
            write(&h, "s0", &format!("{TERM} written")).await;
            write(&h, "x", &format!("{TERM} new")).await;
            let wanted = ["[FullText]", "[Exact]", "[Exact, FullText]"];
            let wanted = wanted.map(|id| format!("{id} ENTER x"));
            arrive(&mut h, &mut BTreeSet::new(), &wanted).await;
        }

        /// TG-SRCH-002 (d): a subscribe that ends with an error, or is ended, leaves
        /// neither its own live search nor an older one with its id.
        #[tokio::test]
        async fn a_failed_subscribe_ends_the_older_live_search_with_its_id() {
            type Change = fn(&mut HybridSearchSubPayload);
            let clock = Arc::new(topgun_core::hlc::SystemClock);
            let h = harness_with(clock, Some(Arc::new(SilentProvider)));
            store_rows(&h, 2);
            h.index_factory.register_map("vectors").add_vector_index(
                "v",
                2,
                topgun_core::vector::DistanceMetric::Cosine,
            );
            let live = |h: &Harness| {
                let subs = h.svc.hybrid_registry.get_subscriptions_for_map(M);
                let mut ids: Vec<_> = subs.iter().map(|s| s.subscription_id.clone()).collect();
                ids.sort();
                ids
            };
            let older = async || {
                for id in ["again", "other"] {
                    let op = changed(&h, make_hybrid_sub_op(M, TERM, id), |_| {});
                    assert_eq!(opened(&h, call(&h.svc, op).await).error, None);
                }
                assert_eq!(live(&h), ["again", "other"]);
            };
            let cases: [(&str, Change); 8] = [
                ("the search text is too long", |p| {
                    p.query_text = "a".repeat(4_097);
                }),
                ("query_vector length is not a multiple of 4", |p| {
                    p.query_vector = Some(vec![0; 3]);
                }),
                (
                    "a regular expression of the predicate is invalid, or its patterns are too \
                     many or too large",
                    |p| p.predicate = Some(on_text(PredicateOp::Regex, "(")),
                ),
                ("no search method given", |p| p.methods.clear()),
                ("exact search needs a predicate", |p| {
                    p.methods = vec![WireSearchMethod::Exact];
                }),
                ("a live hybrid search returns at most 200 results", |p| {
                    p.k = 201;
                }),
                ("semantic search needs a vector index on this map", |p| {
                    p.methods.push(WireSearchMethod::Semantic);
                }),
                ("store scan failed", |p| {
                    p.map_name = "broken".to_string();
                }),
            ];
            h.store.put_row("broken", "k", doc(TERM));
            h.store.fail_scans("broken", true);
            for (error, change) in cases {
                older().await;
                let op = changed(&h, make_hybrid_sub_op(M, TERM, "again"), change);
                let answer = hybrid_resp(call(&h.svc, op).await);
                assert_eq!(answer.error.as_deref(), Some(error));
                assert!(answer.results.is_empty());
                assert_eq!(live(&h), ["other"], "{error}");
                assert!(!h.svc.hybrid_registry.has_subscriptions_for_map("broken"));
            }
            // The limit of the operation ends it while the provider is waited for.
            older().await;
            let op = changed(&h, make_hybrid_sub_op("vectors", TERM, "again"), |p| {
                p.methods = vec![WireSearchMethod::Semantic];
            });
            let ended = tokio::time::timeout(Duration::from_millis(50), call(&h.svc, op)).await;
            assert!(ended.is_err());
            assert_eq!(live(&h), ["other"]);
        }

        /// TG-SRCH-002 (b): why a live search could not be brought up to date is in the
        /// log, and its client gets fixed words.
        #[tokio::test]
        async fn a_failed_scan_in_a_pass_logs_its_cause_and_tells_no_client() {
            let mut h = harness();
            register_live(&h, M, "live", SearchMethod::Exact, "one");
            h.store.put_row(M, "k", doc("one"));
            h.store.fail_scans(M, true);
            let log = crate::network::handlers::auth::refusal_log::LogCapture::start(
                tracing::Level::WARN,
            );
            pass(&h).await;
            let line = log.one_line("a failed scan in a pass");
            assert!(
                line.contains("store scan failed: ") && line.contains("injected scan"),
                "{line}"
            );
            let answer = ask_exact(&h, None, status_open()).await;
            assert_eq!(answer.error.as_deref(), Some("store scan failed"));
            let line = log.one_line("a failed scan of a search asked once");
            assert!(
                line.contains("WARN") && line.contains("map=\"m\"") && line.contains("injected"),
                "{line}"
            );
            let told = told(&mut h, "live");
            assert_eq!(told, ["the live search could not be brought up to date"]);
        }

        /// TG-SRCH-002 (b): a panic in the search of a vector index is an error of that
        /// search, once and in a subscribe, and in a pass it ends one turn.
        #[tokio::test]
        async fn a_panic_in_the_search_of_a_vector_index_is_an_error_of_that_search() {
            const ERROR: &str = "the search could not be served: internal";
            let mut h = harness();
            let registry = h.index_factory.register_map(M);
            registry.add_vector_index("v", 2, topgun_core::vector::DistanceMetric::Cosine);
            h.store.put_row(M, "k", doc("one"));
            let semantic = |h: &Harness, id: &str| {
                changed(h, make_hybrid_sub_op(M, "", id), |payload| {
                    payload.methods = vec![WireSearchMethod::Semantic];
                    payload.query_vector = Some(wire_vector(&[1.0, 0.0]));
                })
            };
            let first = opened(&h, call(&h.svc, semantic(&h, "live")).await);
            assert_eq!(first.error, None);
            register_live(&h, M, "exact", SearchMethod::Exact, "one");

            let engine = Arc::clone(h.svc.hybrid_engine.get().unwrap());
            engine.vector_panic.store(true, Ordering::Relaxed);
            let answer = hybrid_resp(call(&h.svc, semantic(&h, "second")).await);
            assert_eq!(answer.error.as_deref(), Some(ERROR));
            let mut once = make_hybrid_search_op(M, "");
            if let Operation::HybridSearch { payload, .. } = &mut once {
                payload.methods = vec![WireSearchMethod::Semantic];
                payload.query_vector = Some(wire_vector(&[1.0, 0.0]));
            }
            let answer = hybrid_resp(call(&h.svc, once).await);
            assert_eq!(answer.error.as_deref(), Some(ERROR));

            let log = crate::network::handlers::auth::refusal_log::LogCapture::start(
                tracing::Level::ERROR,
            );
            pass(&h).await;
            let line = log.one_line("a panic on the blocking thread in a pass");
            assert!(line.contains("injected") && line.contains(ERROR), "{line}");
            let mut seen = BTreeSet::new();
            let mut errors = Vec::new();
            while let Ok(frame) = h.rx.try_recv() {
                match rmp_serde::from_slice::<Message>(frame.payload().expect("a message")).unwrap()
                {
                    Message::HybridSearchResp { payload } => {
                        errors.push((payload.request_id, payload.error.unwrap_or_default()));
                    }
                    Message::HybridSearchUpdate { payload } => {
                        seen.insert((payload.subscription_id, payload.key));
                    }
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
            let behind = "the live search could not be brought up to date";
            assert_eq!(errors, [("live".to_string(), behind.to_string())]);
            assert_eq!(seen, [("exact".to_string(), "k".to_string())].into());

            engine.vector_panic.store(false, Ordering::Relaxed);
            pass(&h).await;
            assert_eq!(told(&mut h, "live"), ["all []"]);
        }

        /// An embedding provider that does not answer.
        struct SilentProvider;

        #[async_trait]
        impl crate::service::domain::embedding::EmbeddingProvider for SilentProvider {
            async fn embed(
                &self,
                _text: &str,
            ) -> Result<Vec<f32>, crate::service::domain::embedding::EmbeddingError> {
                std::future::pending().await
            }
            fn dimension(&self) -> u16 {
                2
            }
            fn name(&self) -> &'static str {
                "silent"
            }
        }

        // --- TG-LIVE-002: the subscribe window of a live search ---

        /// One update frame of a live search, as the connection received it.
        #[derive(Debug, Clone)]
        struct Upd {
            sub: String,
            key: String,
            change: ChangeEventType,
            value: rmpv::Value,
        }

        /// Moves every update frame queued on the harness connection to `log`.
        fn drain(h: &mut Harness, log: &mut Vec<Upd>) {
            while let Ok(msg) = h.rx.try_recv() {
                let Some(bytes) = msg.payload() else {
                    continue;
                };
                match rmp_serde::from_slice::<Message>(bytes) {
                    Ok(Message::SearchUpdate { payload }) => log.push(Upd {
                        sub: payload.subscription_id,
                        key: payload.key,
                        change: payload.change_type,
                        value: payload.value,
                    }),
                    Ok(Message::HybridSearchUpdate { payload }) => log.push(Upd {
                        sub: payload.subscription_id,
                        key: payload.key,
                        change: payload.change_type,
                        value: payload.value.unwrap_or(rmpv::Value::Nil),
                    }),
                    _ => {}
                }
            }
        }

        fn updates_of<'a>(log: &'a [Upd], sub: &str) -> Vec<&'a Upd> {
            log.iter().filter(|u| u.sub == sub).collect()
        }

        /// The key set of one subscription's view, as the client builds it:
        /// the response replaces the rows, then every update of the
        /// subscription is applied in send order (an update sent before the
        /// response is held and applied after it, which ends in the same set).
        /// ENTER upserts, UPDATE changes only a key already present, LEAVE
        /// removes. In this harness the response is the call's return value,
        /// not a frame on the connection.
        fn view(response: &[String], log: &[Upd], sub: &str) -> BTreeSet<String> {
            let mut view: BTreeSet<String> = response.iter().cloned().collect();
            for update in updates_of(log, sub) {
                match update.change {
                    ChangeEventType::ENTER => {
                        view.insert(update.key.clone());
                    }
                    ChangeEventType::LEAVE => {
                        view.remove(&update.key);
                    }
                    ChangeEventType::UPDATE => {}
                }
            }
            view
        }

        /// The rows of one subscription's view with the text each record
        /// holds, built as [`view`] builds its keys. A row whose value holds
        /// no text reads as `<none>`.
        fn rows(response: &SearchRespPayload, log: &[Upd], sub: &str) -> BTreeMap<String, String> {
            let text = |value: &rmpv::Value| {
                value["text"]
                    .as_str()
                    .map_or_else(|| "<none>".to_string(), str::to_string)
            };
            let mut rows: BTreeMap<String, String> = response
                .results
                .iter()
                .map(|r| (r.key.clone(), text(&r.value)))
                .collect();
            for update in updates_of(log, sub) {
                match update.change {
                    ChangeEventType::ENTER => {
                        rows.insert(update.key.clone(), text(&update.value));
                    }
                    ChangeEventType::LEAVE => {
                        rows.remove(&update.key);
                    }
                    ChangeEventType::UPDATE => {
                        if let Some(row) = rows.get_mut(&update.key) {
                            *row = text(&update.value);
                        }
                    }
                }
            }
            rows
        }

        fn row_set<const N: usize>(rows: [(&str, &str); N]) -> BTreeMap<String, String> {
            rows.iter()
                .map(|(key, text)| ((*key).to_string(), format!("{TERM} {text}")))
                .collect()
        }

        /// Writes `key` through the store and waits until its batch has run.
        async fn write_batch(h: &Harness, key: &str, value: RecordValue) {
            let before = batches(h);
            let store = h.factory.get_or_create(M, hash_to_partition(key));
            store
                .put(
                    &KeyWriteToken::for_test(M, key),
                    key,
                    value,
                    CallerProvenance::Client,
                )
                .await
                .unwrap();
            assert!(
                within(|| batches(h) > before).await,
                "the batch of {key} ran"
            );
        }

        async fn clear_batch(h: &Harness) {
            let before = batches(h);
            h.observers
                .create_observer(M, 0)
                .expect("the search observer")
                .on_clear();
            assert!(
                within(|| batches(h) > before).await,
                "the clear's batch ran"
            );
        }

        /// What phase 2 of a batch does to the index, without its phase 3: the
        /// state a close meets when it runs between the two.
        fn index_only(h: &Harness, key: &str, text: &str) {
            let indexes = h.svc.indexes.read();
            let index = indexes.get(M).expect("the map's index");
            put(index, key, &make_rmpv_map(&[("text", text)]));
        }

        fn set<const N: usize>(keys: [&str; N]) -> BTreeSet<String> {
            keys.iter().map(|k| (*k).to_string()).collect()
        }

        fn text_sub(h: &Harness, sub_id: &str) -> Operation {
            let mut op = make_subscribe_op(M, TERM);
            if let Operation::SearchSubscribe { ctx, payload } = &mut op {
                ctx.connection_id = Some(h.conn);
                payload.subscription_id = sub_id.to_string();
            }
            op
        }

        fn hybrid_sub(h: &Harness, sub_id: &str) -> Operation {
            let mut op = make_hybrid_sub_op(M, TERM, sub_id);
            if let Operation::HybridSearchSubscribe { ctx, .. } = &mut op {
                ctx.connection_id = Some(h.conn);
            }
            op
        }

        fn text_resp(msg: Message) -> SearchRespPayload {
            match msg {
                Message::SearchResp { payload } => payload,
                other => panic!("unexpected message: {other:?}"),
            }
        }

        fn hybrid_keys(payload: &HybridSearchRespPayload) -> Vec<String> {
            payload.results.iter().map(|r| r.key.clone()).collect()
        }

        /// A one-shot full-text search, run once writes have stopped.
        async fn fresh_text(h: &Harness) -> BTreeSet<String> {
            keys(&search(&h.svc).await).into_iter().collect()
        }

        /// A one-shot fullText hybrid search, run once writes have stopped.
        async fn fresh_hybrid(h: &Harness) -> BTreeSet<String> {
            let resp = hybrid_resp(call(&h.svc, make_hybrid_search_op(M, TERM)).await);
            assert!(resp.error.is_none(), "{resp:?}");
            hybrid_keys(&resp).into_iter().collect()
        }

        fn batches(h: &Harness) -> u64 {
            h.svc.shared.batches.load(Ordering::SeqCst)
        }

        fn waiting(h: &Harness) -> u64 {
            h.svc.populations.waiting.load(Ordering::SeqCst)
        }

        fn started(h: &Harness) -> u64 {
            h.svc.populations.started.load(Ordering::SeqCst)
        }

        fn passes(h: &Harness) -> u64 {
            h.svc.notifier_passes.load(Ordering::SeqCst)
        }

        /// Waits up to two seconds for `cond`. Returns false when it did not
        /// hold by then: a write skipped for lack of a subscription starts no
        /// batch, so a test that waits for one must still reach its view
        /// assertion on a tree that skips it.
        async fn within(mut cond: impl FnMut() -> bool) -> bool {
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !cond() {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            true
        }

        async fn remove(h: &Harness, key: &str) {
            let store = h.factory.get_or_create(M, hash_to_partition(key));
            store
                .remove(
                    &KeyWriteToken::for_test(M, key),
                    key,
                    CallerProvenance::Client,
                )
                .await
                .unwrap();
        }

        async fn unsubscribe(h: &Harness, sub_id: &str) {
            let mut svc = Arc::clone(&h.svc);
            svc.call(make_unsubscribe_op(h.conn, sub_id))
                .await
                .expect("the search service answers");
        }

        fn force_population(h: &Harness) {
            h.svc
                .needs_population
                .entry(M.to_string())
                .or_insert_with(|| AtomicBool::new(false))
                .store(true, Ordering::Release);
        }

        /// A write made between the snapshot and the close reaches the
        /// view, and nothing of the subscription is sent before its close.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_write_in_the_window_reaches_the_subscriber() {
            let mut h = harness();
            store_rows(&h, 2);
            let mut hold = h.svc.subscribe_hold.arm("w1");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "w1"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;

            let before = batches(&h);
            write(&h, "x", &format!("{TERM} written in the window")).await;
            let ran = within(|| batches(&h) > before).await;
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            assert!(
                updates_of(&log, "w1").is_empty(),
                "no update of the subscription before its close: {log:?}"
            );
            hold.release();
            let resp = text_resp(task.await.unwrap());
            drain(&mut h, &mut log);

            let view = view(&keys(&resp), &log, "w1");
            assert_eq!(view, set(["s0", "s1", "x"]), "{resp:?} {log:?}");
            assert_eq!(view, fresh_text(&h).await);
            assert!(ran, "the write's batch ran while the subscribe was held");
        }

        /// A remove made between the snapshot and the close takes the
        /// key out of the view.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_remove_in_the_window_leaves_the_view() {
            let mut h = harness();
            store_rows(&h, 2);
            h.store
                .put_row(M, "y", doc(&format!("{TERM} to be removed")));
            let mut hold = h.svc.subscribe_hold.arm("r1");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "r1"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;

            let before = batches(&h);
            remove(&h, "y").await;
            let ran = within(|| batches(&h) > before).await;
            hold.release();
            let resp = text_resp(task.await.unwrap());
            assert!(
                keys(&resp).contains(&"y".to_string()),
                "precondition: the snapshot holds y: {resp:?}"
            );
            let mut log = Vec::new();
            drain(&mut h, &mut log);

            let view = view(&keys(&resp), &log, "r1");
            assert!(!view.contains("y"), "{view:?} {log:?}");
            assert_eq!(view, fresh_text(&h).await);
            assert!(ran, "the remove's batch ran while the subscribe was held");
        }

        /// A write that is both in the snapshot and captured gives one
        /// UPDATE and no ENTER.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_write_in_both_snapshot_and_capture_is_idempotent() {
            let mut h = harness();
            store_rows(&h, 2);
            let mut hold = h.svc.pre_snapshot_hold.arm("b1");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "b1"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;

            let before = batches(&h);
            write(&h, "x", &format!("{TERM} in both")).await;
            let ran = within(|| batches(&h) > before).await;
            hold.release();
            let resp = text_resp(task.await.unwrap());
            assert!(keys(&resp).contains(&"x".to_string()), "{resp:?}");
            let mut log = Vec::new();
            drain(&mut h, &mut log);

            let changes: Vec<ChangeEventType> = updates_of(&log, "b1")
                .into_iter()
                .filter(|u| u.key == "x")
                .map(|u| u.change.clone())
                .collect();
            assert_eq!(changes, vec![ChangeEventType::UPDATE], "{log:?}");
            let view = view(&keys(&resp), &log, "b1");
            assert!(view.contains("x"));
            assert_eq!(view, fresh_text(&h).await);
            assert!(ran, "the write's batch ran while the subscribe was held");
        }

        /// A clear made between the snapshot and the close empties the
        /// view.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_clear_in_the_window_empties_the_view() {
            let mut h = harness();
            store_rows(&h, 2);
            let mut hold = h.svc.subscribe_hold.arm("c1");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "c1"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;

            let before = batches(&h);
            let observer = h
                .observers
                .create_observer(M, 0)
                .expect("the search observer");
            observer.on_clear();
            let ran = within(|| batches(&h) > before).await;
            hold.release();
            let resp = text_resp(task.await.unwrap());
            assert!(!resp.results.is_empty(), "precondition: {resp:?}");
            let mut log = Vec::new();
            drain(&mut h, &mut log);

            let fresh = fresh_text(&h).await;
            assert!(fresh.is_empty(), "{fresh:?}");
            assert_eq!(view(&keys(&resp), &log, "c1"), fresh, "{log:?}");
            assert!(ran, "the clear's batch ran while the subscribe was held");
        }

        /// A write skipped before the first registration, after the scan
        /// of an in-flight population, is in the snapshot: the subscribe does
        /// not accept that population and populates once more.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_skipped_write_before_registration_is_in_the_snapshot() {
            let mut h = harness();
            store_rows(&h, 2);
            let mut p0 = h.svc.populations.swap_hold.arm(M);
            // Read before the one-shot, which waits for its own population.
            let before = waiting(&h);
            let svc = Arc::clone(&h.svc);
            let one_shot = tokio::spawn(async move { search(&svc).await });
            p0.wait_reached().await;
            // A hold fires once, and P0 has taken its gate: arm it for P1.
            let mut p1 = h.svc.populations.swap_hold.arm(M);

            write(&h, "x", &format!("{TERM} skipped")).await;
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "k1"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            eventually("the subscribe waits for P0", || waiting(&h) >= before + 2).await;
            p0.release();
            let one = one_shot.await.unwrap();
            assert!(
                !keys(&one).contains(&"x".to_string()),
                "precondition: P0's index lacks x: {one:?}"
            );
            p1.wait_reached().await;
            p1.release();
            let resp = text_resp(task.await.unwrap());
            let mut log = Vec::new();
            drain(&mut h, &mut log);

            let view = view(&keys(&resp), &log, "k1");
            assert!(view.contains("x"), "{view:?} {log:?}");
            assert_eq!(view, fresh_text(&h).await);
        }

        /// `TG-READ-001`: a write applied to the old index while a
        /// population runs is replayed onto the population's index at the
        /// swap.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_population_during_subscribe_keeps_writes_indexed_meanwhile() {
            let mut h = harness();
            store_rows(&h, 2);
            let first = text_resp(call(&h.svc, text_sub(&h, "p1")).await);
            assert!(first.error.is_none(), "{first:?}");
            force_population(&h);
            let mut hold = h.svc.populations.swap_hold.arm(M);
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "p2"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;

            let before = batches(&h);
            write(&h, "x", &format!("{TERM} during the population")).await;
            eventually("the batch applies x to the old index", || {
                old_index_has(&h, "x") && batches(&h) > before
            })
            .await;
            hold.release();
            let resp = text_resp(task.await.unwrap());
            assert!(
                old_index_has(&h, "x"),
                "the swapped-in index must hold the replayed write"
            );
            let mut log = Vec::new();
            drain(&mut h, &mut log);

            let view = view(&keys(&resp), &log, "p2");
            assert!(view.contains("x"), "{view:?} {log:?}");
            assert_eq!(view, fresh_text(&h).await);
        }

        /// `TG-SRCH-001`: events that were still queued when a later write was
        /// skipped for lack of a subscription change neither the rows nor the
        /// index of a search that is opened before their batch runs: both hold
        /// them already, and nothing would ever correct them.
        ///
        /// The clock is paused, so no batch runs before the first sleep. The
        /// text of `both` matches in both writes, so an old event shows in its
        /// record; the other keys show in the hits.
        #[tokio::test(start_paused = true)]
        async fn queued_events_older_than_a_skipped_write_change_nothing() {
            let mut h = harness();
            store_rows(&h, 1);
            let first = text_resp(call(&h.svc, text_sub(&h, "a")).await);
            assert_eq!(keys(&first), vec!["s0"]);
            let before = batches(&h);
            write(&h, "both", &format!("{TERM} old")).await;
            write(&h, "left", &format!("{TERM} old")).await;
            write(&h, "came", "nothing").await;
            write(&h, "back", &format!("{TERM} old")).await;
            remove(&h, "back").await;
            unsubscribe(&h, "a").await;
            write(&h, "both", &format!("{TERM} new")).await;
            write(&h, "left", "nothing").await;
            write(&h, "came", &format!("{TERM} new")).await;
            write(&h, "back", &format!("{TERM} new")).await;

            let resp = text_resp(call(&h.svc, text_sub(&h, "b")).await);
            let want = row_set([
                ("both", "new"),
                ("came", "new"),
                ("back", "new"),
                ("s0", "stored 0"),
            ]);
            assert_eq!(rows(&resp, &[], ""), want, "the first answer");
            assert_eq!(batches(&h), before, "precondition: no batch has run");
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(batches(&h), before + 4, "every key's batch has run");
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            assert_eq!(rows(&resp, &log, "b"), want, "the live rows: {log:?}");
            assert_eq!(
                rows(&search(&h.svc).await, &[], ""),
                want,
                "a fresh search of the same index"
            );

            // Later writes of the same observers are served as ever.
            write(&h, "both", &format!("{TERM} later")).await;
            write(&h, "came", "nothing").await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            drain(&mut h, &mut log);
            assert_eq!(
                rows(&resp, &log, "b"),
                row_set([("both", "later"), ("back", "new"), ("s0", "stored 0")]),
                "{log:?}"
            );
        }

        /// An observer attached to the service whose own batches never run, so
        /// that a test runs them itself, between two statements of a writer,
        /// a subscribe or a population.
        fn observer_by_hand(h: &Harness) -> SearchMutationObserver {
            let config = SearchConfig {
                batch_interval_ms: 1_000_000,
                batch_flush_threshold: 100,
            };
            attached_observer(h, config)
        }

        fn attached_observer(h: &Harness, config: SearchConfig) -> SearchMutationObserver {
            let (observer, link) = SearchMutationObserver::new(
                M.to_string(),
                Arc::clone(&h.svc.registry),
                Arc::clone(&h.svc.hybrid_registry),
                Arc::clone(&h.svc.indexes),
                Arc::clone(&h.svc.connection_registry),
                config,
                Arc::clone(&h.svc.needs_population),
            );
            h.svc.spawn_hybrid_notifier(link);
            observer
        }

        /// Drops the copies that searches have read into memory: a row written
        /// past the record store would stand behind them.
        fn forget_resident(h: &Harness) {
            for store in h.factory.get_all_for_map(M) {
                store.evict_all(false);
            }
        }

        /// A write (`None`: a remove) up to the raise of the generation, as a
        /// store makes it, and the event it would queue.
        fn write_by_hand(
            h: &Harness,
            observer: &SearchMutationObserver,
            key: &str,
            text: Option<&str>,
        ) -> MutationEvent {
            let op = if let Some(text) = text {
                let row = doc(&format!("{TERM} {text}"));
                let written = Arc::new(WrittenValue::of(&row));
                h.store.put_row(M, key, row);
                IndexOp::Index {
                    key: key.to_string(),
                    written,
                }
            } else {
                h.store.delete_row(M, key);
                IndexOp::Remove {
                    key: key.to_string(),
                }
            };
            forget_resident(h);
            MutationEvent {
                map_name: M.to_string(),
                generation: observer.note_write(),
                op,
            }
        }

        fn clear_by_hand(observer: &SearchMutationObserver) -> MutationEvent {
            MutationEvent {
                map_name: M.to_string(),
                generation: observer.note_write(),
                op: IndexOp::Clear,
            }
        }

        fn batch_by_hand(
            h: &Harness,
            observer: &SearchMutationObserver,
            batch: Vec<MutationEvent>,
        ) {
            assert!(try_batch(h, observer, batch).is_ok(), "the batch failed");
        }

        fn try_batch(
            h: &Harness,
            observer: &SearchMutationObserver,
            batch: Vec<MutationEvent>,
        ) -> Result<(), FailedBatch> {
            process_batch(
                batch,
                &h.svc.registry,
                &h.svc.indexes,
                &h.svc.connection_registry,
                &observer.link,
            )
        }

        // --- TG-SRCH-003 (e): what an index holds, and a batch that fails ---

        /// Sets the fault of every index write on this thread and returns how
        /// many writes the last one has hit. The batches of a
        /// `current_thread` test run on the test's thread.
        fn fault(next: Option<WriteFault>) -> u64 {
            WRITE_FAULT.replace((next, 0)).1
        }

        fn segments(h: &Harness) -> usize {
            let indexes = h.svc.indexes.read();
            let index = &indexes.get(M).expect("the map's index").index;
            index.searchable_segments().unwrap().len()
        }

        /// A batch ends its writer only after the merge it has started, so many
        /// small ones leave few segments, and it loses no record.
        #[tokio::test]
        async fn a_thousand_batches_leave_few_segments_and_every_record() {
            let h = harness();
            let observer = observer_by_hand(&h);
            // Populated, so that the search below reads what the batches wrote.
            text_resp(call(&h.svc, text_sub(&h, "s")).await);
            for i in 0..1_000 {
                let write = write_by_hand(&h, &observer, &format!("k{i}"), Some("once"));
                batch_by_hand(&h, &observer, vec![write]);
            }
            let again = write_by_hand(&h, &observer, "k0", Some("twice"));
            batch_by_hand(&h, &observer, vec![again]);
            let gone = write_by_hand(&h, &observer, "k1", None);
            batch_by_hand(&h, &observer, vec![gone]);

            assert!(segments(&h) < 30, "{} segments", segments(&h));
            let options = SearchOptions {
                limit: Some(2_000),
                ..SearchOptions::default()
            };
            let found = |text: &str| -> BTreeSet<String> {
                h.svc
                    .search_current_index(M, text, &options)
                    .into_iter()
                    .map(|doc| doc.key)
                    .collect()
            };
            assert_eq!(found("twice"), set(["k0"]));
            let once: BTreeSet<_> = (2..1_000).map(|i| format!("k{i}")).collect();
            assert_eq!(found("once"), once);
        }

        /// Queues a write of `text` (`None`: a remove) as the store's observer
        /// does; the observer's own task runs the batch.
        fn queue_doc(
            h: &Harness,
            observer: &SearchMutationObserver,
            key: &str,
            text: Option<&str>,
        ) {
            let mut event = write_by_hand(h, observer, key, text);
            if let (Some(text), IndexOp::Index { written, .. }) = (text, &mut event.op) {
                let row = doc(text);
                *written = Arc::new(WrittenValue::of(&row));
                h.store.put_row(M, key, row);
            }
            assert!(!observer.skip_write());
            observer.event_tx.try_send(event).unwrap();
        }

        /// While no index can be written its live searches get nothing. Once it
        /// can they get every write, a LEAVE too, without another write, and the
        /// log has one line for each time it stopped.
        #[tokio::test]
        async fn a_batch_that_fails_is_tried_again_and_loses_nothing() {
            for kind in [WriteFault::Make, WriteFault::Commit, WriteFault::Panic] {
                let mut h = harness();
                store_rows(&h, 2);
                h.index_factory.register_map(M);
                let resp = text_resp(call(&h.svc, text_sub(&h, "t")).await);
                let hybrid = opened(&h, call(&h.svc, hybrid_sub(&h, "h")).await);
                let observer = attached_observer(&h, SearchConfig::default());
                let mut log = Vec::new();

                let lines = crate::network::handlers::auth::refusal_log::LogCapture::start(
                    tracing::Level::WARN,
                );
                fault(Some(kind));
                queue_doc(&h, &observer, "x", Some("alpha new"));
                queue_doc(&h, &observer, "y", Some("alpha old"));
                queue_doc(&h, &observer, "s0", Some("nothing"));
                queue_doc(&h, &observer, "s1", None);
                queue_doc(&h, &observer, "gone", Some("alpha gone"));
                assert!(within(|| WRITE_FAULT.get().1 >= 1).await, "{kind:?}");
                // A later write of a key takes the place of the one that failed.
                queue_doc(&h, &observer, "y", Some("alpha newest"));
                queue_doc(&h, &observer, "gone", None);
                assert!(within(|| WRITE_FAULT.get().1 >= 2).await, "{kind:?}");
                drain(&mut h, &mut log);
                assert_eq!(log.len(), 0, "{kind:?}: {log:?}");
                let line = lines.one_line("two failed batches");
                assert!(
                    line.contains("ERROR") && line.contains("map=\"m\""),
                    "{line}"
                );
                assert!(line.contains("injected"), "{line}");

                fault(None);
                let want = row_set([("x", "new"), ("y", "newest")]);
                let healed = std::time::Instant::now();
                loop {
                    drain(&mut h, &mut log);
                    let keys = view(&hybrid_keys(&hybrid), &log, "h");
                    if rows(&resp, &log, "t") == want && keys == set(["x", "y"]) {
                        break;
                    }
                    assert!(
                        healed.elapsed() < Duration::from_secs(2),
                        "{kind:?}: {log:?}"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(rows(&search(&h.svc).await, &[], ""), want, "{kind:?}");

                fault(Some(kind));
                queue_doc(&h, &observer, "x", Some("nothing"));
                assert!(within(|| WRITE_FAULT.get().1 >= 1).await, "{kind:?}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                lines.one_line("a batch that fails after one that did not");
                fault(None);
            }
        }

        /// Segments that were not merged are no reason to write again.
        #[tokio::test]
        async fn a_merge_that_fails_leaves_the_batch_written() {
            let mut h = harness();
            store_rows(&h, 1);
            let resp = text_resp(call(&h.svc, text_sub(&h, "t")).await);
            fault(Some(WriteFault::Merge));
            write_batch(&h, "x", doc(&format!("{TERM} new"))).await;
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            let want = row_set([("s0", "stored 0"), ("x", "new")]);
            assert_eq!(rows(&resp, &log, "t"), want, "{log:?}");
            tokio::time::sleep(Duration::from_millis(1_200)).await;
            assert_eq!(fault(None), 1, "the batch was written again");
        }

        /// What a failing batch keeps has a bound, and then that of the queue
        /// counts: later events are refused there, none is lost that was taken.
        #[tokio::test(start_paused = true)]
        async fn a_failing_batch_takes_no_more_than_its_bound_from_the_queue() {
            let h = harness();
            text_resp(call(&h.svc, text_sub(&h, "t")).await);
            let observer = Arc::new(attached_observer(&h, SearchConfig::default()));
            let record = Record {
                value: doc("plain"),
                metadata: crate::storage::record::RecordMetadata::new(1_000, 64),
            };
            fault(Some(WriteFault::Make));
            for i in 0..25_000 {
                observer.on_put(&format!("k{i}"), &record, None, false);
                if i % 5_000 == 4_999 {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
            assert_eq!(observer.event_tx.capacity(), 0, "the queue is full");
            fault(None);
            tokio::time::sleep(Duration::from_secs(5)).await;
            let indexes = h.svc.indexes.read();
            assert_eq!(indexes.get(M).expect("an index").doc_count(), 20_000);
        }

        /// A batch that failed is tried once more at a shutdown, at once.
        #[tokio::test]
        async fn a_failed_batch_is_tried_once_more_at_a_shutdown() {
            let h = harness();
            text_resp(call(&h.svc, text_sub(&h, "t")).await);
            let observer = attached_observer(&h, SearchConfig::default());
            let record = Record {
                value: doc(TERM),
                metadata: crate::storage::record::RecordMetadata::new(1_000, 64),
            };
            fault(Some(WriteFault::Make));
            observer.on_put("x", &record, None, false);
            assert!(within(|| WRITE_FAULT.get().1 == 1).await);
            fault(None);
            assert!(!old_index_has(&h, "x"));
            let healed = std::time::Instant::now();
            observer.shutdown().await;
            assert!(old_index_has(&h, "x"));
            assert!(healed.elapsed() < Duration::from_millis(500), "it waited");
        }

        /// `TG-LIVE-002` with failing batches: random writes, removes, clears,
        /// batches (each may fail in each way), searches, subscribes and
        /// unsubscribes, some of them inside a population. Once the batches
        /// succeed, the live search shows what a fresh one finds.
        #[tokio::test]
        #[allow(clippy::too_many_lines)]
        async fn a_live_search_converges_whatever_fails_between() {
            use rand::rngs::SmallRng;
            use rand::{Rng, SeedableRng};

            const FAULTS: [Option<WriteFault>; 6] = [
                None,
                None,
                Some(WriteFault::Make),
                Some(WriteFault::Commit),
                Some(WriteFault::Merge),
                Some(WriteFault::Panic),
            ];
            let (mut failed, mut inside, mut refused, mut refills) = (0, 0, 0, 0);
            for seed in 0..1_000 {
                let mut rng = SmallRng::seed_from_u64(seed);
                let mut h = harness();
                store_rows(&h, rng.random_range(0..3));
                let observer = observer_by_hand(&h);
                let mut queue: Vec<MutationEvent> = Vec::new();
                let mut live: Option<(String, SearchRespPayload)> = None;
                let mut running: Option<(
                    crate::service::domain::query::DrainHoldHandle,
                    Option<String>,
                    tokio::task::JoinHandle<Message>,
                )> = None;
                for step in 0..rng.random_range(5..45) {
                    match rng.random_range(0..19) {
                        0..=4 => {
                            let key = ["s0", "s1", "a", "b"][rng.random_range(0..4)];
                            let event = if rng.random_ratio(1, 4) {
                                write_by_hand(&h, &observer, key, None)
                            } else {
                                write_by_hand(&h, &observer, key, Some(&format!("at {step}")))
                            };
                            if !observer.skip_write() {
                                queue.push(event);
                            }
                        }
                        5..=8 => {
                            // A part of what is queued, as a batch finds it.
                            let rest = queue.split_off(rng.random_range(0..=queue.len()));
                            if !queue.is_empty() {
                                fault(FAULTS[rng.random_range(0..FAULTS.len())]);
                                if let Err(kept) = try_batch(&h, &observer, queue) {
                                    failed += 1;
                                    queue = kept.events;
                                } else {
                                    queue = Vec::new();
                                }
                                fault(None);
                            }
                            queue.extend(rest);
                        }
                        9 if running.is_none() => {
                            // A one-shot search or a subscribe, held in the
                            // population it starts, if it starts one.
                            let sub = (live.is_none()).then(|| format!("sub{step}"));
                            let op = match &sub {
                                Some(id) => text_sub(&h, id),
                                None => make_search_op(M, TERM),
                            };
                            let mut hold = h.svc.populations.swap_hold.arm(M);
                            let svc = Arc::clone(&h.svc);
                            let task = tokio::spawn(async move { call(&svc, op).await });
                            eventually(&format!("a search, seed {seed}, step {step}"), || {
                                hold.is_reached() || task.is_finished()
                            })
                            .await;
                            inside += u32::from(!task.is_finished());
                            running = Some((hold, sub, task));
                        }
                        10 => {
                            if let Some((mut hold, sub, task)) = running.take() {
                                // The population may fail in its replay.
                                fault(FAULTS[rng.random_range(0..FAULTS.len())]);
                                hold.release();
                                let what = format!("an answer, seed {seed}, step {step}");
                                let resp = text_resp(bounded(&what, task).await.unwrap());
                                fault(None);
                                refused += u32::from(resp.error.is_some());
                                live = live
                                    .or(sub.filter(|_| resp.error.is_none()).map(|id| (id, resp)));
                            }
                        }
                        11 => {
                            if let Some((id, _)) = live.take() {
                                unsubscribe(&h, &id).await;
                            }
                        }
                        12 => {
                            for key in ["s0", "s1", "a", "b"] {
                                h.store.delete_row(M, key);
                            }
                            forget_resident(&h);
                            queue.push(clear_by_hand(&observer));
                        }
                        13.. if running.is_none() && can_refill(&h) => {
                            // Filled again, and a search meanwhile.
                            wear_out(&h);
                            let mut hold = h.svc.populations.swap_hold.arm(M);
                            h.svc.populations.refill(M);
                            eventually(&format!("a refill, seed {seed}, step {step}"), || {
                                hold.is_reached()
                            })
                            .await;
                            refills += 1;
                            let (svc, op) = (Arc::clone(&h.svc), make_search_op(M, TERM));
                            let task = tokio::spawn(async move { call(&svc, op).await });
                            running = Some((hold, None, task));
                        }
                        _ => {}
                    }
                }
                if let Some((mut hold, sub, task)) = running.take() {
                    hold.release();
                    let what = format!("the last answer, seed {seed}");
                    let resp = text_resp(bounded(&what, task).await.unwrap());
                    assert!(resp.error.is_none(), "seed {seed}");
                    live = live.or(sub.map(|id| (id, resp)));
                }
                if !queue.is_empty() {
                    batch_by_hand(&h, &observer, queue);
                }
                let mut log = Vec::new();
                drain(&mut h, &mut log);
                let what = format!("a fresh search, seed {seed}");
                let fresh = rows(&bounded(&what, search(&h.svc)).await, &[], "");
                let stored: BTreeMap<_, _> = ["s0", "s1", "s2", "a", "b"]
                    .into_iter()
                    .filter_map(|key| match h.store.row(M, key)? {
                        RecordValue::Lww { value, .. } => Some((
                            key.to_string(),
                            value_to_rmpv(&value)["text"].as_str()?.to_string(),
                        )),
                        _ => None,
                    })
                    .collect();
                assert_eq!(fresh, stored, "seed {seed}: a fresh search");
                if let Some((id, resp)) = live {
                    assert_eq!(rows(&resp, &log, &id), stored, "seed {seed}: {log:?}");
                }
            }
            // The scenes did what they are for.
            assert!(
                failed > 300 && inside > 500 && refused > 30 && refills > 150,
                "{failed} failed batches, {inside} operations inside a population, {refused} refused, \
                 {refills} refills"
            );
        }

        /// At most four maps are read into an index at a time, and the searches
        /// of the others get their answer after them.
        #[tokio::test(flavor = "multi_thread")]
        async fn at_most_four_populations_run_at_a_time() {
            let h = harness();
            let maps: Vec<String> = (0..6).map(|i| format!("map{i}")).collect();
            for map in &maps {
                h.store.put_row(map, "k", doc(TERM));
            }
            h.store.close_gate();
            let searches: Vec<_> = maps
                .iter()
                .map(|map| {
                    let (svc, op) = (Arc::clone(&h.svc), make_search_op(map, TERM));
                    tokio::spawn(async move { text_resp(call(&svc, op).await) })
                })
                .collect();
            eventually("six populations are asked for", || started(&h) == 6).await;
            eventually("four of them scan", || h.store.parked() == 4).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(h.store.parked(), 4, "the others wait");
            h.store.open_gate();
            for search in searches {
                assert_eq!(keys(&search.await.unwrap()), vec!["k"]);
            }
        }

        /// The entries by name of a map that searches leave behind.
        fn left_behind(h: &Harness) -> [usize; 5] {
            [
                h.svc.populations.states.lock().len(),
                h.svc.shared.generations.len(),
                h.svc.needs_population.len(),
                h.svc.shared.replay.lock().len(),
                h.svc.indexes.read().len(),
            ]
        }

        /// A caller chooses the name it searches, so a name without a record
        /// leaves no index and no entry, also when its population fails.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_search_of_a_name_without_a_record_leaves_nothing() {
            let h = harness();
            for i in 0..100_000 {
                let resp = call(&h.svc, make_search_op(&format!("none{i}"), TERM)).await;
                assert!(text_resp(resp).error.is_none());
            }
            assert_eq!(left_behind(&h), [0; 5]);
            h.store.fail_scans("broken", true);
            let resp = call(&h.svc, make_search_op("broken", TERM)).await;
            assert!(text_resp(resp).error.is_some());
            assert_eq!(left_behind(&h), [0; 5]);
        }

        /// The counter of writes stays while an observer holds it, whatever it
        /// says. With another one in its place the write below would count for
        /// nothing, and an index without it would pass for complete.
        #[tokio::test]
        async fn a_search_of_an_empty_map_keeps_the_counter_its_writes_raise() {
            for from_zero in [true, false] {
                let h = harness();
                let observer = observer_by_hand(&h);
                write_by_hand(&h, &observer, "x", None);
                if from_zero {
                    let counter = observer.generation.get().expect("raised above");
                    counter.store(0, Ordering::SeqCst);
                }
                assert!(keys(&search(&h.svc).await).is_empty());

                store_rows(&h, 1);
                force_population(&h);
                let mut hold = h.svc.populations.swap_hold.arm(M);
                let svc = Arc::clone(&h.svc);
                let overlapped = tokio::spawn(async move { search(&svc).await });
                hold.wait_reached().await;
                // Before the writer sets the flag: the counter alone says it.
                write_by_hand(&h, &observer, "x", Some("x"));
                hold.release();
                assert_eq!(keys(&overlapped.await.unwrap()), vec!["s0"]);
                assert_eq!(keys(&search(&h.svc).await), vec!["s0", "x"], "{from_zero}");
            }
        }

        /// A write made while the population of an empty map runs is found, once
        /// and live, whether its batch runs before the swap or after it.
        #[tokio::test]
        async fn a_write_during_the_population_of_an_empty_map_is_found() {
            for batch_first in [true, false] {
                let mut h = harness();
                let observer = observer_by_hand(&h);
                let mut hold = h.svc.populations.swap_hold.arm(M);
                let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "e"));
                let task = tokio::spawn(async move { call(&svc, op).await });
                hold.wait_reached().await;
                let mut write = Some(write_by_hand(&h, &observer, "x", Some("x")));
                if batch_first {
                    batch_by_hand(&h, &observer, write.take().into_iter().collect());
                }
                hold.release();
                let resp = text_resp(task.await.unwrap());
                if let Some(write) = write {
                    batch_by_hand(&h, &observer, vec![write]);
                }
                let mut log = Vec::new();
                drain(&mut h, &mut log);
                let want = row_set([("x", "x")]);
                assert_eq!(rows(&resp, &log, "e"), want, "{batch_first}: {log:?}");
                assert!(old_index_has(&h, "x"));
                assert_eq!(rows(&search(&h.svc).await, &[], ""), want);
            }
        }

        /// A panic while the live searches are told of a batch ends that alone:
        /// the batch is not written again, it is logged, and the later writes
        /// arrive.
        #[tokio::test]
        async fn a_panic_in_a_notification_does_not_end_the_batches_of_the_map() {
            let mut h = harness();
            store_rows(&h, 1);
            let resp = text_resp(bounded("a subscribe", call(&h.svc, text_sub(&h, "t"))).await);
            let observer = attached_observer(&h, SearchConfig::default());
            let lines = crate::network::handlers::auth::refusal_log::LogCapture::start(
                tracing::Level::WARN,
            );
            fault(Some(WriteFault::Notify));
            queue_doc(&h, &observer, "x", Some("alpha missed"));
            assert!(within(|| batches(&h) == 1).await, "the batch did not end");
            fault(None);
            let line = lines.one_line("one panic");
            assert!(
                line.contains("ERROR") && line.contains("map=\"m\""),
                "{line}"
            );
            assert!(line.contains("injected"), "{line}");

            queue_doc(&h, &observer, "y", Some("alpha later"));
            assert!(within(|| batches(&h) == 2).await, "the task is gone");
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            let want = row_set([("s0", "stored 0"), ("y", "later")]);
            assert_eq!(rows(&resp, &log, "t"), want, "{log:?}");
            // Written all the same.
            assert!(old_index_has(&h, "x"));
        }

        /// An event that finds the queue full is not lost to a later search: that
        /// one reads the map from the store.
        #[tokio::test]
        async fn a_search_finds_what_a_full_queue_refused() {
            for case in ["write", "remove", "clear"] {
                let h = harness();
                store_rows(&h, 1);
                text_resp(bounded("a subscribe", call(&h.svc, text_sub(&h, "t"))).await);
                let observer = attached_observer(&h, SearchConfig::default());
                let filler = Record {
                    value: doc("plain"),
                    metadata: crate::storage::record::RecordMetadata::new(1_000, 64),
                };
                // The observer's task does not run before this one waits.
                while observer.event_tx.capacity() > 0 {
                    observer.on_put("filler", &filler, None, false);
                }
                assert!(h
                    .svc
                    .needs_population
                    .get(M)
                    .is_none_or(|flag| !flag.load(Ordering::SeqCst)));
                let want = match case {
                    "write" => {
                        h.store.put_row(M, "x", doc(TERM));
                        let record = Record {
                            value: doc(TERM),
                            ..filler
                        };
                        observer.on_put("x", &record, None, false);
                        vec!["s0", "x"]
                    }
                    "remove" => {
                        h.store.delete_row(M, "s0");
                        observer.on_remove_key("s0", false);
                        vec![]
                    }
                    _ => {
                        h.store.delete_row(M, "s0");
                        observer.on_clear();
                        vec![]
                    }
                };
                forget_resident(&h);
                eventually("the queue is empty", || {
                    observer.event_tx.capacity() == 10_000
                })
                .await;
                assert_eq!(found(&h).await, want, "{case}");
                // A search leaves out a hit without a record, so the index tells.
                assert_eq!(old_index_has(&h, "s0"), case == "write", "{case}");
            }
        }

        /// Awaits `part` for at most 20 seconds: a test that would hang fails.
        async fn bounded<T>(what: &str, part: impl std::future::Future<Output = T>) -> T {
            let done = tokio::time::timeout(Duration::from_secs(20), part).await;
            done.unwrap_or_else(|_| panic!("timed out: {what}"))
        }

        /// The keys a search finds.
        async fn found(h: &Harness) -> Vec<String> {
            keys(&bounded("a search", search(&h.svc)).await)
        }

        /// Whether `refill` starts one after `wear_out`: an index over an empty
        /// map has no segment, and a population that runs keeps it from starting.
        fn can_refill(h: &Harness) -> bool {
            let indexes = h.svc.indexes.read();
            indexes.get(M).is_some_and(|index| index.segments() > 0)
                && !h.svc.shared.replay.lock().contains_key(M)
        }

        /// Makes the next `refill` find too many segments.
        fn wear_out(h: &Harness) {
            let indexes = h.svc.indexes.read();
            let index = indexes.get(M).expect("the map's index");
            index.refill_above.store(0, Ordering::SeqCst);
        }

        fn refill_above(h: &Harness) -> usize {
            let indexes = h.svc.indexes.read();
            let index = indexes.get(M).expect("the map's index");
            index.refill_above.load(Ordering::SeqCst)
        }

        /// A key that is in the index of `M` and not in its store: once it is
        /// gone, another index is in its place.
        fn plant(h: &Harness) {
            let indexes = h.svc.indexes.read();
            let index = indexes.get(M).expect("the map's index");
            put(index, "old", &make_rmpv_map(&[("text", TERM)]));
        }

        /// An index with too many segments is filled again behind its searches:
        /// they are answered meanwhile, get every write and never wait for it.
        #[tokio::test]
        async fn an_index_of_too_many_segments_is_filled_again_behind_its_searches() {
            let mut h = harness();
            store_rows(&h, 1);
            let observer = observer_by_hand(&h);
            let resp = text_resp(bounded("a subscribe", call(&h.svc, text_sub(&h, "t"))).await);
            // Its own segments do not count.
            assert_eq!(refill_above(&h), segments(&h) + MAX_ADDED_SEGMENTS);
            plant(&h);
            let count = segments(&h);
            h.svc.indexes.read()[M]
                .refill_above
                .store(count, Ordering::SeqCst);
            let batch = |key: &str| {
                let write = write_by_hand(&h, &observer, key, Some(key));
                batch_by_hand(&h, &observer, vec![write]);
            };
            // `count` segments are not too many, one more is. The batch wakes
            // the notifier, which looks.
            h.svc.shared.mark_dirty(M);
            assert!(within(|| passes(&h) == 1).await);
            assert_eq!(started(&h), 1);
            let mut hold = h.svc.populations.swap_hold.arm(M);
            batch("a");
            hold.wait_reached().await;
            assert_eq!(started(&h), 2);
            assert_eq!(refill_above(&h), segments(&h) + MAX_ADDED_SEGMENTS);

            // Meanwhile: a search does not wait, a write arrives, no second one
            // is started.
            assert_eq!(found(&h).await, vec!["a", "s0"]);
            batch("b");
            assert_eq!(found(&h).await, vec!["a", "b", "s0"]);
            assert!(old_index_has(&h, "old"), "answered by another index");
            wear_out(&h);
            let before = passes(&h);
            h.svc.shared.mark_dirty(M);
            assert!(within(|| passes(&h) > before).await);
            assert_eq!(started(&h), 2);

            hold.release();
            assert!(within(|| !old_index_has(&h, "old")).await, "not replaced");
            assert_eq!(refill_above(&h), segments(&h) + MAX_ADDED_SEGMENTS);
            batch("c");
            assert_eq!(found(&h).await, vec!["a", "b", "c", "s0"]);
            assert_eq!(started(&h), 2, "a search populated once more");
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            let want = row_set([("s0", "stored 0"), ("a", "a"), ("b", "b"), ("c", "c")]);
            assert_eq!(rows(&resp, &log, "t"), want, "{log:?}");
        }

        /// A filling that fails leaves the index as it was and is no error of a
        /// search; the next batches do not start it again.
        #[tokio::test]
        async fn a_failed_refill_is_not_started_again_by_each_batch() {
            let h = harness();
            store_rows(&h, 1);
            let observer = observer_by_hand(&h);
            text_resp(bounded("a subscribe", call(&h.svc, text_sub(&h, "t"))).await);
            h.store.fail_scans(M, true);
            wear_out(&h);
            for i in 1..=3 {
                let write = write_by_hand(&h, &observer, &format!("k{i}"), Some("x"));
                batch_by_hand(&h, &observer, vec![write]);
                assert!(within(|| passes(&h) == i).await);
                assert!(within(|| h.svc.shared.replay.lock().is_empty()).await);
            }
            assert_eq!(started(&h), 2);
            let resp = bounded("a search", search(&h.svc)).await;
            assert!(resp.error.is_none(), "{resp:?}");
            assert_eq!(keys(&resp), vec!["k1", "k2", "k3", "s0"]);
        }

        /// A search that needs a population does not wait for a filling that runs,
        /// and that one, which is the older, no longer takes the index's place.
        /// The search finds a write that was skipped, before the filling or
        /// during it.
        #[tokio::test]
        async fn a_population_takes_the_place_of_a_running_refill() {
            for skipped_first in [true, false] {
                let h = harness();
                store_rows(&h, 1);
                let observer = observer_by_hand(&h);
                text_resp(bounded("a subscribe", call(&h.svc, text_sub(&h, "t"))).await);
                unsubscribe(&h, "t").await;
                let skip = || {
                    write_by_hand(&h, &observer, "x", Some("x"));
                    assert!(observer.skip_write());
                };
                if skipped_first {
                    skip();
                }
                wear_out(&h);
                let mut hold = h.svc.populations.swap_hold.arm(M);
                h.svc.populations.refill(M);
                hold.wait_reached().await;
                if !skipped_first {
                    skip();
                }
                assert_eq!(found(&h).await, vec!["s0", "x"], "{skipped_first}");
                assert_eq!(started(&h), 3);

                hold.release();
                // The refill has nothing left to wait for.
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(found(&h).await, vec!["s0", "x"], "{skipped_first}");
                assert_eq!(started(&h), 3);
            }
        }

        /// Refills take one place at a time, so searches keep three, and one that
        /// lost its map to a population while it waited reads nothing.
        #[tokio::test]
        async fn refills_leave_three_places_to_searches() {
            let h = harness();
            for i in 0..6 {
                h.store.put_row(&format!("map{i}"), "k", doc(TERM));
            }
            let ask = |i: usize| {
                let (svc, op) = (Arc::clone(&h.svc), make_search_op(&format!("map{i}"), TERM));
                tokio::spawn(async move { keys(&text_resp(call(&svc, op).await)) })
            };
            for i in 0..3 {
                bounded("a search", ask(i)).await.unwrap();
            }
            h.store.close_gate();
            for i in 0..3 {
                let map = format!("map{i}");
                h.svc.indexes.read()[&map]
                    .refill_above
                    .store(0, Ordering::SeqCst);
                h.svc.populations.refill(&map);
            }
            eventually("a refill scans", || h.store.parked() == 1).await;
            // The map of the last refill, which still waits, needs a population.
            h.svc
                .needs_population
                .entry("map2".to_string())
                .or_insert_with(|| AtomicBool::new(false))
                .store(true, Ordering::SeqCst);
            let searches = [ask(2), ask(3), ask(4), ask(5)];
            eventually("three searches scan", || h.store.parked() == 4).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(h.store.parked(), 4, "the others wait");
            h.store.open_gate();
            for search in searches {
                assert_eq!(bounded("a search", search).await.unwrap(), vec!["k"]);
            }
            eventually("the refills end", || {
                h.svc.populations.refill_permit.available_permits() == 1
                    && h.svc.populations.permits.available_permits() == MAX_POPULATIONS
                    && h.svc.shared.replay.lock().is_empty()
            })
            .await;
            let scans = [0, 1, 2].map(|i| h.store.scans(&format!("map{i}")));
            assert_eq!(scans, [2, 2, 2], "a refill without its map read it");
        }

        /// A refill whose place a population has taken leaves the log to that one,
        /// however many writes it holds: they would be missing from its index.
        #[tokio::test]
        async fn a_displaced_refill_takes_no_writes_from_the_population() {
            let h = harness();
            store_rows(&h, 1);
            let observer = observer_by_hand(&h);
            text_resp(bounded("a subscribe", call(&h.svc, text_sub(&h, "t"))).await);
            wear_out(&h);
            h.store.close_gate();
            h.svc.populations.refill(M);
            eventually("the refill scans", || h.store.parked() == 1).await;
            // The population waits behind all places and then behind this test,
            // so its log is still whole when the refill has ended.
            let taken = h.svc.populations.permits.try_acquire_many(3).unwrap();
            let pops = Arc::clone(&h.svc.populations);
            let ended = tokio::spawn(async move { pops.permits.acquire().await.unwrap().forget() });
            tokio::task::yield_now().await;
            force_population(&h);
            let svc = Arc::clone(&h.svc);
            let task = tokio::spawn(async move { search(&svc).await });
            eventually("a population starts", || h.svc.populations.in_flight(M)).await;
            let writes = (0..=MAX_MERGED_UNDER_LOCK)
                .map(|i| write_by_hand(&h, &observer, &format!("k{i}"), Some("x")))
                .collect();
            batch_by_hand(&h, &observer, writes);
            h.store.open_gate();
            bounded("the refill ends", ended).await.unwrap();
            let left = h.svc.shared.replay.lock().get(M).map(|log| log.ops.len());
            assert_eq!(left, Some(MAX_MERGED_UNDER_LOCK + 1));
            h.svc.populations.permits.add_permits(1);
            drop(taken);
            assert!(bounded("the search", task).await.unwrap().error.is_none());
            let indexes = h.svc.indexes.read();
            assert_eq!(indexes[M].doc_count(), MAX_MERGED_UNDER_LOCK as u64 + 2);
        }

        /// The writes made during a scan go into the new index before its swap,
        /// which holds the lock of all searches; a clear among them counts.
        #[tokio::test(flavor = "multi_thread")]
        async fn many_writes_during_a_scan_are_added_before_the_swap() {
            for cleared in [false, true] {
                let h = harness();
                store_rows(&h, 1);
                let observer = observer_by_hand(&h);
                h.store.close_gate();
                let mut hold = h.svc.populations.swap_hold.arm(M);
                let svc = Arc::clone(&h.svc);
                let task = tokio::spawn(async move { search(&svc).await });
                eventually("the scan has its rows", || h.store.parked() == 1).await;
                let mut batch = Vec::new();
                if cleared {
                    batch.push(clear_by_hand(&observer));
                }
                for i in 0..=MAX_MERGED_UNDER_LOCK {
                    batch.push(write_by_hand(&h, &observer, &format!("k{i}"), Some("x")));
                }
                batch_by_hand(&h, &observer, batch);
                h.store.open_gate();
                hold.wait_reached().await;
                let left = h.svc.shared.replay.lock().get(M).map(|log| log.ops.len());
                assert_eq!(left, Some(0));
                hold.release();
                let resp = bounded("the search", task).await.unwrap();
                assert!(resp.error.is_none());
                let indexes = h.svc.indexes.read();
                let all = MAX_MERGED_UNDER_LOCK + 1 + usize::from(!cleared);
                assert_eq!(indexes[M].doc_count(), all as u64, "{cleared}");
            }
        }

        /// How long a batch holds the lock that every search of the node waits
        /// for. By hand, in release:
        /// `cargo test --release -- --ignored --nocapture a_batch_holds`.
        #[tokio::test]
        #[ignore = "a time, so only in a release build, and it takes minutes"]
        async fn a_batch_holds_the_lock_for_a_short_time() {
            // (records in the index, bytes of a record, batches, records of a batch, limit)
            const SCENES: [(usize, usize, usize, usize, Option<u64>); 4] = [
                (1_000_000, 1_000, 1_000, 1, Some(250)),
                (1_000_000, 1_000, 1_000, 100, Some(250)),
                (0, 100_000, 1_000, 1, None),
                (0, 1_000_000, 1_000, 1, None),
            ];
            let text = |seed: usize, bytes: usize| {
                let words = (0..bytes / 7).map(|i| {
                    let word = (seed + 1)
                        .wrapping_mul(2_654_435_761)
                        .wrapping_add(i * i * 31);
                    format!("w{:05} ", word % 50_000)
                });
                words.collect::<String>()
            };
            for (records, bytes, batches, size, limit) in SCENES {
                let h = harness();
                let observer = observer_by_hand(&h);
                let index = TantivyMapIndex::new().unwrap();
                let docs = (0..records).map(|i| (format!("k{i}"), Some(text(i, bytes))));
                let filling = std::time::Instant::now();
                index.write(false, docs).unwrap();
                let filled = filling.elapsed();
                h.svc.indexes.write().insert(M.to_string(), index);
                let mut times = Vec::new();
                for batch in 0..batches {
                    // Every second record replaces one that is there.
                    let events = (0..size)
                        .map(|i| {
                            let at = batch * size + i;
                            let key = if at % 2 == 0 { at } else { records + at };
                            write_by_hand(&h, &observer, &format!("k{key}"), Some(&text(at, bytes)))
                        })
                        .collect();
                    let start = std::time::Instant::now();
                    batch_by_hand(&h, &observer, events);
                    times.push(start.elapsed());
                }
                times.sort();
                let at = |part: usize| times[times.len() * part / 100];
                println!(
                    "{records} records of {bytes} bytes (filled in {filled:?}), {batches} batches \
                     of {size}: mean {:?}, p50 {:?}, p95 {:?}, p99 {:?}, longest {:?}; {} segments",
                    times.iter().sum::<Duration>() / u32::try_from(batches).unwrap(),
                    at(50),
                    at(95),
                    at(99),
                    times[times.len() - 1],
                    segments(&h)
                );
                if let Some(limit) = limit {
                    assert!(times[times.len() - 1] <= Duration::from_millis(limit));
                }
            }
        }

        /// TG-SRCH-003 (e): a batch merges a segment with others of its size only, so one
        /// that has grown is not written again for every few single writes.
        #[test]
        fn a_batch_merges_segments_of_one_size() {
            fn sizes(index: &TantivyMapIndex) -> Vec<u32> {
                let searcher = index.reader.searcher();
                let mut sizes: Vec<_> = (searcher.segment_readers().iter())
                    .map(tantivy::SegmentReader::num_docs)
                    .collect();
                sizes.sort_unstable_by_key(|size| std::cmp::Reverse(*size));
                sizes
            }
            let index = TantivyMapIndex::new().unwrap();
            let mut next = 0..;
            let mut write = |count: usize| {
                let docs: Vec<_> = (next.by_ref().take(count))
                    .map(|record| (format!("k{record}"), Some("text".to_string())))
                    .collect();
                index.write(true, docs).unwrap();
            };
            write(500);
            let grown = index.index.searchable_segment_ids().unwrap();
            for _ in 0..30 {
                write(1);
                let ids = index.index.searchable_segment_ids().unwrap();
                assert!(ids.contains(&grown[0]), "{:?}", sizes(&index));
                assert!(sizes(&index).len() < 9, "{:?}", sizes(&index));
            }
            write(500);
            write(500);
            assert_eq!(sizes(&index)[..3], [500, 500, 500]);
            write(500);
            assert_eq!(sizes(&index)[0], 2_000);
            // Above the limit it is left alone, whatever comes.
            for _ in 0..4 {
                write(2_000);
            }
            assert_eq!(sizes(&index)[..5], [2_000; 5]);
        }

        /// How long a batch holds that lock on a map that grows, on one whose records
        /// are rewritten at random, and with a batch for each write, and what the
        /// segments it leaves cost a search. Records of 1 KB; no refill runs here. By
        /// hand, in release, as the one above.
        #[test]
        #[ignore = "a time, so only in a release build, and it takes minutes"]
        fn a_batch_is_short_on_a_map_that_grows_or_is_rewritten() {
            fn text(record: usize) -> String {
                let words = (0..143).map(|i| {
                    let word = (record + 1)
                        .wrapping_mul(2_654_435_761)
                        .wrapping_add(i * i * 31);
                    format!("w{:05} ", word % 50_000)
                });
                words.collect()
            }
            /// Prints the times and returns the longest.
            fn report(name: &str, mut times: Vec<Duration>, index: &TantivyMapIndex) -> Duration {
                times.sort();
                let count = times.len();
                println!(
                    "{name}: mean {:?}, p50 {:?}, p99 {:?}, longest {:?} (n {count}); {} records, \
                     {} segments",
                    times.iter().sum::<Duration>() / u32::try_from(count).unwrap(),
                    times[count / 2],
                    times[count * 99 / 100],
                    times[count - 1],
                    index.doc_count(),
                    index.segments()
                );
                times[count - 1]
            }
            fn batches(
                name: &str,
                index: &TantivyMapIndex,
                (count, size): (usize, usize),
                next: &mut dyn FnMut() -> usize,
            ) -> Duration {
                let mut times = Vec::new();
                for _ in 0..count {
                    let docs: Vec<_> = std::iter::repeat_with(&mut *next)
                        .take(size)
                        .map(|record| (format!("k{record}"), Some(text(record))))
                        .collect();
                    let start = std::time::Instant::now();
                    index.write(true, docs).unwrap();
                    times.push(start.elapsed());
                }
                report(&format!("{name}, batches of {size}"), times, index)
            }
            let searches = |index: &TantivyMapIndex| {
                let words = "w00001 w00002 w00003 w00004 w00005 w00006 w00007 w00008";
                let options = SearchOptions::default();
                let times = (0..300).map(|_| {
                    let start = std::time::Instant::now();
                    std::hint::black_box(index.search(words, &options));
                    start.elapsed()
                });
                report("searches of 8 words", times.collect(), index);
            };
            let filled = |records: usize| {
                let index = TantivyMapIndex::new().unwrap();
                let docs = (0..records).map(|i| (format!("k{i}"), Some(text(i))));
                index.write(false, docs).unwrap();
                index
            };
            let mut seed = 7_u64;
            let mut random = |below: usize| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                usize::try_from(seed >> 33).unwrap() % below
            };

            let mut longest = Duration::ZERO;
            let index = TantivyMapIndex::new().unwrap();
            let mut new = 0..;
            for _ in 0..4 {
                for shape in [(1_000, 100), (500, 1)] {
                    let took = batches("grows", &index, shape, &mut || new.next().unwrap());
                    longest = longest.max(took);
                }
            }
            searches(&index);
            let index = filled(100_000);
            for shape in [(1_500, 100), (500, 1)] {
                let took = batches("rewritten", &index, shape, &mut || random(100_000));
                longest = longest.max(took);
            }
            searches(&index);
            let index = filled(10_000);
            let took = batches("rewritten", &index, (5_000, 1), &mut || random(10_000));
            longest = longest.max(took);
            assert!(longest <= Duration::from_millis(250), "{longest:?}");
        }

        /// A map that grows under an open live search is filled again before its
        /// segments make each batch slow. By hand, in release, as the one above.
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "a time, so only in a release build"]
        async fn a_batch_stays_short_while_a_watched_map_grows() {
            // The small batches rewrite one of its records, so a little more than
            // what a batch still merges.
            const SEGMENT: usize = MAX_MERGED_UNDER_LOCK + 100;
            for (bytes, grown) in [(21, 400), (1_000, 400)] {
                let h = harness();
                text_resp(call(&h.svc, text_sub(&h, "t")).await);
                let observer = observer_by_hand(&h);
                let text = |i: usize| {
                    let words = (0..bytes / 7).map(|j| {
                        let word = (i + 1).wrapping_mul(2_654_435_761).wrapping_add(j * j * 31);
                        format!("w{:05} ", word % 50_000)
                    });
                    words.collect::<String>()
                };
                let (mut most, mut times) = (0, Vec::new());
                for segment in 0..grown {
                    // One batch that leaves a segment no batch merges, then small ones.
                    for size in [SEGMENT, 1, 1, 1, 1, 1] {
                        let events = (0..size)
                            .map(|i| {
                                let row = doc(&text(segment * SEGMENT + i));
                                let key = format!("k{}", segment * SEGMENT + i);
                                let written = Arc::new(WrittenValue::of(&row));
                                h.store.put_row(M, &key, row);
                                MutationEvent {
                                    map_name: M.to_string(),
                                    generation: observer.note_write(),
                                    op: IndexOp::Index { key, written },
                                }
                            })
                            .collect();
                        let start = std::time::Instant::now();
                        batch_by_hand(&h, &observer, events);
                        if size == 1 {
                            times.push(start.elapsed());
                        }
                        most = most.max(segments(&h));
                    }
                    // Lets the notifier in, as the pause between two batches does.
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                eventually("the last filling ends", || {
                    h.svc.shared.replay.lock().is_empty()
                })
                .await;
                times.sort();
                let at = |part: usize| times[(times.len() * part / 100).min(times.len() - 1)];
                println!(
                    "{} records of {bytes} bytes written live: batches of 1: p50 {:?}, p95 {:?}, \
                     p99 {:?}, longest {:?}; at most {most} segments, {} at the end, filled {} times",
                    grown * SEGMENT,
                    at(50),
                    at(95),
                    at(99),
                    at(100),
                    segments(&h),
                    started(&h)
                );
                let indexes = h.svc.indexes.read();
                assert_eq!(indexes[M].doc_count(), (grown * SEGMENT) as u64);
                assert!(at(100) <= Duration::from_millis(250));
                assert!(most < 300, "{most} segments");
                assert!(started(&h) > 2, "never worn out");
            }
        }

        /// `TG-LIVE-002`: two writes of `x` are still queued and nobody
        /// searches. The writer of `y` is held before it looks for a
        /// subscription. A search registers meanwhile and captures the older
        /// write of `x`: the snapshot holds the newer one, and so it stays,
        /// whatever becomes of the events of `x` and `y`.
        #[tokio::test]
        async fn a_captured_write_the_snapshot_holds_is_not_applied_at_the_close() {
            let mut h = harness();
            let observer = observer_by_hand(&h);
            text_resp(call(&h.svc, text_sub(&h, "a")).await);
            let old = write_by_hand(&h, &observer, "x", Some("old"));
            let new = write_by_hand(&h, &observer, "x", Some("new"));
            unsubscribe(&h, "a").await;
            let y = write_by_hand(&h, &observer, "y", Some("y"));
            observer.mark_needs_population();

            let mut hold = h.svc.subscribe_hold.arm("s");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "s"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;
            batch_by_hand(&h, &observer, vec![old]);
            assert!(
                !observer.skip_write(),
                "the held writer now queues its event"
            );
            hold.release();
            let resp = text_resp(task.await.unwrap());
            batch_by_hand(&h, &observer, vec![new, y]);
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            let want = row_set([("x", "new"), ("y", "y")]);
            assert_eq!(rows(&resp, &log, "s"), want, "{log:?}");
            assert_eq!(rows(&search(&h.svc).await, &[], ""), want);

            // Later events are served.
            let later = write_by_hand(&h, &observer, "x", Some("later"));
            let gone = write_by_hand(&h, &observer, "y", None);
            batch_by_hand(&h, &observer, vec![later, gone]);
            drain(&mut h, &mut log);
            assert_eq!(rows(&resp, &log, "s"), row_set([("x", "later")]), "{log:?}");
        }

        /// `TG-LIVE-002`, `TG-READ-001`: a remove of `x` and an old text of `z`
        /// are still queued, both keys are written again and nobody searches.
        /// The batch runs while a population holds the later writes already:
        /// its log must not take the old ones, for the map counts as populated
        /// afterwards.
        #[tokio::test]
        async fn a_queued_event_the_population_holds_is_not_replayed_onto_it() {
            let h = harness();
            let observer = observer_by_hand(&h);
            text_resp(call(&h.svc, text_sub(&h, "a")).await);
            let removed = write_by_hand(&h, &observer, "x", None);
            let old = write_by_hand(&h, &observer, "z", Some("old"));
            unsubscribe(&h, "a").await;
            let _skipped = write_by_hand(&h, &observer, "x", Some("back"));
            h.store.put_row(M, "z", doc("nothing"));
            observer.note_write();
            assert!(observer.skip_write());

            let mut hold = h.svc.populations.swap_hold.arm(M);
            let svc = Arc::clone(&h.svc);
            let one_shot = tokio::spawn(async move { search(&svc).await });
            hold.wait_reached().await;
            batch_by_hand(&h, &observer, vec![removed, old]);
            hold.release();
            let want = row_set([("x", "back")]);
            assert_eq!(rows(&one_shot.await.unwrap(), &[], ""), want);
            assert!(h.svc.populations.is_populated(M), "precondition");
            let live = text_resp(call(&h.svc, text_sub(&h, "b")).await);
            assert_eq!(rows(&live, &[], ""), want);
        }

        /// As the two above for a clear: neither the log of a population nor
        /// the close of a subscribe takes one that is held already, and it
        /// takes no later write with it.
        #[tokio::test]
        async fn a_clear_the_receiver_holds_is_neither_replayed_nor_applied_at_the_close() {
            let mut h = harness();
            store_rows(&h, 1);
            let observer = observer_by_hand(&h);
            let clears = [(); 3].map(|()| clear_by_hand(&observer));
            let [replayed, captured, batched] = clears;
            let _skipped = write_by_hand(&h, &observer, "x", Some("x"));
            assert!(observer.skip_write());

            let mut hold = h.svc.populations.swap_hold.arm(M);
            let svc = Arc::clone(&h.svc);
            let one_shot = tokio::spawn(async move { search(&svc).await });
            hold.wait_reached().await;
            batch_by_hand(&h, &observer, vec![replayed]);
            hold.release();
            let once = rows(&one_shot.await.unwrap(), &[], "");
            assert_eq!(once, row_set([("s0", "stored 0"), ("x", "x")]));

            let mut hold = h.svc.subscribe_hold.arm("s");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "s"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;
            let y = write_by_hand(&h, &observer, "y", Some("y"));
            batch_by_hand(&h, &observer, vec![y]);
            batch_by_hand(&h, &observer, vec![captured]);
            let z = write_by_hand(&h, &observer, "z", Some("z"));
            batch_by_hand(&h, &observer, vec![z, batched]);
            hold.release();
            let resp = text_resp(task.await.unwrap());
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            let want = row_set([("s0", "stored 0"), ("x", "x"), ("y", "y"), ("z", "z")]);
            assert_eq!(rows(&resp, &log, "s"), want, "{log:?}");
            assert_eq!(rows(&search(&h.svc).await, &[], ""), want);
        }

        /// An observer that is not attached to the service has no generation to
        /// give: its events are applied and sent.
        #[tokio::test(start_paused = true)]
        async fn an_event_of_an_unattached_observer_is_never_left_out() {
            let mut h = harness();
            store_rows(&h, 1);
            let resp = text_resp(call(&h.svc, text_sub(&h, "u")).await);
            let (observer, _link) = SearchMutationObserver::new(
                M.to_string(),
                Arc::clone(&h.svc.registry),
                Arc::clone(&h.svc.hybrid_registry),
                Arc::clone(&h.svc.indexes),
                Arc::clone(&h.svc.connection_registry),
                SearchConfig::default(),
                Arc::clone(&h.svc.needs_population),
            );
            let record = Record {
                value: doc(&format!("{TERM} x")),
                metadata: crate::storage::record::RecordMetadata::new(1_000, 64),
            };
            observer.on_put("x", &record, None, false);
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            let want = row_set([("s0", "stored 0"), ("x", "x")]);
            assert_eq!(rows(&resp, &log, "u"), want, "{log:?}");
            assert!(old_index_has(&h, "x"));
        }

        /// As above for a clear, which is always queued: an old one empties
        /// neither the index nor the rows; one they do not hold still does.
        #[tokio::test(start_paused = true)]
        async fn a_queued_clear_older_than_a_skipped_write_empties_nothing() {
            let mut h = harness();
            store_rows(&h, 2);
            let observer = h
                .observers
                .create_observer(M, 0)
                .expect("the factory makes an observer");
            let record = Record {
                value: doc(&format!("{TERM} stored 1")),
                metadata: crate::storage::record::RecordMetadata::new(1_000, 64),
            };
            let before = batches(&h);
            observer.on_clear();
            observer.on_put("s1", &record, None, false);
            let resp = text_resp(call(&h.svc, text_sub(&h, "c")).await);
            assert_eq!(keys(&resp), vec!["s0", "s1"]);
            assert_eq!(batches(&h), before, "precondition: no batch has run");
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(batches(&h), before + 1);
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            assert_eq!(view(&keys(&resp), &log, "c"), set(["s0", "s1"]), "{log:?}");
            assert_eq!(fresh_text(&h).await, set(["s0", "s1"]));

            observer.on_clear();
            tokio::time::sleep(Duration::from_secs(1)).await;
            drain(&mut h, &mut log);
            assert_eq!(view(&keys(&resp), &log, "c"), set([]), "{log:?}");
        }

        /// A written record is encoded once however many live searches it is
        /// sent to, at the close of a subscribe and live, and not at all while
        /// no search matches it.
        #[tokio::test(start_paused = true)]
        async fn a_write_is_encoded_once_for_all_live_searches() {
            let mut h = harness();
            store_rows(&h, 1);
            for i in 0..5 {
                let resp = text_resp(call(&h.svc, text_sub(&h, &format!("n{i}"))).await);
                assert_eq!(keys(&resp), vec!["s0"]);
            }
            for (text, encodes, sent) in [(TERM, 1, 5), ("nothing", 0, 5), ("nothing", 0, 0)] {
                let before = VALUE_ENCODES.get();
                write(&h, "k", text).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                let mut log = Vec::new();
                drain(&mut h, &mut log);
                assert_eq!(log.len(), sent, "{text}: {log:?}");
                assert_eq!(VALUE_ENCODES.get() - before, encodes, "{text}");
            }
        }

        /// `TG-SRCH-001`: a one-shot search, the first answer of a live one,
        /// what was written during its subscribe and what is written after it
        /// each hold the record, the last write of a key winning.
        #[tokio::test(flavor = "multi_thread")]
        async fn search_answers_and_updates_hold_the_last_written_record() {
            let mut h = harness();
            store_rows(&h, 2);
            let once = search(&h.svc).await;
            assert_eq!(
                rows(&once, &[], ""),
                row_set([("s0", "stored 0"), ("s1", "stored 1")])
            );
            let mut hold = h.svc.subscribe_hold.arm("v1");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "v1"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;
            write_batch(&h, "x", doc(&format!("{TERM} once"))).await;
            write_batch(&h, "y", doc(&format!("{TERM} first"))).await;
            write_batch(&h, "y", doc(&format!("{TERM} second"))).await;
            write_batch(&h, "s1", doc(&format!("{TERM} rewritten"))).await;
            hold.release();
            let resp = text_resp(task.await.unwrap());
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            assert_eq!(
                rows(&resp, &log, "v1"),
                row_set([
                    ("s0", "stored 0"),
                    ("s1", "rewritten"),
                    ("x", "once"),
                    ("y", "second"),
                ]),
                "after the close: {log:?}"
            );

            write_batch(&h, "s0", doc(&format!("{TERM} live"))).await;
            write_batch(&h, "z", doc(&format!("{TERM} new"))).await;
            drain(&mut h, &mut log);
            let live = rows(&resp, &log, "v1");
            assert_eq!(live.get("s0"), Some(&format!("{TERM} live")), "{log:?}");
            assert_eq!(live.get("z"), Some(&format!("{TERM} new")), "{log:?}");
        }

        /// `TG-LIVE-002`: a remove captured during the subscribe takes the row
        /// out at the close also when the index holds the key again: the
        /// write that brought it back follows with its own update. No update
        /// of the key goes out without its record.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_captured_remove_leaves_whatever_the_index_says() {
            let mut h = harness();
            store_rows(&h, 2);
            let mut hold = h.svc.subscribe_hold.arm("r2");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "r2"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;
            let before = batches(&h);
            remove(&h, "s1").await;
            assert!(within(|| batches(&h) > before).await, "the batch ran");
            index_only(&h, "s1", &format!("{TERM} back"));
            hold.release();
            let resp = text_resp(task.await.unwrap());
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            assert_eq!(
                rows(&resp, &log, "r2"),
                row_set([("s0", "stored 0")]),
                "{log:?}"
            );

            write_batch(&h, "s1", doc(&format!("{TERM} back"))).await;
            drain(&mut h, &mut log);
            assert_eq!(
                rows(&resp, &log, "r2"),
                row_set([("s0", "stored 0"), ("s1", "back")]),
                "{log:?}"
            );
        }

        /// `TG-LIVE-002`: a captured clear drops what was captured before it;
        /// a key written again after it arrives with its last value.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_captured_clear_drops_the_writes_before_it() {
            let mut h = harness();
            store_rows(&h, 2);
            let mut hold = h.svc.subscribe_hold.arm("c2");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "c2"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;
            write_batch(&h, "x", doc(&format!("{TERM} before"))).await;
            write_batch(&h, "z", doc(&format!("{TERM} before"))).await;
            clear_batch(&h).await;
            write_batch(&h, "x", doc(&format!("{TERM} again"))).await;
            index_only(&h, "z", &format!("{TERM} later"));
            hold.release();
            let resp = text_resp(task.await.unwrap());
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            assert_eq!(
                rows(&resp, &log, "c2"),
                row_set([("x", "again")]),
                "{log:?}"
            );
        }

        /// `TG-LIVE-002`: a write between the ranking and the read of a hit
        /// ends in the last value once the batch has run.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_write_between_ranking_and_read_ends_in_the_last_value() {
            let mut h = harness();
            store_rows(&h, 2);
            let mut hold = h.svc.rank_hold.arm("k2");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "k2"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;
            let before = batches(&h);
            write(&h, "s0", &format!("{TERM} between")).await;
            hold.release();
            let resp = text_resp(task.await.unwrap());
            assert!(within(|| batches(&h) > before).await, "the batch ran");
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            assert_eq!(
                rows(&resp, &log, "k2"),
                row_set([("s0", "between"), ("s1", "stored 1")]),
                "{log:?}"
            );
        }

        /// `TG-TTL-001`: a record whose TTL has ended by the store's clock is
        /// not sent, captured or live, and leaves the rows it was in.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_never_sends_a_record_that_has_expired() {
            use crate::storage::expiry::ManualClock;
            use crate::storage::factory::ttl_fixture::{wall_stamp, TTL_MS};

            let w = wall_stamp();
            let clock = Arc::new(ManualClock::new(w));
            let mut h = harness_at(Arc::clone(&clock) as _);
            store_rows(&h, 2);
            let mut hold = h.svc.subscribe_hold.arm("t1");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "t1"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;
            let short = |text: &str| doc_ttl(&format!("{TERM} {text}"), w, Some(TTL_MS));
            write_batch(&h, "x", short("short")).await;
            write_batch(&h, "s1", short("short")).await;
            clock.set(w + TTL_MS + 1);
            hold.release();
            let resp = text_resp(task.await.unwrap());
            assert_eq!(keys(&resp), vec!["s0", "s1"], "precondition");
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            assert!(
                !log.iter().any(|u| u.change != ChangeEventType::LEAVE),
                "nothing expired is sent: {log:?}"
            );
            assert_eq!(rows(&resp, &log, "t1"), row_set([("s0", "stored 0")]));

            // Live: still visible at the last millisecond of its TTL, gone one
            // later.
            clock.set(w + TTL_MS);
            write_batch(&h, "s0", short("last")).await;
            drain(&mut h, &mut log);
            assert_eq!(rows(&resp, &log, "t1"), row_set([("s0", "last")]));
            clock.set(w + TTL_MS + 1);
            write_batch(&h, "s0", short("late")).await;
            write_batch(&h, "y", short("late")).await;
            drain(&mut h, &mut log);
            assert_eq!(rows(&resp, &log, "t1"), BTreeMap::new(), "{log:?}");
        }

        /// A write made while a hybrid subscribe is unseeded reaches the
        /// view, and nothing of the subscription is sent before its seeding.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_hybrid_write_in_the_window_reaches_the_subscriber() {
            hybrid_write_in_the_window(WireSearchMethod::FullText).await;
        }

        /// As above, for the `exact` leg.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_hybrid_exact_write_in_the_window_reaches_the_subscriber() {
            hybrid_write_in_the_window(WireSearchMethod::Exact).await;
        }

        async fn hybrid_write_in_the_window(method: WireSearchMethod) {
            let exact = method == WireSearchMethod::Exact;
            let mut h = harness();
            store_rows(&h, 2);
            h.index_factory.register_map(M);
            let mut hold = h.svc.subscribe_hold.arm("hw");
            let mut op = hybrid_sub(&h, "hw");
            if let Operation::HybridSearchSubscribe { payload, .. } = &mut op {
                payload.methods = vec![method];
                if exact {
                    payload.query_text = String::new();
                    payload.predicate = Some(status_open());
                }
            }
            let svc = Arc::clone(&h.svc);
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;

            let before = passes(&h);
            write(&h, "x", &format!("{TERM} written in the window")).await;
            let passed = within(|| passes(&h) > before).await;
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            assert!(
                updates_of(&log, "hw").is_empty(),
                "no update of the subscription before its seeding: {log:?}"
            );
            hold.release();
            let resp = opened(&h, task.await.unwrap());
            assert!(resp.error.is_none(), "{resp:?}");
            let response = hybrid_keys(&resp);
            let _ = within(|| {
                drain(&mut h, &mut log);
                view(&response, &log, "hw").contains("x")
            })
            .await;

            let view = view(&response, &log, "hw");
            assert!(view.contains("x"), "{view:?} {log:?}");
            let fresh = if exact {
                let mut op = make_hybrid_search_op(M, "");
                if let Operation::HybridSearch { payload, .. } = &mut op {
                    payload.methods = vec![WireSearchMethod::Exact];
                    payload.predicate = Some(status_open());
                }
                let resp = hybrid_resp(call(&h.svc, op).await);
                assert!(resp.error.is_none(), "{resp:?}");
                hybrid_keys(&resp).into_iter().collect()
            } else {
                fresh_hybrid(&h).await
            };
            assert_eq!(view, fresh);
            assert!(passed, "a notifier pass ran while the subscribe was held");
        }

        // --- TG-LIVE-003: a live search update lost on a full queue disconnects ---

        /// Fills the harness connection's queue with `Close` frames.
        fn fill_queue(h: &mut Harness) -> Arc<crate::network::connection::ConnectionHandle> {
            while h.rx.try_recv().is_ok() {}
            let handle = h
                .observers
                .connection_registry
                .get(h.conn)
                .expect("the harness connection");
            while handle.try_send(OutboundMessage::Close(None)) {}
            handle
        }

        #[test]
        fn a_search_update_lost_on_a_full_queue_disconnects_the_subscriber() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let render = recorder.handle();
            metrics::with_local_recorder(&recorder, || {
                rt.block_on(async {
                    let mut h = harness();
                    store_rows(&h, 2);
                    let resp = text_resp(call(&h.svc, text_sub(&h, "lost")).await);
                    assert_eq!(keys(&resp), vec!["s0", "s1"]);
                    let handle = fill_queue(&mut h);
                    write(&h, "x", &format!("{TERM} written to a full queue")).await;
                    eventually("the lost SEARCH_UPDATE disconnects the subscriber", || {
                        handle.is_cancelled()
                    })
                    .await;
                    assert!(handle.owed_closed());
                });
            });
            let out = render.render();
            assert!(
                out.contains("topgun_live_event_loss_disconnects_total{cause=\"channel_full\"} 1"),
                "{out}"
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn a_hybrid_search_update_lost_on_a_full_queue_disconnects_the_subscriber() {
            let mut h = harness();
            store_rows(&h, 2);
            h.index_factory.register_map(M);
            let resp = opened(&h, call(&h.svc, hybrid_sub(&h, "lost")).await);
            assert!(resp.error.is_none(), "{resp:?}");
            // The passes the subscribe started end first, so the pass counted
            // below is the write's, run against the full queue.
            let mut settled = passes(&h);
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let now = passes(&h);
                if now == settled {
                    break;
                }
                settled = now;
            }
            let handle = fill_queue(&mut h);
            let before = passes(&h);
            write(&h, "x", &format!("{TERM} written to a full queue")).await;
            eventually("a notifier pass finished after the write", || {
                passes(&h) > before
            })
            .await;
            assert!(
                handle.is_cancelled(),
                "the lost HYBRID_SEARCH_UPDATE disconnects the subscriber"
            );
        }

        /// A write skipped before the first registration of a fullText hybrid
        /// subscription, after the scan of an in-flight population, is in the
        /// snapshot.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_hybrid_skipped_write_before_registration_is_in_the_snapshot() {
            let mut h = harness();
            store_rows(&h, 2);
            h.index_factory.register_map(M);
            let mut p0 = h.svc.populations.swap_hold.arm(M);
            // Read before the one-shot, which waits for its own population.
            let before = waiting(&h);
            let svc = Arc::clone(&h.svc);
            let one_shot = tokio::spawn(async move { search(&svc).await });
            p0.wait_reached().await;
            let mut p1 = h.svc.populations.swap_hold.arm(M);

            write(&h, "x", &format!("{TERM} skipped")).await;
            let (svc, op) = (Arc::clone(&h.svc), hybrid_sub(&h, "hk"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            eventually("the subscribe waits for P0", || waiting(&h) >= before + 2).await;
            p0.release();
            let one = one_shot.await.unwrap();
            assert!(
                !keys(&one).contains(&"x".to_string()),
                "precondition: P0's index lacks x: {one:?}"
            );
            p1.wait_reached().await;
            p1.release();
            let resp = opened(&h, task.await.unwrap());
            assert!(resp.error.is_none(), "{resp:?}");
            let response = hybrid_keys(&resp);
            let mut log = Vec::new();
            let _ = within(|| {
                drain(&mut h, &mut log);
                view(&response, &log, "hk").contains("x")
            })
            .await;

            let view = view(&response, &log, "hk");
            assert!(view.contains("x"), "{view:?} {log:?}");
            assert_eq!(view, fresh_hybrid(&h).await);
        }

        /// A subscribe cancelled while it is held leaves no registration
        /// and no coverage count behind.
        #[tokio::test(flavor = "multi_thread")]
        async fn a_cancelled_live_search_subscribe_leaves_no_registration() {
            let h = harness();
            store_rows(&h, 2);
            h.index_factory.register_map(M);

            let mut hold = h.svc.subscribe_hold.arm("cx");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "cx"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;
            task.abort();
            let _ = task.await;
            assert!(h.svc.registry.get_subscriptions_for_map(M).is_empty());
            assert!(!h.svc.registry.has_subscriptions_for_map(M));

            let mut hold = h.svc.subscribe_hold.arm("hx");
            let (svc, op) = (Arc::clone(&h.svc), hybrid_sub(&h, "hx"));
            let task = tokio::spawn(async move { call(&svc, op).await });
            hold.wait_reached().await;
            task.abort();
            let _ = task.await;
            assert!(h
                .svc
                .hybrid_registry
                .get_subscriptions_for_map(M)
                .is_empty());
            assert!(!h.svc.hybrid_registry.has_subscriptions_for_map(M));
        }

        /// A second subscribe on a map covered by a live subscription
        /// since its population starts no population, and still sees the
        /// writes enqueued meanwhile.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_second_subscribe_on_a_covered_map_starts_no_population() {
            let mut h = harness();
            store_rows(&h, 2);
            let first = text_resp(call(&h.svc, text_sub(&h, "v1")).await);
            assert!(first.error.is_none(), "{first:?}");
            assert!(h.svc.populations.is_populated(M), "precondition");

            let before = batches(&h);
            for key in ["w1", "w2", "w3"] {
                write(&h, key, &format!("{TERM} {key}")).await;
            }
            eventually("the writes are indexed", || {
                batches(&h) > before && ["w1", "w2", "w3"].iter().all(|k| old_index_has(&h, k))
            })
            .await;
            let started_before = started(&h);
            let resp = text_resp(call(&h.svc, text_sub(&h, "v2")).await);
            assert_eq!(started(&h), started_before, "no population is started");
            let mut log = Vec::new();
            drain(&mut h, &mut log);

            let view = view(&keys(&resp), &log, "v2");
            assert!(
                ["w1", "w2", "w3"].iter().all(|k| view.contains(*k)),
                "{view:?}"
            );
            assert_eq!(view, fresh_text(&h).await);
        }

        /// The first subscribe after a skipped write on a populated map
        /// populates once.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_first_subscribe_after_skipped_writes_populates() {
            let mut h = harness();
            store_rows(&h, 2);
            let _ = search(&h.svc).await;
            assert!(h.svc.populations.is_populated(M), "precondition");
            write(&h, "x", &format!("{TERM} skipped")).await;

            let started_before = started(&h);
            let resp = text_resp(call(&h.svc, text_sub(&h, "f1")).await);
            assert_eq!(started(&h), started_before + 1, "one population");
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            let view = view(&keys(&resp), &log, "f1");
            assert!(view.contains("x"), "{view:?}");
            assert_eq!(view, fresh_text(&h).await);
        }

        /// After the last subscription left, a skipped write is seen by
        /// the next subscribe, which populates once.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_resubscribe_after_the_last_unsubscribe_populates() {
            let mut h = harness();
            store_rows(&h, 2);
            let first = text_resp(call(&h.svc, text_sub(&h, "u1")).await);
            assert!(first.error.is_none(), "{first:?}");
            unsubscribe(&h, "u1").await;
            assert!(!h.svc.registry.has_subscriptions_for_map(M));
            write(&h, "x", &format!("{TERM} skipped")).await;

            let started_before = started(&h);
            let resp = text_resp(call(&h.svc, text_sub(&h, "u2")).await);
            assert_eq!(started(&h), started_before + 1, "one population");
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            let view = view(&keys(&resp), &log, "u2");
            assert!(view.contains("x"), "{view:?}");
            assert_eq!(view, fresh_text(&h).await);
        }

        /// Two subscribers racing the 0→1 and 1→2 transitions both see
        /// a write skipped after an in-flight population's scan; neither reads
        /// the previous era's coverage.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_racing_first_subscribers_both_see_a_skipped_write() {
            let mut h = harness();
            store_rows(&h, 2);
            let first = text_resp(call(&h.svc, text_sub(&h, "e0")).await);
            assert!(first.error.is_none(), "{first:?}");
            unsubscribe(&h, "e0").await;

            force_population(&h);
            let mut p0 = h.svc.populations.swap_hold.arm(M);
            // Read before the one-shot, which waits for its own population.
            let before = waiting(&h);
            let svc = Arc::clone(&h.svc);
            let one_shot = tokio::spawn(async move { search(&svc).await });
            p0.wait_reached().await;
            write(&h, "x", &format!("{TERM} skipped")).await;

            let mut cover = h.svc.cover_hold.arm("A");
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "A"));
            let a = tokio::spawn(async move { call(&svc, op).await });
            cover.wait_reached().await;
            let (svc, op) = (Arc::clone(&h.svc), text_sub(&h, "B"));
            let b = tokio::spawn(async move { call(&svc, op).await });
            eventually("B waits for P0", || waiting(&h) >= before + 2).await;
            p0.release();
            let _ = one_shot.await.unwrap();
            cover.release();
            let resp_a = text_resp(a.await.unwrap());
            let resp_b = text_resp(b.await.unwrap());
            let mut log = Vec::new();
            drain(&mut h, &mut log);

            let fresh = fresh_text(&h).await;
            let view_a = view(&keys(&resp_a), &log, "A");
            let view_b = view(&keys(&resp_b), &log, "B");
            assert!(view_b.contains("x"), "B: {view_b:?} {log:?}");
            assert!(view_a.contains("x"), "A: {view_a:?} {log:?}");
            assert_eq!(view_a, fresh);
            assert_eq!(view_b, fresh);
        }

        /// A hybrid subscribe on a quiet map starts no notifier pass.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_hybrid_subscribe_on_a_quiet_map_runs_no_pass() {
            let h = harness();
            store_rows(&h, 2);
            h.index_factory.register_map(M);
            // The notifier task runs once an observer of the map exists.
            let _ = h.factory.get_or_create(M, 0);
            let before = passes(&h);
            let resp = opened(&h, call(&h.svc, hybrid_sub(&h, "q1")).await);
            assert!(resp.error.is_none() && !resp.results.is_empty(), "{resp:?}");
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(passes(&h), before, "no notifier pass");
        }

        /// A `Populated` index whose population began before the
        /// map's coverage is not accepted, even with the `needs_population`
        /// flag clear, as it is between a skipping write's bump and its flag
        /// store.
        #[tokio::test(flavor = "multi_thread")]
        async fn live_search_rejects_a_populated_index_older_than_its_coverage() {
            let mut h = harness();
            store_rows(&h, 2);
            let _ = search(&h.svc).await;
            assert!(h.svc.populations.is_populated(M), "precondition");
            write(&h, "x", &format!("{TERM} skipped")).await;
            h.svc
                .needs_population
                .get(M)
                .expect("the skipped write set the flag")
                .store(false, Ordering::Release);

            let started_before = started(&h);
            let resp = text_resp(call(&h.svc, text_sub(&h, "o1")).await);
            assert_eq!(started(&h), started_before + 1, "one population");
            let mut log = Vec::new();
            drain(&mut h, &mut log);
            let view = view(&keys(&resp), &log, "o1");
            assert!(view.contains("x"), "{view:?}");
            assert_eq!(view, fresh_text(&h).await);
        }

        // --- Output filter (TG-TTL-001) ---

        fn doc_ttl(text: &str, millis: u64, ttl_ms: Option<u64>) -> RecordValue {
            RecordValue::Lww {
                value: Value::Map(BTreeMap::from([(
                    "text".to_string(),
                    Value::String(text.to_string()),
                )])),
                timestamp: crate::storage::factory::ttl_fixture::ts(millis),
                ttl_ms,
            }
        }

        /// An expired hit is dropped from the answer whether its record is
        /// resident or only stored, while it is still in the index; a hit
        /// without a TTL stays.
        #[tokio::test(flavor = "multi_thread")]
        async fn fts_search_hides_expired_hit() {
            use crate::storage::expiry::ManualClock;
            use crate::storage::factory::ttl_fixture::{expired_now, wall_stamp, TTL_MS};

            let w = wall_stamp();
            let clock = Arc::new(ManualClock::new(w));
            let h = harness_at(Arc::clone(&clock) as _);
            h.store.put_row(
                M,
                "gone_stored",
                doc_ttl(&format!("{TERM} s"), w, Some(TTL_MS)),
            );
            h.store
                .put_row(M, "kept", doc_ttl(&format!("{TERM} k"), w, None));
            let resident = h
                .factory
                .get_or_create(M, hash_to_partition("gone_resident"));
            resident
                .put(
                    &KeyWriteToken::for_test(M, "gone_resident"),
                    "gone_resident",
                    doc_ttl(&format!("{TERM} r"), w, Some(TTL_MS)),
                    CallerProvenance::Client,
                )
                .await
                .unwrap();
            h.store.delete_row(M, "gone_resident");
            let live = search(&h.svc).await;
            assert_eq!(keys(&live), vec!["gone_resident", "gone_stored", "kept"]);
            // The stored-only key was loaded by the point read; evict it so the
            // next read goes to the data store again.
            h.factory
                .get_or_create(M, hash_to_partition("gone_stored"))
                .evict("gone_stored", false);

            clock.set(expired_now());
            let expired = search(&h.svc).await;
            assert_eq!(keys(&expired), vec!["kept"]);
            assert_eq!(expired.total_count, 1);
            assert!(expired.error.is_none());
            assert!(
                old_index_has(&h, "gone_stored") && old_index_has(&h, "gone_resident"),
                "the expired keys are still in the index; only the answer drops them"
            );
        }

        /// A hit whose point read fails is left out and the search still
        /// answers, with every other hit.
        #[tokio::test(flavor = "multi_thread")]
        async fn fts_search_drops_a_hit_whose_read_fails() {
            let h = harness();
            store_rows(&h, 3);
            assert_eq!(keys(&search(&h.svc).await), vec!["s0", "s1", "s2"]);
            for key in ["s0", "s1", "s2"] {
                h.factory
                    .get_or_create(M, hash_to_partition(key))
                    .evict(key, false);
            }
            h.store.fail_loads(M, "s1");

            let answer = search(&h.svc).await;
            assert!(answer.error.is_none(), "{answer:?}");
            assert_eq!(keys(&answer), vec!["s0", "s2"]);
        }

        // --- TG-SRCH-002: what restricts a hybrid search and what counts ---

        /// A record whose text and status are these.
        fn rec(text: &str, status: &str, millis: u64, ttl_ms: Option<u64>) -> RecordValue {
            RecordValue::Lww {
                value: Value::Map(BTreeMap::from([
                    ("text".to_string(), Value::String(text.to_string())),
                    ("status".to_string(), Value::String(status.to_string())),
                ])),
                timestamp: crate::storage::factory::ttl_fixture::ts(millis),
                ttl_ms,
            }
        }

        /// A text that holds the term and ranks behind every one with fewer `pads`.
        fn padded(pads: usize) -> String {
            format!("{TERM}{}", " pad".repeat(pads))
        }

        /// Stores `n` rows: every `each`th is open, the others are closed.
        fn store_mixed(h: &Harness, n: usize, each: usize) {
            for i in 0..n {
                let status = if i % each == 0 { "open" } else { "closed" };
                let text = format!("{TERM} {i}");
                let row = rec(&text, status, 1_000, None);
                h.store.put_row(M, &format!("k{i:05}"), row);
            }
        }

        /// A hybrid search for the term, whose vector is that of the first record.
        fn ask_op(
            methods: &[WireSearchMethod],
            k: u32,
            predicate: Option<PredicateNode>,
        ) -> Operation {
            let mut op = make_hybrid_search_op(M, TERM);
            if let Operation::HybridSearch { payload, .. } = &mut op {
                payload.methods = methods.to_vec();
                payload.k = k;
                payload.predicate = predicate;
                payload.query_vector = Some(wire_vector(&[1.0, 0.0]));
            }
            op
        }

        async fn ask(
            h: &Harness,
            methods: &[WireSearchMethod],
            k: u32,
            predicate: Option<PredicateNode>,
        ) -> Vec<HybridSearchResultEntry> {
            let answer = hybrid_resp(call(&h.svc, ask_op(methods, k, predicate)).await);
            assert_eq!(answer.error, None);
            answer.results
        }

        fn keys_in_order(results: &[HybridSearchResultEntry]) -> Vec<&str> {
            results.iter().map(|r| r.key.as_str()).collect()
        }

        /// Gives the map a vector index with an entry for each of `keys`, ever farther
        /// from the vector `ask` searches for.
        fn index_vectors(h: &Harness, keys: &[String]) -> Arc<VectorIndex> {
            let registry = h.index_factory.register_map(M);
            registry.add_vector_index("v", 2, topgun_core::vector::DistanceMetric::Cosine);
            let index = registry.get_vector_index("v").unwrap();
            for (at, key) in keys.iter().enumerate() {
                #[allow(clippy::cast_precision_loss)]
                let angle = at as f32 / keys.len() as f32;
                let vector = topgun_core::vector::Vector::F32(vec![angle.cos(), angle.sin()]);
                let bytes = rmp_serde::to_vec_named(&vector).unwrap();
                let record = rmpv::Value::Map(vec![("v".into(), rmpv::Value::Binary(bytes))]);
                index.insert(key, &record);
            }
            assert_eq!(index.commit_pending(), keys.len() as u64);
            index
        }

        /// TG-SRCH-002 (f): an expired record, and one that cannot be read, takes no
        /// place among the `k`, whatever the methods.
        #[tokio::test]
        async fn a_hit_that_is_no_result_takes_no_place() {
            use crate::storage::expiry::ManualClock;
            use crate::storage::factory::ttl_fixture::{expired_now, wall_stamp, TTL_MS};
            use WireSearchMethod::{Exact, FullText, Semantic};

            let w = wall_stamp();
            let clock = Arc::new(ManualClock::new(w));
            let h = harness_at(Arc::clone(&clock) as _);
            let mut nearest = Vec::new();
            for n in 0..12 {
                let key = format!("gone{n:02}");
                h.store.put_row(M, &key, rec(TERM, "open", w, Some(TTL_MS)));
                nearest.push(key);
            }
            h.store.put_row(M, "broken", rec(TERM, "open", w, None));
            nearest.push("broken".to_string());
            for n in 0..30 {
                let key = format!("kept{n:02}");
                h.store
                    .put_row(M, &key, rec(&padded(n + 1), "open", w, None));
                nearest.push(key);
            }
            index_vectors(&h, &nearest);
            // The text index is filled while all of them are visible.
            assert_eq!(search(&h.svc).await.results.len(), 10);
            h.factory
                .get_or_create(M, hash_to_partition("broken"))
                .evict("broken", false);
            h.store.fail_loads(M, "broken");
            clock.set(expired_now());

            let wanted: Vec<_> = (0..10).map(|n| format!("kept{n:02}")).collect();
            for predicate in [None, Some(status_open())] {
                for methods in [
                    &[FullText][..],
                    &[Semantic],
                    &[FullText, Semantic],
                    &[Exact, FullText, Semantic],
                ] {
                    let found = ask(&h, methods, 10, predicate.clone()).await;
                    let label = format!("{methods:?}, predicate: {}", predicate.is_some());
                    assert_eq!(keys_in_order(&found), wanted, "{label}");
                }
            }
        }

        /// TG-SRCH-002 (e): one read of a key serves every method, the check and the
        /// value, also where the index is asked twice.
        #[tokio::test]
        async fn a_hybrid_search_reads_each_key_once() {
            use WireSearchMethod::{Exact, FullText, Semantic};
            let h = harness();
            store_mixed(&h, 200, 20);
            let keys: Vec<_> = (0..200).map(|i| format!("k{i:05}")).collect();
            index_vectors(&h, &keys);
            READS.take();
            let found = ask(&h, &[Exact, FullText, Semantic], 10, Some(status_open())).await;
            let mut reads = READS.take();
            assert_eq!(found.len(), 10);
            for row in &found {
                let value = row.value.as_ref().expect("the record");
                assert_eq!(value["status"].as_str(), Some("open"), "{row:?}");
                assert_eq!(row.method_scores.len(), 3, "{row:?}");
            }
            assert!(reads.len() > 40, "more than one round: {}", reads.len());
            reads.sort();
            let all = reads.len();
            reads.dedup();
            assert_eq!(reads.len(), all, "a key was read twice");
        }

        /// TG-SRCH-002 (e): a record is judged as it is read, not as it was ranked, and
        /// the record that was judged is the one returned.
        #[tokio::test]
        async fn a_record_changed_after_the_ranking_is_judged_as_it_is_read() {
            let h = harness();
            for key in ["a", "b", "c", "d"] {
                h.store.put_row(M, key, rec(TERM, "open", 1_000, None));
            }
            let mut hold = h.svc.rank_hold.arm(M);
            let change = async {
                hold.wait_reached().await;
                let store = |key: &'static str, value| {
                    let store = h.factory.get_or_create(M, hash_to_partition(key));
                    let token = KeyWriteToken::for_test(M, key);
                    async move {
                        store
                            .put(&token, key, value, CallerProvenance::Client)
                            .await
                            .unwrap();
                    }
                };
                store("a", rec(TERM, "closed", 2_000, None)).await;
                store("b", rec("changed", "open", 2_000, None)).await;
                store("d", rec(TERM, "closed", 2_000, None)).await;
                hold.release();
            };
            let methods = [WireSearchMethod::FullText];
            let search = ask(&h, &methods, 10, Some(status_open()));
            let (found, ()) = tokio::join!(search, change);
            assert_eq!(keys_in_order(&found), ["b", "c"]);
            let text = found[0].value.as_ref().map(|value| value["text"].as_str());
            assert_eq!(text, Some(Some("changed")));
        }

        /// TG-SRCH-002 (e): the key of an OR-Map holds several values and no record, so
        /// no predicate can match it.
        #[tokio::test]
        async fn a_key_of_an_or_map_is_a_result_without_a_predicate_only() {
            let h = harness();
            let entry = crate::storage::record::OrMapEntry {
                value: Value::Map(BTreeMap::from([
                    ("text".to_string(), Value::String(TERM.to_string())),
                    ("status".to_string(), Value::String("open".to_string())),
                ])),
                tag: "t".to_string(),
                timestamp: crate::storage::factory::ttl_fixture::ts(1_000),
                ttl_ms: None,
            };
            let set = RecordValue::OrMap {
                records: vec![entry],
                tombstones: Vec::new(),
            };
            h.store.put_row(M, "set", set);
            let methods = [WireSearchMethod::FullText];
            let found = ask(&h, &methods, 10, None).await;
            assert_eq!(keys_in_order(&found), ["set"]);
            assert_eq!(found[0].value, None);
            let not = PredicateNode {
                op: PredicateOp::Not,
                children: Some(vec![on_text(PredicateOp::Eq, "other")]),
                ..PredicateNode::default()
            };
            for predicate in [status_open(), not] {
                assert!(ask(&h, &methods, 10, Some(predicate)).await.is_empty());
            }
        }

        /// TG-SRCH-002 (f): a text is ranked once if the index has no more hits, and
        /// twice at the most. Ranks are counted among the hits that match.
        #[tokio::test]
        async fn a_text_is_ranked_twice_at_the_most() {
            let methods = [WireSearchMethod::FullText];
            let h = harness();
            store_mixed(&h, 3, 1);
            RANKINGS.set(0);
            assert_eq!(ask(&h, &methods, 10, None).await.len(), 3);
            assert_eq!(RANKINGS.get(), 1, "three hits");
            for _ in 0..2 {
                assert!(
                    ask(&h, &methods, 10, Some(on_text(PredicateOp::Eq, "none")))
                        .await
                        .is_empty()
                );
            }
            assert_eq!(RANKINGS.get(), 3, "three hits, none matches");

            let h = harness();
            for n in 0..2_995 {
                let row = rec(TERM, "closed", 1_000, None);
                h.store.put_row(M, &format!("k{n:04}"), row);
            }
            for n in 0..5 {
                let row = rec(&padded(5 + n), "open", 1_000, None);
                h.store.put_row(M, &format!("last{n}"), row);
            }
            RANKINGS.set(0);
            WORD_LISTS.set(0);
            let found = ask(&h, &methods, 10, Some(status_open())).await;
            assert_eq!(
                keys_in_order(&found),
                ["last0", "last1", "last2", "last3", "last4"]
            );
            let scores: Vec<_> = found.iter().map(|row| row.score).collect();
            assert_eq!(scores, [61.0, 62.0, 63.0, 64.0, 65.0].map(|n| 1.0 / n));
            assert_eq!(RANKINGS.get(), 2, "the only matches rank last");
            assert_eq!(
                WORD_LISTS.get(),
                0,
                "nobody reads the words of a hybrid hit"
            );
        }

        /// TG-SRCH-002 (f): at most 10,000 hits of the text are looked at, and the walk
        /// lets others run at least every 256 reads.
        #[tokio::test]
        async fn a_search_looks_at_no_more_than_its_bound() {
            let h = harness();
            for n in 0..12_000 {
                let row = rec(TERM, "closed", 1_000, None);
                h.store.put_row(M, &format!("k{n:05}"), row);
            }
            h.store
                .put_row(M, "last", rec(&padded(9), "open", 1_000, None));
            assert_eq!(search(&h.svc).await.results.len(), 10);
            READS.take();
            let methods = [WireSearchMethod::FullText];
            let search = ask(&h, &methods, 10, Some(status_open()));
            let (found, turns) = crate::service::domain::predicate::turns_of_others(search).await;
            assert_eq!(keys_in_order(&found), [""; 0]);
            assert_eq!(READS.take().len(), 10_000);
            assert!(turns >= 10_000 / 256, "{turns} turns of others");
            // More than the bound is the bound, and no size of anything.
            assert_eq!(ask(&h, &methods, u32::MAX, None).await.len(), 10_000);
            assert!(ask(&h, &methods, 0, None).await.is_empty());
        }

        /// TG-SRCH-002 (f): a vector index leaves out removed keys after it has cut its
        /// list, so the number of its hits does not say whether there are more.
        #[tokio::test]
        async fn a_semantic_search_goes_past_removed_keys() {
            let h = harness();
            store_mixed(&h, 1_000, 1);
            let keys: Vec<_> = (0..1_000).map(|i| format!("k{i:05}")).collect();
            let index = index_vectors(&h, &keys);
            for key in &keys[..300] {
                index.remove_key(key);
            }
            for predicate in [None, Some(status_open())] {
                let found = ask(&h, &[WireSearchMethod::Semantic], 10, predicate).await;
                assert_eq!(keys_in_order(&found), keys[300..310]);
            }
        }

        /// TG-SRCH-002 (f): the text index is made ready once for a search, also if the
        /// map is written between its rounds.
        #[tokio::test]
        async fn the_rounds_of_a_search_share_one_population() {
            let h = harness();
            store_mixed(&h, 200, 200);
            let before = started(&h);
            let mut hold = h.svc.rank_hold.arm(M);
            let written = async {
                hold.wait_reached().await;
                write(&h, "new", TERM).await;
                hold.release();
            };
            RANKINGS.set(0);
            let methods = [WireSearchMethod::FullText];
            let search = ask(&h, &methods, 10, Some(status_open()));
            let (found, ()) = tokio::join!(search, written);
            assert_eq!(keys_in_order(&found), ["k00000"]);
            assert_eq!((RANKINGS.get(), started(&h) - before), (2, 1));
        }

        /// The rows of the live search `id` in the server's view of them.
        fn rows_of(h: &Harness, id: &str) -> BTreeMap<String, Option<rmpv::Value>> {
            let subs = h.svc.hybrid_registry.get_subscriptions_for_map(M);
            let sub = subs.iter().find(|sub| sub.subscription_id == id).unwrap();
            let rows = sub.current_results.iter();
            rows.map(|row| (row.key().clone(), row.value().value.clone()))
                .collect()
        }

        /// Registers a seeded live search of the map with its record in each row.
        fn live(h: &Harness, id: &str, method: SearchMethod, k: usize, predicate: PredicateNode) {
            let sub = HybridSearchSubscription::new(
                id.to_string(),
                h.conn,
                M.to_string(),
                TERM.to_string(),
                vec![method],
                k,
                None,
                Some(predicate),
                true,
                None,
            );
            h.svc.hybrid_registry.register(sub);
        }

        /// TG-SRCH-002 (g): the live searches of a map share the records a pass reads,
        /// each judges them for itself, and those with one text share its ranking. What
        /// does not fit is read again and gives the same rows.
        #[tokio::test]
        async fn a_pass_reads_and_ranks_once_for_all_its_searches() {
            let mut views = Vec::new();
            for room in [10_000, 2] {
                let h = harness();
                store_mixed(&h, 60, 2);
                search(&h.svc).await;
                let engine = Arc::clone(h.svc.hybrid_engine.get().unwrap());
                engine.shared_keys.store(room, Ordering::Relaxed);
                let closed = PredicateNode {
                    value: Some("closed".into()),
                    ..status_open()
                };
                live(&h, "open", SearchMethod::FullText, 100, status_open());
                live(&h, "closed", SearchMethod::FullText, 100, closed.clone());
                live(&h, "exact", SearchMethod::Exact, 100, closed);
                READS.take();
                RANKINGS.set(0);
                pass(&h).await;
                let reads = READS.take();
                assert_eq!(RANKINGS.get(), 1, "one text, one number of hits");
                if room > 60 {
                    assert_eq!(reads.len(), 60, "each key once");
                } else {
                    assert!(reads.len() > 140, "two keys are shared: {}", reads.len());
                }
                let rows = ["open", "closed", "exact"].map(|id| rows_of(&h, id));
                for (rows, status) in rows.iter().zip(["open", "closed", "closed"]) {
                    assert_eq!(rows.len(), 30);
                    for row in rows.values() {
                        assert_eq!(row.as_ref().unwrap()["status"].as_str(), Some(status));
                    }
                }
                views.push(rows);
            }
            assert_eq!(views[0], views[1]);
        }

        /// TG-SRCH-002 (g): a pass tells of the rows that changed, one by one up to 50 of
        /// them, `LEAVE`s included. Beyond that it sends the `LEAVE`s and one whole
        /// answer, so 200 rows that all make way fit in the queue. An error that ends
        /// adds no second one.
        #[tokio::test]
        async fn a_pass_sends_the_changed_rows_or_one_whole_answer() {
            let mut h = harness();
            live(&h, "live", SearchMethod::Exact, 200, status_open());
            // An `exact` search orders its rows by their keys.
            let put = |h: &Harness, name: &str, n: usize| {
                for i in 0..n {
                    let row = rec("x", "open", 1_000, None);
                    h.store.put_row(M, &format!("{name}{i:03}"), row);
                }
            };
            let count = |told: &[String], change: &str| {
                let of = told.iter().filter(|frame| frame.starts_with(change));
                of.count()
            };
            put(&h, "m", 50);
            pass(&h).await;
            let all = told(&mut h, "live");
            assert_eq!((count(&all, "ENTER"), all.len()), (50, 50));
            pass(&h).await;
            assert_eq!(told(&mut h, "live"), [""; 0], "no row changed");

            put(&h, "n", 51);
            pass(&h).await;
            let all = told(&mut h, "live");
            assert_eq!((count(&all, "all"), all.len()), (1, 1), "{all:?}");
            assert_eq!(rows_of(&h, "live").len(), 101);
            pass(&h).await;
            assert_eq!(told(&mut h, "live"), [""; 0], "the answer told all of it");

            put(&h, "o", 99);
            pass(&h).await;
            told(&mut h, "live");
            put(&h, "f", 25);
            pass(&h).await;
            let all = told(&mut h, "live");
            assert_eq!((count(&all, "LEAVE"), count(&all, "ENTER")), (25, 25));
            assert_eq!(all.len(), 50);
            put(&h, "e", 26);
            pass(&h).await;
            let all = told(&mut h, "live");
            assert_eq!((count(&all, "LEAVE"), count(&all, "all")), (26, 1));
            assert_eq!(all.len(), 27);

            put(&h, "a", 200);
            pass(&h).await;
            let conn = h.svc.connection_registry.get(h.conn).unwrap();
            assert!(!conn.owed_closed(), "the frames fit in the queue");
            let all = told(&mut h, "live");
            assert_eq!((count(&all, "LEAVE"), all.len()), (200, 201));
            let wanted: Vec<_> = (0..200).map(|i| format!("a{i:03}")).collect();
            assert_eq!(all[200], format!("all {wanted:?}"));

            let engine = Arc::clone(h.svc.hybrid_engine.get().unwrap());
            let slow = HashMap::from([("open".to_string(), Duration::from_secs(1))]);
            *engine.slowed.lock() = slow;
            pass(&h).await;
            assert_eq!(told(&mut h, "live").len(), 1, "the error");
            engine.slowed.lock().clear();
            put(&h, "0", 60);
            pass(&h).await;
            let all = told(&mut h, "live");
            assert_eq!((count(&all, "LEAVE"), count(&all, "all")), (60, 1));
            assert_eq!(all.len(), 61);
        }

        /// TG-SRCH-002 (g): the writer of a connection lets small messages pass a large
        /// answer (`TG-WS-004`). One that a pass sends must not be passed by the updates
        /// of the next pass, which it would undo, so its type is not written as the
        /// writer looks for it.
        #[tokio::test]
        async fn no_update_passes_the_whole_answer_of_a_pass() {
            const ORDERED: &[u8] = b"\x82\xa4type\xd9\x12HYBRID_SEARCH_RESP";
            let h = harness();
            live(&h, "live", SearchMethod::Exact, 200, status_open());
            store_mixed(&h, 60, 1);
            pass(&h).await;
            let frame = h.rx.try_recv().expect("a frame");
            let bytes = frame.payload().expect("a message");
            assert!(bytes.starts_with(ORDERED), "{:x?}", &bytes[..24]);
            let answer = hybrid_resp(rmp_serde::from_slice(bytes).unwrap());
            assert_eq!(
                (answer.request_id.as_str(), answer.results.len()),
                ("live", 60)
            );
        }

        /// A live search of the map for the term by `fullText`, opened over the wire.
        fn text_live(h: &Harness, id: &str, k: u32, predicate: Option<PredicateNode>) -> Operation {
            changed(h, make_hybrid_sub_op(M, TERM, id), |payload| {
                payload.k = k;
                payload.predicate = predicate;
            })
        }

        /// TG-LIVE-002: no pass overtakes the first answer of a live hybrid search. The
        /// handler queues it before a pass may look at the search, and as a message that
        /// nothing passes, so also a whole answer of a pass comes after it.
        #[tokio::test]
        async fn the_first_answer_is_in_the_queue_before_a_pass_sends_one() {
            let h = harness();
            store_mixed(&h, 60, 1);
            let mut hold = h.svc.seeded_hold.arm("live");
            let subscribe = call(&h.svc, text_live(&h, "live", 100, None));
            let written = async {
                hold.wait_reached().await;
                write_batch(&h, "new", doc(TERM)).await;
                pass(&h).await;
                hold.release();
            };
            let (returned, ()) = tokio::join!(subscribe, written);
            let mut answers = Vec::new();
            while let Ok(frame) = h.rx.try_recv() {
                let bytes = frame.payload().unwrap();
                assert!(bytes.starts_with(b"\x82\xa4type\xd9\x12HYBRID_SEARCH_RESP"));
                answers.push(hybrid_resp(rmp_serde::from_slice(bytes).unwrap()));
            }
            if let Message::HybridSearchResp { payload } = returned {
                answers.push(payload);
            }
            let has = |at: usize| hybrid_keys(&answers[at]).contains(&"new".to_string());
            assert!(!has(0), "the first answer came after that of the pass");
            assert!(has(answers.len() - 1));
        }

        /// TG-LIVE-002: with a full queue the first answer is returned, as every other
        /// answer: a subscribe neither waits for the queue nor ends its connection.
        #[tokio::test]
        async fn a_subscribe_with_a_full_queue_returns_its_answer() {
            let mut h = harness();
            store_mixed(&h, 3, 1);
            let handle = fill_queue(&mut h);
            let answer = call(&h.svc, text_live(&h, "live", 10, None)).await;
            assert_eq!(hybrid_resp(answer).results.len(), 3);
            assert!(!handle.owed_closed());
        }

        /// TG-SRCH-002 (g): the whole answers that wait for one connection are bounded
        /// by their bytes. A client that reads too slowly for them is disconnected. One
        /// alone is sent whatever its size.
        #[tokio::test]
        async fn the_whole_answers_that_wait_for_a_connection_are_bounded() {
            const MIB: usize = 1024 * 1024;
            let body = |len: usize| format!("{TERM} {}", "x".repeat(len));
            for (len, passes) in [(50_000, 12), (320_000, 1)] {
                let h = harness();
                for n in 0..60 {
                    let row = rec(&body(len), "open", 1_000, None);
                    h.store.put_row(M, &format!("k{n}"), row);
                }
                let answer = call(&h.svc, text_live(&h, "live", 100, None)).await;
                assert_eq!(opened(&h, answer).results.len(), 60);
                let conn = h.svc.connection_registry.get(h.conn).unwrap();
                for n in 0..passes {
                    write_batch(&h, &format!("new{n}"), doc(TERM)).await;
                    pass(&h).await;
                }
                let mut waiting = 0;
                while let Ok(frame) = h.rx.try_recv() {
                    waiting += frame.payload().map_or(0, <[u8]>::len);
                }
                assert!(h.svc.waiting_answers.is_empty(), "none waits any more");
                if passes == 1 {
                    assert!(waiting > 17 * MIB && !conn.owed_closed(), "{waiting}");
                } else {
                    assert!(waiting <= 17 * MIB, "{waiting} bytes wait");
                    assert!(conn.owed_closed(), "the loss was not acted on");
                }
            }
        }

        /// TG-SRCH-002 (g): a pass with one search shares nothing, and one with more
        /// shares records up to a number of bytes. The rows are the same.
        #[tokio::test]
        async fn what_the_searches_of_a_pass_share_is_bounded() {
            let mut views = Vec::new();
            for (searches, bytes) in [(1, usize::MAX), (3, usize::MAX), (3, 5_000)] {
                let h = harness();
                store_mixed(&h, 60, 2);
                search(&h.svc).await;
                let engine = Arc::clone(h.svc.hybrid_engine.get().unwrap());
                engine.shared_bytes.store(bytes, Ordering::Relaxed);
                for n in 0..searches {
                    let id = format!("live{n}");
                    live(&h, &id, SearchMethod::FullText, 100, status_open());
                }
                SHARED_BYTES.set(0);
                pass(&h).await;
                let shared = SHARED_BYTES.get();
                match (searches, bytes) {
                    (1, _) => assert_eq!(shared, 0, "nobody to share with"),
                    (_, 5_000) => assert!((1..=5_000).contains(&shared), "{shared}"),
                    _ => assert!(shared > 5_000, "{shared}"),
                }
                let rows = rows_of(&h, "live0");
                assert_eq!(rows.len(), 30);
                views.push(rows);
            }
            assert!(views.iter().all(|view| *view == views[0]));
        }

        /// TG-SRCH-002 (e): a search that returns no values holds no records.
        #[tokio::test]
        async fn a_search_without_values_holds_no_record() {
            let h = harness();
            store_mixed(&h, 60, 1);
            for (include_value, bodies) in [(true, 60), (false, 0)] {
                let mut op = ask_op(&[WireSearchMethod::FullText], 100, Some(status_open()));
                if let Operation::HybridSearch { payload, .. } = &mut op {
                    payload.include_value = Some(include_value);
                }
                BODIES.set(0);
                let found = hybrid_resp(call(&h.svc, op).await).results;
                assert_eq!(found.len(), 60);
                assert!(found.iter().all(|row| row.value.is_some() == include_value));
                assert_eq!(BODIES.get(), bodies, "include_value: {include_value}");
            }
        }

        /// TG-SRCH-002 (g): a pass that began before a live search was replaced sends it
        /// neither rows nor an error under the id that is now another search.
        #[tokio::test]
        async fn a_pass_sends_a_replaced_live_search_nothing() {
            let mut h = harness();
            let registry = h.index_factory.register_map(M);
            registry.add_vector_index("v", 2, topgun_core::vector::DistanceMetric::Cosine);
            store_mixed(&h, 6, 2);
            search(&h.svc).await;
            let closed = PredicateNode {
                value: Some("closed".into()),
                ..status_open()
            };
            let log = crate::network::handlers::auth::refusal_log::LogCapture::start(
                tracing::Level::ERROR,
            );
            for fails in [false, true] {
                if fails {
                    let mut sub = make_hybrid_sub_op(M, "", "live");
                    sub = changed(&h, sub, |payload| {
                        payload.methods = vec![WireSearchMethod::Semantic];
                        payload.query_vector = Some(wire_vector(&[1.0, 0.0]));
                    });
                    opened(&h, call(&h.svc, sub).await);
                } else {
                    live(&h, "live", SearchMethod::FullText, 100, closed.clone());
                }
                // Who else holds the search does not say whether it is registered.
                let _elsewhere = h.svc.hybrid_registry.get_subscriptions_for_map(M);
                let mut hold = h.svc.subscribe_hold.arm("live");
                let replaced = async {
                    hold.wait_reached().await;
                    let op = text_live(&h, "live", 100, Some(status_open()));
                    let answer = opened(&h, call(&h.svc, op).await);
                    assert_eq!(answer.results.len(), 3);
                    let engine = h.svc.hybrid_engine.get().unwrap();
                    engine.vector_panic.store(fails, Ordering::Relaxed);
                    hold.release();
                };
                tokio::join!(pass(&h), replaced);
                assert_eq!(told(&mut h, "live"), [""; 0], "fails: {fails}");
                // Nor does the log name a failure of a search that nobody has.
                tracing::error!("the line of the test");
                assert!(log.one_line("no other").contains("the line of the test"));
            }
        }

        /// Stores 60 rows that hold the term, of about 6 MB together.
        fn store_large(h: &Harness) {
            let body = format!("{TERM} {}", "x".repeat(100_000));
            for n in 0..60 {
                let row = rec(&body, "open", 1_000, None);
                h.store.put_row(M, &format!("k{n:02}"), row);
            }
        }

        /// Opens `ids` as live searches of these rows and leaves their answers in the queue.
        async fn open_large(h: &Harness, ids: &[&str]) {
            for id in ids {
                let answer = call(&h.svc, text_live(h, id, 100, None)).await;
                let queued = matches!(answer, Message::HybridSearchUnsub { .. });
                assert!(queued, "{id}: the handler returned its answer");
            }
        }

        /// TG-LIVE-002: a first answer is queued by its handler however many bytes wait. One
        /// that is returned could be passed by the answer of a pass.
        #[tokio::test]
        async fn a_first_answer_is_queued_whatever_waits_before_it() {
            let h = harness();
            store_large(&h);
            open_large(&h, &["one", "two", "three", "late"]).await;
            let waiting = *h.svc.waiting_answers.get(&h.conn).expect("answers wait");
            assert!(waiting > 20 * 1024 * 1024, "the last one counts: {waiting}");

            for id in ["one", "two", "three"] {
                assert_eq!(h.rx.answer(id).results.len(), 60);
                assert!(h.svc.hybrid_registry.unregister(h.conn, id).is_some());
            }
            write_batch(&h, "new", doc(TERM)).await;
            pass(&h).await;
            let mut rows = Vec::new();
            while let Ok(frame) = h.rx.try_recv() {
                let bytes = frame.payload().unwrap();
                assert!(bytes.starts_with(b"\x82\xa4type\xd9\x12HYBRID_SEARCH_RESP"));
                let answer = hybrid_resp(rmp_serde::from_slice(bytes).unwrap());
                assert_eq!(answer.request_id, "late");
                rows.push(answer.results.len());
            }
            assert_eq!(rows.first(), Some(&60), "the first answer comes first");
            assert_eq!(rows.last(), Some(&61));
        }

        /// TG-LIVE-003: a search that was left while its answer was encoded is owed nothing,
        /// so an answer too large to wait does not end the connection for the others.
        #[tokio::test]
        async fn an_answer_to_a_search_that_was_left_ends_no_connection() {
            let h = harness();
            store_large(&h);
            open_large(&h, &["one", "two", "left"]).await;
            let conn = h.svc.connection_registry.get(h.conn).unwrap();
            let subs = h.svc.hybrid_registry.get_subscriptions_for_map(M);
            let sub = subs.iter().find(|sub| sub.subscription_id == "left");
            let sub = sub.expect("it is registered");
            let waiting = || *h.svc.waiting_answers.get(&h.conn).expect("answers wait");
            let before = waiting();

            assert!(h.svc.hybrid_registry.unregister(h.conn, "left").is_some());
            h.svc.send_answer(sub, vec![], 0, None);
            assert!(!conn.owed_closed(), "the connection ended");
            assert_eq!(waiting(), before, "nothing was queued");
            // One that is registered has lost an answer it was owed.
            let one = subs
                .iter()
                .find(|sub| sub.subscription_id == "one")
                .unwrap();
            h.svc.send_answer(one, vec![], 0, None);
            assert!(conn.owed_closed());
        }

        /// An embedding provider that answers once it is let go.
        #[derive(Default)]
        struct WaitingProvider {
            asked: tokio::sync::Notify,
            go: tokio::sync::Notify,
        }

        #[async_trait]
        impl crate::service::domain::embedding::EmbeddingProvider for WaitingProvider {
            async fn embed(
                &self,
                _text: &str,
            ) -> Result<Vec<f32>, crate::service::domain::embedding::EmbeddingError> {
                self.asked.notify_one();
                self.go.notified().await;
                Ok(vec![1.0, 0.0])
            }
            fn dimension(&self) -> u16 {
                2
            }
            fn name(&self) -> &'static str {
                "waiting"
            }
        }

        /// TG-SRCH-002 (c): a vector index made again while the provider is asked is the
        /// one the subscribe reads.
        #[tokio::test]
        async fn a_subscribe_reads_the_vector_index_that_is_there_after_its_embedding() {
            let provider = Arc::new(WaitingProvider::default());
            let clock = Arc::new(topgun_core::hlc::SystemClock);
            let h = harness_with(clock, Some(Arc::clone(&provider) as _));
            store_mixed(&h, 1, 1);
            index_vectors(&h, &[]);
            let op = changed(&h, make_hybrid_sub_op(M, TERM, "live"), |payload| {
                payload.methods = vec![WireSearchMethod::Semantic];
            });
            let replaced = async {
                provider.asked.notified().await;
                index_vectors(&h, &["k00000".to_string()]);
                provider.go.notify_one();
            };
            let (answer, ()) = tokio::join!(call(&h.svc, op), replaced);
            assert_eq!(hybrid_keys(&opened(&h, answer)), ["k00000"]);
        }
    }
}
