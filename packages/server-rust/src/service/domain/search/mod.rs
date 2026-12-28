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
pub use registry::{RegistryEntry, SubscriptionRegistry};

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use dashmap::DashMap;
use parking_lot::RwLock;
use tantivy::schema::Value as TantivyValue;
use tokio::sync::mpsc;
use tower::Service;

use topgun_core::messages::base::ChangeEventType;
use topgun_core::messages::hybrid::SearchMethod as WireSearchMethod;
use topgun_core::messages::hybrid::{
    HybridSearchPayload, HybridSearchRespPayload, HybridSearchResultEntry, HybridSearchSubPayload,
    HybridSearchUnsubPayload, HybridSearchUpdatePayload,
};
use topgun_core::messages::search::{
    SearchOptions, SearchRespPayload, SearchResultEntry, SearchUpdatePayload,
};
use topgun_core::messages::Message;

use tracing::Instrument;

use crate::network::connection::{ConnectionId, ConnectionRegistry, OutboundMessage};
use crate::service::dispatch::{catch_panic, panic_text};
use crate::service::domain::index::IndexObserverFactory;
use crate::service::domain::predicate::value_to_rmpv;
use crate::service::operation::{
    service_names, Operation, OperationContext, OperationError, OperationResponse,
};
use crate::service::registry::{ManagedService, ServiceContext};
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
}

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

/// The most results one search returns; a larger `limit` counts as this one.
/// tantivy reserves room for `limit` hits before it searches, so a client's
/// number must not reach it as it is.
const MAX_SEARCH_RESULTS: u32 = 10_000;

/// The longest text of a full-text search, in bytes.
const MAX_SEARCH_TEXT_BYTES: usize = 4_096;

/// The answer to a longer one.
const SEARCH_TEXT_TOO_LONG: &str = "the search text is too long";

/// The answer when the index a search needs cannot be built. The next search
/// tries again.
const INDEX_NOT_BUILT: &str = "the full-text index of the map could not be built";

/// The most words, as the index counts them, of a text that goes to the query
/// parser. A search costs its words times the records, and a phrase its words
/// times the length of a record, and neither gives way.
const MAX_PARSED_WORDS: usize = 16;

/// The most different words of any other text that are searched.
const MAX_SEARCHED_WORDS: usize = 64;

/// What an indexing thread of a writer buffers before it starts another segment,
/// in bytes.
const WRITER_BUFFER_BYTES: usize = 50_000_000;

/// The indexing threads of a filling; a batch has one. A filling holds the lock
/// that every search of the node waits for, as a batch does, but for all records
/// of a map. The three buffer up to 150 MB, and up to 10,000 records wait for them.
const FILLING_THREADS: usize = 3;

/// A batch merges only segments of at most this many records, because every
/// search of the node waits while it does. With records of 1 KB, batches of up to
/// 100 took at most 0.14 s on a Mac, new and rewritten records alike. A batch
/// that drains a full queue holds up to 10,000 events, and takes longer.
///
/// The segments that are left grow with the map while it is watched: one for
/// about every 1,600 new records in batches of 100, 256 for 400,000. Each batch
/// and each search opens all of them. Rewriting leaves a number that levels off,
/// because a segment merges again once enough of it was rewritten, and that grows
/// with the map: about 75 after 150,000 rewrites of 100,000 records.
/// The index is built anew, with few segments, by the first search after a write
/// that nobody watched, that the queue refused or that could not be indexed.
const MAX_MERGED_IN_A_BATCH: usize = 600;

/// Segments of up to this many records are merged as if they were of one size.
/// Larger ones are merged with those of their own size only, so a segment that
/// has grown is not written again with every few small ones.
const SMALL_SEGMENT: u32 = 50;

/// How many segments of one size a batch merges into one, at the least.
const MERGED_TOGETHER: usize = 4;

/// The most events a batch holds, those of a failed one included.
const MAX_BATCH_EVENTS: usize = 10_000;

/// How long after a failed batch its events are tried again.
const BATCH_RETRY: Duration = Duration::from_secs(1);

/// Tells the changes of records from the fillings of indexes that came after
/// them. An event takes its number when its change is in the record store, and a
/// filling takes one before it reads the store, so an index already holds the
/// change of every event with a lower number, or a later one.
///
/// Not of a record that was evicted from memory before the filling read it: a
/// filling reads the records in memory only. Such a record is not found until it
/// is written again.
static CLOCK: AtomicU64 = AtomicU64::new(1);

fn tick() -> u64 {
    CLOCK.fetch_add(1, Ordering::AcqRel)
}

/// Per-map tantivy index backed by a RAM directory.
///
/// Fixed schema: `_key` (STRING | STORED, indexed but not tokenized) and
/// `_all_text` (TEXT, indexed with tokenization). All string values from a
/// record's `MsgPack` map are concatenated into `_all_text`. Per-field indexing
/// is deferred to a future spec.
///
/// It holds no thread: a writer, which has up to eight, lives for one [`write`].
///
/// [`write`]: TantivyMapIndex::write
pub struct TantivyMapIndex {
    index: tantivy::Index,
    reader: tantivy::IndexReader,
    /// Cached schema fields to avoid repeated schema lookups.
    key_field: tantivy::schema::Field,
    all_text_field: tantivy::schema::Field,
    /// The number its filling took from [`CLOCK`], 0 without a filling. An event
    /// with a lower one is not written to it: that would put an old text back
    /// when a later write of the key was left to the filling.
    covers: u64,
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
        })
    }

    /// Writes `docs` in one commit, visible to every later search: the text of
    /// each key in place of the one it had, `None` removes the key. A `filling`
    /// merges nothing, a batch only small segments: the caller holds the lock that
    /// every search of the node waits for.
    ///
    /// # Errors
    ///
    /// No writer could be made, or a write or the commit failed. The index is
    /// then as before, or holds all of `docs`; writing them again is right in
    /// both cases.
    pub fn write<K: AsRef<str>>(
        &self,
        filling: bool,
        docs: impl IntoIterator<Item = (K, Option<String>)>,
    ) -> tantivy::Result<()> {
        use tantivy::doc;
        use tantivy::indexer::{LogMergePolicy, NoMergePolicy};
        use tantivy::schema::Term;

        #[cfg(test)]
        injected(WriteFault::Make)?;
        let threads = if filling { FILLING_THREADS } else { 1 };
        let mut writer: tantivy::IndexWriter = self
            .index
            .writer_with_num_threads(threads, threads * WRITER_BUFFER_BYTES)?;
        if filling {
            writer.set_merge_policy(Box::new(NoMergePolicy));
        } else {
            let mut policy = LogMergePolicy::default();
            policy.set_min_num_segments(MERGED_TOGETHER);
            policy.set_max_docs_before_merge(MAX_MERGED_IN_A_BATCH);
            policy.set_min_layer_size(SMALL_SEGMENT);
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
        use tantivy::collector::TopDocs;

        let limit = options.limit.unwrap_or(10).min(MAX_SEARCH_RESULTS) as usize;
        if limit == 0 {
            // Nothing is asked for, and tantivy panics on a limit of 0.
            return Vec::new();
        }
        let min_score = options.min_score.unwrap_or(0.0);

        let searcher = self.reader.searcher();
        let Some((query, terms)) = self.text_query(query_str) else {
            return Vec::new();
        };

        let Ok(top_docs) = searcher.search(&query, &TopDocs::with_limit(limit)) else {
            return Vec::new();
        };

        top_docs
            .into_iter()
            .filter(|(score, _)| (f64::from(*score)) >= min_score)
            .filter_map(|(score, doc_addr)| {
                let doc: tantivy::TantivyDocument = searcher.doc(doc_addr).ok()?;
                let key = doc.get_first(self.key_field)?.as_str()?.to_owned();
                Some(ScoredDoc {
                    key,
                    score: f64::from(score),
                    matched_terms: terms.clone(),
                })
            })
            .collect()
    }

    /// The query a search text stands for and its `matched_terms`; `None` when
    /// it can find nothing. Ranking and scoring one document both go through
    /// here, so a live search and its first answer read a text alike.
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
    /// Runs once, before the next commit on this thread.
    static BEFORE_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn injected(at: WriteFault) -> tantivy::Result<()> {
    if at == WriteFault::Commit {
        if let Some(run) = BEFORE_COMMIT.take() {
            run();
        }
    }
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
/// operator, other than `"`, `-`, `AND` and `OR`. What the others cost does not
/// follow from the words of the text: the parser calls itself for a bracket and a
/// `NOT`, and a distance after a phrase multiplies the work on each record.
///
/// `IN` is an operator too, but only before a `[`; without one the parser cannot
/// read the text.
///
/// The list is that of `tantivy-query-grammar` 0.22: a new version of `tantivy`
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

/// Serializes a `Message` to `MsgPack` bytes for sending over the wire.
fn serialize_message(msg: &Message) -> Option<Vec<u8>> {
    rmp_serde::to_vec_named(msg).ok()
}

/// Sends a message to a connection via the registry.
fn send_to_connection(conn_reg: &ConnectionRegistry, conn_id: ConnectionId, msg: &Message) {
    if let Some(bytes) = serialize_message(msg) {
        if let Some(handle) = conn_reg.get(conn_id) {
            let _ = handle.try_send(OutboundMessage::Binary(bytes));
        }
    }
}

/// Generic unsubscribe handler used by both text-search and hybrid-search unsubscribe arms.
///
/// Removes the subscription from the registry and returns an Ack response.
/// This is a free function (not a method on `SearchService`) to avoid borrow complications
/// when both `self.registry` and `self.hybrid_registry` need to be called from within
/// the same match arm.
fn handle_unsubscribe<S: RegistryEntry>(
    registry: &SubscriptionRegistry<S>,
    subscription_id: &str,
    call_id: u64,
) -> OperationResponse {
    let _ = registry.unregister(subscription_id);
    OperationResponse::Ack { call_id }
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
        value: rmpv::Value,
        change_type: ChangeEventType,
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
    /// From [`CLOCK`], taken when the change was in the record store.
    at: u64,
    op: IndexOp,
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
}

impl SearchMutationObserver {
    /// Creates a new observer and spawns the background batch processor task.
    ///
    /// Returns a tuple of `(Self, UnboundedReceiver<String>)`. The receiver
    /// delivers mutated map names to the hybrid delta notifier task, which
    /// must be spawned by the caller (i.e., `SearchService::spawn_hybrid_notifier`).
    /// This design avoids giving the observer a reference to `SearchService`
    /// which would create a circular `Arc` dependency.
    pub fn new(
        map_name: String,
        registry: Arc<SearchRegistry>,
        hybrid_registry: Arc<HybridSearchRegistry>,
        indexes: Arc<RwLock<HashMap<String, TantivyMapIndex>>>,
        connection_registry: Arc<ConnectionRegistry>,
        config: SearchConfig,
        needs_population: Arc<DashMap<String, AtomicBool>>,
    ) -> (Self, mpsc::UnboundedReceiver<String>) {
        // Bounded so a stalled batch processor applies backpressure instead of
        // growing memory without limit. Capacity 10_000 is large enough that
        // healthy sustained write throughput never reaches it; if it does,
        // try_send returns Err(Full) and the call site logs a warn so the
        // condition becomes observable rather than a silent OOM.
        let (event_tx, event_rx) = mpsc::channel::<MutationEvent>(10_000);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);

        // Channel for hybrid delta notifications: the batch processor sends mutated
        // map names, and the caller (SearchService) receives them to call
        // notify_hybrid_subscriptions_for_map asynchronously.
        let (hybrid_notify_tx_for_task, hybrid_notify_rx) = mpsc::unbounded_channel::<String>();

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
            Arc::clone(&hybrid_registry),
            indexes,
            connection_registry,
            Duration::from_millis(config.batch_interval_ms),
            config.batch_flush_threshold,
            hybrid_notify_tx_for_task,
            Arc::clone(&needs_population),
        ));

        let observer = Self {
            map_name,
            event_tx,
            shutdown_tx,
            registry,
            hybrid_registry,
            needs_population,
        };
        (observer, hybrid_notify_rx)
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

    /// Enqueues an index operation for the batch processor (no synchronous indexing).
    ///
    /// Skips enqueue when no text-search *or* hybrid subscriptions are active for
    /// this map, avoiding tantivy indexing cost for pure write workloads. Sets the
    /// `needs_population` flag so the index is rebuilt lazily on first search query.
    /// Hybrid subscriptions also require the tantivy index to be current so they
    /// are included in the "should we index?" check.
    fn enqueue_index(&self, key: &str, value: rmpv::Value, change_type: ChangeEventType) {
        // Skip indexing when neither text-search nor hybrid subscriptions exist for this map.
        let has_text = self.registry.has_subscriptions_for_map(&self.map_name);
        let has_hybrid = self
            .hybrid_registry
            .has_subscriptions_for_map(&self.map_name);
        if !has_text && !has_hybrid {
            // Mark this map as needing population when a subscription arrives.
            mark_needs_population(&self.needs_population, &self.map_name);
            return;
        }
        if let Err(err) = self.event_tx.try_send(MutationEvent {
            map_name: self.map_name.clone(),
            at: tick(),
            op: IndexOp::Index {
                key: key.to_owned(),
                value,
                change_type,
            },
        }) {
            // A later search fills the index again and finds what is dropped here.
            mark_needs_population(&self.needs_population, &self.map_name);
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
        // Skip indexing when no subscriptions exist for this map.
        let has_text = self.registry.has_subscriptions_for_map(&self.map_name);
        let has_hybrid = self
            .hybrid_registry
            .has_subscriptions_for_map(&self.map_name);
        if !has_text && !has_hybrid {
            // Mark map as needing population so the first query triggers a full
            // rebuild that correctly excludes the removed key.
            mark_needs_population(&self.needs_population, &self.map_name);
            return;
        }
        if let Err(err) = self.event_tx.try_send(MutationEvent {
            map_name: self.map_name.clone(),
            at: tick(),
            op: IndexOp::Remove {
                key: key.to_owned(),
            },
        }) {
            // A later search fills the index again and finds what is dropped here.
            mark_needs_population(&self.needs_population, &self.map_name);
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
        let rmpv_val = record_to_rmpv(&record.value);
        self.enqueue_index(key, rmpv_val, ChangeEventType::ENTER);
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
        let rmpv_val = record_to_rmpv(&record.value);
        self.enqueue_index(key, rmpv_val, ChangeEventType::UPDATE);
    }

    fn on_remove(&self, key: &str, _record: &Record, is_backup: bool) {
        if is_backup {
            return;
        }
        self.enqueue_remove(key);
    }

    fn on_clear(&self) {
        // The store calls this before it is emptied, so a filling with a higher
        // number may still have read the old records. The batch therefore applies
        // a clear whatever its number is.
        if let Err(err) = self.event_tx.try_send(MutationEvent {
            map_name: self.map_name.clone(),
            at: tick(),
            op: IndexOp::Clear,
        }) {
            // A later search fills the index again and finds what is dropped here.
            mark_needs_population(&self.needs_population, &self.map_name);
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

/// The next search of `map_name` builds its index anew from the records in
/// memory. Those that were evicted are not found any more, also when the index
/// that is replaced held them.
fn mark_needs_population(needs_population: &DashMap<String, AtomicBool>, map_name: &str) {
    needs_population
        .entry(map_name.to_owned())
        .or_default()
        .store(true, Ordering::Release);
}

/// Converts a `RecordValue` to `rmpv::Value` for tantivy indexing.
fn record_to_rmpv(record_value: &RecordValue) -> rmpv::Value {
    match record_value {
        RecordValue::Lww { value, .. } => value_to_rmpv(value),
        RecordValue::OrMap { records } => {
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
/// runs [`BATCH_RETRY`] later, so a live search gets them late and loses none.
/// With [`MAX_BATCH_EVENTS`] held the task takes no more from the queue, whose
/// bound is then the one that counts.
#[allow(clippy::too_many_arguments)]
async fn run_batch_processor(
    mut event_rx: mpsc::Receiver<MutationEvent>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    registry: Arc<SearchRegistry>,
    hybrid_registry: Arc<HybridSearchRegistry>,
    indexes: Arc<RwLock<HashMap<String, TantivyMapIndex>>>,
    connection_registry: Arc<ConnectionRegistry>,
    batch_interval: Duration,
    batch_flush_threshold: usize,
    hybrid_notify_tx: mpsc::UnboundedSender<String>,
    needs_population: Arc<DashMap<String, AtomicBool>>,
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
        if failing
            && !registry.has_subscriptions_for_map(&map_name)
            && !hybrid_registry.has_subscriptions_for_map(&map_name)
        {
            // Nobody waits for these events, and later writes of their keys are
            // not queued any more. The next search reads the records.
            mark_needs_population(&needs_population, &map_name);
            batch.clear();
            failing = false;
            continue;
        }
        match process_batch(
            std::mem::take(&mut batch),
            &registry,
            &indexes,
            &connection_registry,
            &hybrid_notify_tx,
            &needs_population,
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
    let msg = Message::SearchUpdate {
        payload: SearchUpdatePayload {
            subscription_id: sub.subscription_id.clone(),
            key: key.to_owned(),
            value: rmpv::Value::Nil,
            score: 0.0,
            matched_terms: Vec::new(),
            change_type: ChangeEventType::LEAVE,
        },
    };
    send_to_connection(conn_reg, sub.connection_id, &msg);
}

/// Notifies subscriptions about a Clear: sends LEAVE for every cached key and
/// clears `current_results`.
fn notify_clear_subscriptions(
    registry: &SearchRegistry,
    connection_registry: &ConnectionRegistry,
    map_name: &str,
) {
    let subs = registry.get_subscriptions_for_map(map_name);
    for sub in &subs {
        let keys: Vec<String> = sub
            .current_results
            .iter()
            .map(|e| e.key().clone())
            .collect();
        for key in keys {
            sub.current_results.remove(&key);
            send_leave(connection_registry, sub, &key);
        }
    }
}

/// Re-scores a single key against all subscriptions for a map and sends
/// ENTER/UPDATE/LEAVE deltas as appropriate.
fn notify_key_subscriptions(
    index: &TantivyMapIndex,
    subs: &[Arc<SearchSubscription>],
    connection_registry: &ConnectionRegistry,
    key: &str,
    change_type: &ChangeEventType,
) {
    if *change_type == ChangeEventType::LEAVE {
        for sub in subs {
            if sub.current_results.remove(key).is_some() {
                send_leave(connection_registry, sub, key);
            }
        }
        return;
    }

    for sub in subs {
        let scored = index.score_single_document(key, &sub.query);
        match scored {
            Some(doc) => {
                let score = doc.score;
                let min_score = sub.options.min_score.unwrap_or(0.0);
                if score < min_score {
                    if sub.current_results.remove(key).is_some() {
                        send_leave(connection_registry, sub, key);
                    }
                    continue;
                }

                let delta_type = if sub.current_results.contains_key(key) {
                    ChangeEventType::UPDATE
                } else {
                    ChangeEventType::ENTER
                };

                sub.current_results.insert(
                    key.to_owned(),
                    CachedSearchResult {
                        score,
                        matched_terms: doc.matched_terms.clone(),
                    },
                );

                let msg = Message::SearchUpdate {
                    payload: SearchUpdatePayload {
                        subscription_id: sub.subscription_id.clone(),
                        key: key.to_owned(),
                        value: rmpv::Value::Nil,
                        score,
                        matched_terms: doc.matched_terms,
                        change_type: delta_type,
                    },
                };
                send_to_connection(connection_registry, sub.connection_id, &msg);
            }
            None => {
                if sub.current_results.remove(key).is_some() {
                    send_leave(connection_registry, sub, key);
                }
            }
        }
    }
}

/// The operations of one batch by map, each with the number of its event.
type OpsByMap = HashMap<String, Vec<(u64, IndexOp)>>;

/// What a batch could not write to its index: the last event of each key, after
/// the clear if there was one. Nobody was notified of them.
struct FailedBatch {
    events: Vec<MutationEvent>,
    error: String,
}

/// Writes the operations of one map to its index, after a clear if there is one.
/// Returns the index to put in the place of `index` when there was none or it is
/// cleared; an error leaves `index` as it was, or with all of the operations.
fn write_to_index(
    index: Option<&TantivyMapIndex>,
    cleared: bool,
    ops: &[(u64, IndexOp)],
) -> tantivy::Result<Option<TantivyMapIndex>> {
    let kept = index.filter(|_| !cleared);
    let fresh = match kept {
        Some(_) => None,
        None => Some(TantivyMapIndex::new()?),
    };
    if let Some(target) = kept.or(fresh.as_ref()) {
        let mut docs = ops
            .iter()
            .filter(|(at, _)| *at > target.covers)
            .filter_map(|(_, op)| match op {
                IndexOp::Index { key, value, .. } => Some((key, Some(extract_all_text(value)))),
                IndexOp::Remove { key } => Some((key, None)),
                IndexOp::Clear => None,
            })
            .peekable();
        if docs.peek().is_some() {
            target.write(false, docs)?;
        }
    }
    Ok(fresh)
}

/// Processes a batch of mutation events: indexes documents, then notifies subscribers.
///
/// Three phases:
///   1. Deduplicate per `(map_name, key)` keeping the last `IndexOp`. A `Clear` op
///      discards all prior per-key ops for that map.
///   2. Acquire WRITE lock per map, apply index/remove/clear ops, commit once.
///      A map whose index cannot be written is marked for a rebuild.
///   3. Acquire READ lock, re-score subscriptions, send ENTER/UPDATE/LEAVE deltas.
///      For `Clear` ops, send LEAVE for all cached keys and clear `current_results`.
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
    hybrid_notify_tx: &mpsc::UnboundedSender<String>,
    needs_population: &DashMap<String, AtomicBool>,
) -> Result<(), FailedBatch> {
    // --- Phase 1: Deduplicate ---
    let mut per_key_ops: HashMap<(String, String), (u64, IndexOp)> = HashMap::new();
    let mut cleared_maps: HashSet<String> = HashSet::new();

    for evt in batch {
        match evt.op {
            IndexOp::Clear => {
                per_key_ops.retain(|(m, _), _| *m != evt.map_name);
                cleared_maps.insert(evt.map_name);
            }
            IndexOp::Index { ref key, .. } | IndexOp::Remove { ref key, .. } => {
                let map_key = (evt.map_name, key.clone());
                per_key_ops.insert(map_key, (evt.at, evt.op));
            }
        }
    }

    // Group per-key ops by map_name.
    let mut ops_by_map = OpsByMap::new();
    for ((map_name, _), op) in per_key_ops {
        ops_by_map.entry(map_name).or_default().push(op);
    }
    for map_name in &cleared_maps {
        ops_by_map.entry(map_name.clone()).or_default();
    }

    // --- Phase 2: Index documents (WRITE lock, one commit per map) ---
    let mut failed: Vec<(String, String)> = Vec::new();
    {
        let mut indexes_w = indexes.write();
        for (map_name, ops) in &ops_by_map {
            let index = indexes_w.get(map_name);
            let cleared = cleared_maps.contains(map_name);
            let error = match caught(|| write_to_index(index, cleared, ops)) {
                Ok(Ok(fresh)) => {
                    if let Some(index) = fresh {
                        indexes_w.insert(map_name.clone(), index);
                    }
                    continue;
                }
                Ok(Err(error)) => error.to_string(),
                Err(panic) => panic,
            };
            // Until the events are tried again the index misses them. A search
            // that comes before that reads the records.
            mark_needs_population(needs_population, map_name);
            failed.push((map_name.clone(), error));
        }
    } // WRITE lock dropped

    let mut events = Vec::new();
    for (map_name, _) in &failed {
        let clear = cleared_maps.remove(map_name).then_some((0, IndexOp::Clear));
        let ops = ops_by_map.remove(map_name).unwrap_or_default();
        events.extend(clear.into_iter().chain(ops).map(|(at, op)| MutationEvent {
            map_name: map_name.clone(),
            at,
            op,
        }));
    }

    // --- Phase 3: Notify subscribers ---
    // A cleared map is in `ops_by_map` too.
    for (map_name, ops) in &ops_by_map {
        let notify = || {
            #[cfg(test)]
            assert!(WRITE_FAULT.get().0 != Some(WriteFault::Notify), "injected");
            if cleared_maps.contains(map_name) {
                notify_clear_subscriptions(registry, connection_registry, map_name);
            }
            let subs = registry.get_subscriptions_for_map(map_name);
            if subs.is_empty() {
                return;
            }

            let indexes_read = indexes.read();
            let Some(index) = indexes_read.get(map_name) else {
                return;
            };

            for (at, op) in ops {
                let (key, change_type) = match op {
                    IndexOp::Index {
                        key, change_type, ..
                    } => (key.as_str(), change_type),
                    // Older than the index: the key may have been written since, and
                    // no event may be left that says so.
                    IndexOp::Remove { key } if *at <= index.covers => {
                        (key.as_str(), &ChangeEventType::UPDATE)
                    }
                    IndexOp::Remove { key } => (key.as_str(), &ChangeEventType::LEAVE),
                    IndexOp::Clear => continue,
                };
                notify_key_subscriptions(index, &subs, connection_registry, key, change_type);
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
    // Send each mutated map name through the channel so the hybrid notifier task
    // can call SearchService::notify_hybrid_subscriptions_for_map asynchronously.
    for map_name in ops_by_map.into_keys() {
        let _ = hybrid_notify_tx.send(map_name);
    }
    match failed.pop() {
        Some((_, error)) => Err(FailedBatch { events, error }),
        None => Ok(()),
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
    /// Used to populate the tantivy index lazily when the first search query
    /// arrives for a map that had writes skipped due to no active subscriptions.
    record_store_factory: Arc<RecordStoreFactory>,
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
    /// after `populate_index_from_store` completes.
    needs_population: Arc<DashMap<String, AtomicBool>>,
    /// `HybridSearchEngine` wired after construction (two-phase `OnceLock` to break
    /// the circular Arc: `SearchService` -> `HybridSearchEngine` -> `SearchService`).
    hybrid_engine: OnceLock<Arc<HybridSearchEngine>>,
}

/// The answer to a search that failed.
fn search_failed(request_id: String, error: &str) -> SearchRespPayload {
    SearchRespPayload {
        request_id,
        results: Vec::new(),
        total_count: 0,
        error: Some(error.to_owned()),
    }
}

/// Runs `part` and gives a panic in it as an error text. Unwind-safe for its
/// callers: every guard `part` holds is released by the unwind, and none goes on
/// with what it left half done.
fn caught<T>(part: impl FnOnce() -> T) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(part))
        .map_err(|payload| format!("panicked: {}", panic_text(payload)))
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
        Self {
            registry,
            hybrid_registry,
            indexes,
            record_store_factory,
            index_observer_factory,
            connection_registry,
            observer_shutdown_signals: RwLock::new(Vec::new()),
            needs_population,
            hybrid_engine: OnceLock::new(),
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

    /// Spawns the hybrid delta notifier task that consumes the map-name channel
    /// produced by `SearchMutationObserver::new()`.
    ///
    /// Each map name received from the channel triggers a call to
    /// `notify_hybrid_subscriptions_for_map`, which re-evaluates all hybrid
    /// subscriptions for that map and sends ENTER/UPDATE/LEAVE deltas.
    ///
    /// The spawned task holds an `Arc<SearchService>` (cloned from `self`).
    /// Because `topgun_server` lifetimes are process-bounded the task is dropped
    /// when the process exits, so this is not a reference-cycle concern in practice.
    pub fn spawn_hybrid_notifier(self: &Arc<Self>, mut hybrid_rx: mpsc::UnboundedReceiver<String>) {
        let svc = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(map_name) = hybrid_rx.recv().await {
                // A panic ends this pass and not the task, which serves every
                // later write. Nothing is left half changed: the pass writes to
                // no index, and it sends a row before it notes it, so at worst a
                // row is sent twice.
                let pass = catch_panic(svc.notify_hybrid_subscriptions_for_map(&map_name));
                if let Err(panic_message) = pass.await {
                    tracing::error!(
                        map = ?map_name,
                        ?panic_message,
                        "bringing the live hybrid searches of a map up to date panicked; they \
                         keep their rows until its next write"
                    );
                }
            }
        });
    }

    /// Builds the tantivy index of `map_name` anew from the records of every
    /// partition that holds data for this map.
    ///
    /// The index is added when it is whole. When it cannot be built, also by a
    /// panic, there is none and the map stays marked, so the next search starts
    /// afresh.
    fn populate_index_from_store(&self, map_name: &str) -> Result<(), &'static str> {
        let mut indexes = self.indexes.write();
        // Cleared before the records are read: a write that is skipped or dropped
        // from here on marks the map again. No mark: another search has built the
        // index while this one waited for the lock.
        let marked = self
            .needs_population
            .get(map_name)
            .is_some_and(|flag| flag.swap(false, Ordering::AcqRel));
        if !marked {
            return Ok(());
        }
        let covers = tick();
        // It may hold records that were deleted while nobody watched the map.
        indexes.remove(map_name);
        let filled = caught(|| {
            let index = TantivyMapIndex {
                covers,
                ..TantivyMapIndex::new()?
            };
            let stores = self.record_store_factory.get_all_for_map(map_name);
            let docs = stores.iter().flat_map(|store| {
                let mut docs = Vec::new();
                store.for_each_boxed(
                    &mut |key, record| {
                        let text = extract_all_text(&record_to_rmpv(&record.value));
                        docs.push((key.to_owned(), Some(text)));
                    },
                    false,
                );
                docs
            });
            index.write(true, docs)?;
            Ok(index)
        });
        let error = match filled {
            Ok(Ok(index)) => {
                indexes.insert(map_name.to_owned(), index);
                return Ok(());
            }
            Ok(Err(error)) => tantivy::TantivyError::to_string(&error),
            Err(panic) => panic,
        };
        // Still under the lock, so no search takes the missing index for that of
        // a map without a record.
        mark_needs_population(&self.needs_population, map_name);
        tracing::error!(map = ?map_name, error, "{INDEX_NOT_BUILT}");
        Err(INDEX_NOT_BUILT)
    }

    /// Executes a search against the index for a map and builds `SearchResultEntry` list.
    fn execute_search(
        &self,
        map_name: &str,
        query_str: &str,
        options: &SearchOptions,
    ) -> Result<Vec<SearchResultEntry>, &'static str> {
        let scored_docs = self.search_map(map_name, query_str, options)?;
        Ok(scored_docs
            .into_iter()
            .map(|doc| {
                SearchResultEntry {
                    key: doc.key,
                    value: rmpv::Value::Nil, // client fetches full value if needed
                    score: doc.score,
                    matched_terms: doc.matched_terms,
                }
            })
            .collect())
    }

    /// Executes a BM25 full-text search against the tantivy index for `map_name`.
    ///
    /// Builds the index first when writes were not brought to it, because nobody
    /// watched the map or a batch failed. A map without an index has no record, as
    /// far as this node knows; none is made for it, because its name is the
    /// caller's choice. Returns raw `ScoredDoc` results so callers (e.g.
    /// `HybridSearchEngine`) can handle value enrichment separately.
    ///
    /// # Errors
    ///
    /// The text to give the client: `query_str` is too long, or the index could
    /// not be built.
    pub(crate) fn search_map(
        &self,
        map_name: &str,
        query_str: &str,
        options: &SearchOptions,
    ) -> Result<Vec<ScoredDoc>, &'static str> {
        if query_str.len() > MAX_SEARCH_TEXT_BYTES {
            return Err(SEARCH_TEXT_TOO_LONG);
        }
        let mut indexes = self.indexes.read();
        // Read under the lock: a filling that is under way or has failed is never
        // taken for a map without a record.
        let needs_population = self
            .needs_population
            .get(map_name)
            .is_some_and(|flag| flag.load(Ordering::Acquire));
        if needs_population {
            drop(indexes);
            self.populate_index_from_store(map_name)?;
            indexes = self.indexes.read();
        }
        Ok(indexes
            .get(map_name)
            .map(|index| index.search(query_str, options))
            .unwrap_or_default())
    }

    fn handle(&self, op: Operation) -> Result<OperationResponse, OperationError> {
        match op {
            Operation::Search { ctx: _, payload } => {
                let options = payload.options.unwrap_or_default();
                let resp_payload =
                    match self.execute_search(&payload.map_name, &payload.query, &options) {
                        Ok(results) => SearchRespPayload {
                            request_id: payload.request_id,
                            total_count: u32::try_from(results.len()).unwrap_or(u32::MAX),
                            results,
                            error: None,
                        },
                        Err(error) => search_failed(payload.request_id, error),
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
                let options = payload.options.unwrap_or_default();
                // Execute initial search. One that fails registers nothing: the
                // client would take its silence for no match.
                let results = match self.execute_search(&payload.map_name, &payload.query, &options)
                {
                    Ok(results) => results,
                    Err(error) => {
                        return Ok(OperationResponse::Message(Box::new(Message::SearchResp {
                            payload: search_failed(payload.subscription_id, error),
                        })));
                    }
                };
                let total_count = u32::try_from(results.len()).unwrap_or(u32::MAX);

                // Build subscription with initial result cache populated.
                let sub = SearchSubscription::new(
                    payload.subscription_id.clone(),
                    connection_id,
                    payload.map_name.clone(),
                    payload.query.clone(),
                    options.clone(),
                );
                for entry in &results {
                    sub.current_results.insert(
                        entry.key.clone(),
                        CachedSearchResult {
                            score: entry.score,
                            matched_terms: entry.matched_terms.clone(),
                        },
                    );
                }
                self.registry.register(sub);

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
                &payload.subscription_id,
                ctx.call_id,
            )),

            _ => Err(OperationError::WrongService),
        }
    }

    /// Handle a one-shot hybrid search request.
    ///
    /// Builds `HybridSearchParams` from the wire payload, delegates to
    /// `HybridSearchEngine::hybrid_search()`, and converts results to
    /// a `HybridSearchRespPayload`.
    async fn handle_hybrid_search(
        &self,
        _ctx: &OperationContext,
        payload: &HybridSearchPayload,
    ) -> Result<OperationResponse, OperationError> {
        let start = std::time::Instant::now();

        // Helper macro that returns an error HybridSearchRespPayload.
        macro_rules! error_resp {
            ($msg:expr) => {{
                return Ok(OperationResponse::Message(Box::new(
                    Message::HybridSearchResp {
                        payload: HybridSearchRespPayload {
                            request_id: payload.request_id.clone(),
                            results: vec![],
                            search_time_ms: elapsed_ms(start),
                            error: Some($msg.to_string()),
                        },
                    },
                )));
            }};
        }

        // 1. Resolve IndexRegistry for the target map.
        let Some(registry) = self.index_observer_factory.get_registry(&payload.map_name) else {
            error_resp!("index registry not found for map");
        };

        // 2. Decode query_vector from little-endian f32 bytes (if present).
        let query_vector_f32: Option<Vec<f32>> = if let Some(ref bytes) = payload.query_vector {
            if bytes.len() % 4 != 0 {
                error_resp!("query_vector length is not a multiple of 4");
            }
            let floats: Vec<f32> = bytes
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            Some(floats)
        } else {
            None
        };

        // 3. Convert wire SearchMethod to server-side SearchMethod.
        let methods: Vec<SearchMethod> = payload
            .methods
            .iter()
            .map(|m| match m {
                WireSearchMethod::Exact => SearchMethod::Exact,
                WireSearchMethod::FullText => SearchMethod::FullText,
                WireSearchMethod::Semantic => SearchMethod::Semantic,
            })
            .collect();

        // 4. Get the HybridSearchEngine (must be set before first hybrid search).
        let Some(engine) = self.hybrid_engine.get() else {
            error_resp!("hybrid search engine not configured");
        };

        let include_value = payload.include_value.unwrap_or(true);

        // 5. Build HybridSearchParams and run hybrid_search.
        let params = crate::service::domain::search::hybrid::HybridSearchParams {
            map_name: &payload.map_name,
            index_registry: &registry,
            query_text: &payload.query_text,
            query_vector: query_vector_f32.as_deref(),
            predicate: payload.predicate.as_ref(),
            methods: &methods,
            k: payload.k as usize,
            include_value,
        };

        let mut results = match engine.hybrid_search(params).await {
            Ok(r) => r,
            Err(e) => error_resp!(e),
        };

        // 9. Apply min_score post-filter AFTER hybrid_search() returns.
        if let Some(min_score) = payload.min_score {
            results.retain(|r| r.score >= min_score);
        }

        // 6. Convert Vec<HybridSearchResult> to Vec<HybridSearchResultEntry>.
        let entries: Vec<HybridSearchResultEntry> = results
            .into_iter()
            .map(|r| {
                // Convert server-side SearchMethod keys to wire SearchMethod keys.
                let method_scores = r
                    .method_scores
                    .into_iter()
                    .map(|(k, v)| {
                        let wire_k = match k {
                            SearchMethod::Exact => WireSearchMethod::Exact,
                            SearchMethod::FullText => WireSearchMethod::FullText,
                            SearchMethod::Semantic => WireSearchMethod::Semantic,
                        };
                        (wire_k, v)
                    })
                    .collect();
                HybridSearchResultEntry {
                    key: r.key,
                    score: r.score,
                    method_scores,
                    value: r.value,
                }
            })
            .collect();

        // 10. Return HybridSearchResp.
        Ok(OperationResponse::Message(Box::new(
            Message::HybridSearchResp {
                payload: HybridSearchRespPayload {
                    request_id: payload.request_id.clone(),
                    results: entries,
                    search_time_ms: elapsed_ms(start),
                    error: None,
                },
            },
        )))
    }

    /// Handle a hybrid search subscription request.
    ///
    /// Executes an initial hybrid search, registers the subscription, and
    /// returns the initial snapshot as a `HybridSearchRespPayload`. A search that
    /// fails is answered with its error and registers nothing: it would fail in
    /// every later pass as well, and the client would take silence for no match.
    #[allow(clippy::too_many_lines)]
    async fn handle_hybrid_search_subscribe(
        &self,
        ctx: &OperationContext,
        payload: &HybridSearchSubPayload,
    ) -> Result<OperationResponse, OperationError> {
        let connection_id = ctx.connection_id.ok_or_else(|| {
            OperationError::Internal(anyhow::anyhow!(
                "HybridSearchSubscribe requires connection_id in OperationContext"
            ))
        })?;

        // Decode query vector.
        let query_vector_f32: Option<Vec<f32>> = if let Some(ref bytes) = payload.query_vector {
            if bytes.len() % 4 != 0 {
                return Ok(OperationResponse::Message(Box::new(
                    Message::HybridSearchResp {
                        payload: HybridSearchRespPayload {
                            request_id: payload.subscription_id.clone(),
                            results: vec![],
                            search_time_ms: 0,
                            error: Some("query_vector length is not a multiple of 4".to_string()),
                        },
                    },
                )));
            }
            Some(
                bytes
                    .chunks_exact(4)
                    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect(),
            )
        } else {
            None
        };

        let methods: Vec<SearchMethod> = payload
            .methods
            .iter()
            .map(|m| match m {
                WireSearchMethod::Exact => SearchMethod::Exact,
                WireSearchMethod::FullText => SearchMethod::FullText,
                WireSearchMethod::Semantic => SearchMethod::Semantic,
            })
            .collect();

        let include_value = payload.include_value.unwrap_or(true);

        // Execute initial search snapshot.
        let start = std::time::Instant::now();
        // Not left to the search: a map without an index registry has none.
        if methods.contains(&SearchMethod::FullText)
            && payload.query_text.len() > MAX_SEARCH_TEXT_BYTES
        {
            return Ok(OperationResponse::Message(Box::new(
                Message::HybridSearchResp {
                    payload: HybridSearchRespPayload {
                        request_id: payload.subscription_id.clone(),
                        results: vec![],
                        search_time_ms: elapsed_ms(start),
                        error: Some(SEARCH_TEXT_TOO_LONG.to_owned()),
                    },
                },
            )));
        }
        let initial_resp = if let Some(engine) = self.hybrid_engine.get() {
            if let Some(registry) = self.index_observer_factory.get_registry(&payload.map_name) {
                let params = crate::service::domain::search::hybrid::HybridSearchParams {
                    map_name: &payload.map_name,
                    index_registry: &registry,
                    query_text: &payload.query_text,
                    query_vector: query_vector_f32.as_deref(),
                    predicate: payload.predicate.as_ref(),
                    methods: &methods,
                    k: payload.k as usize,
                    include_value,
                };
                match engine.hybrid_search(params).await {
                    Ok(mut results) => {
                        if let Some(min_score) = payload.min_score {
                            results.retain(|r| r.score >= min_score);
                        }
                        results
                    }
                    Err(error) => {
                        return Ok(OperationResponse::Message(Box::new(
                            Message::HybridSearchResp {
                                payload: HybridSearchRespPayload {
                                    request_id: payload.subscription_id.clone(),
                                    results: vec![],
                                    search_time_ms: elapsed_ms(start),
                                    error: Some(error.to_string()),
                                },
                            },
                        )));
                    }
                }
            } else {
                vec![]
            }
        } else {
            vec![]
        };

        // Build initial result entries and populate cache.
        let sub = HybridSearchSubscription::new(
            payload.subscription_id.clone(),
            connection_id,
            payload.map_name.clone(),
            payload.query_text.clone(),
            methods,
            payload.k as usize,
            query_vector_f32,
            payload.predicate.clone(),
            include_value,
            payload.min_score,
        );
        for r in &initial_resp {
            sub.current_results.insert(
                r.key.clone(),
                CachedHybridResult {
                    score: r.score,
                    method_scores: r.method_scores.clone(),
                    value: r.value.clone(),
                },
            );
        }
        self.hybrid_registry.register(sub);

        let entries: Vec<HybridSearchResultEntry> = initial_resp
            .into_iter()
            .map(|r| {
                let method_scores = r
                    .method_scores
                    .into_iter()
                    .map(|(k, v)| {
                        let wire_k = match k {
                            SearchMethod::Exact => WireSearchMethod::Exact,
                            SearchMethod::FullText => WireSearchMethod::FullText,
                            SearchMethod::Semantic => WireSearchMethod::Semantic,
                        };
                        (wire_k, v)
                    })
                    .collect();
                HybridSearchResultEntry {
                    key: r.key,
                    score: r.score,
                    method_scores,
                    value: r.value,
                }
            })
            .collect();

        Ok(OperationResponse::Message(Box::new(
            Message::HybridSearchResp {
                payload: HybridSearchRespPayload {
                    request_id: payload.subscription_id.clone(),
                    results: entries,
                    search_time_ms: elapsed_ms(start),
                    error: None,
                },
            },
        )))
    }

    /// Handle a hybrid search unsubscribe request.
    fn handle_hybrid_search_unsubscribe(
        &self,
        ctx: &OperationContext,
        payload: &HybridSearchUnsubPayload,
    ) -> OperationResponse {
        handle_unsubscribe(&self.hybrid_registry, &payload.subscription_id, ctx.call_id)
    }

    /// Re-evaluate all hybrid subscriptions for a map on data mutation.
    ///
    /// Compares new results against cached results and emits ENTER/UPDATE/LEAVE
    /// deltas to each subscriber's connection. Called by the hybrid notifier task
    /// spawned in `spawn_hybrid_notifier`.
    #[allow(clippy::too_many_lines)]
    pub async fn notify_hybrid_subscriptions_for_map(&self, map_name: &str) {
        let subs = self.hybrid_registry.get_subscriptions_for_map(map_name);
        if subs.is_empty() {
            return;
        }

        let Some(engine_ref) = self.hybrid_engine.get() else {
            return;
        };
        let engine = Arc::clone(engine_ref);

        let factory = Arc::clone(&self.index_observer_factory);
        let conn_reg = Arc::clone(&self.connection_registry);

        for sub in subs {
            // Use the registered IndexRegistry if available. For subscriptions that
            // only use FullText or Semantic methods, an empty registry suffices since
            // no Exact-match predicate evaluation is performed against the index.
            let owned_registry;
            let registry: &crate::service::domain::index::registry::IndexRegistry =
                if let Some(reg) = factory.get_registry(&sub.map_name) {
                    owned_registry = reg;
                    &owned_registry
                } else if sub.methods.contains(&SearchMethod::Exact) {
                    // Exact search without a registered index would return no results,
                    // but we skip rather than silently return empty deltas.
                    continue;
                } else {
                    owned_registry =
                        Arc::new(crate::service::domain::index::registry::IndexRegistry::new());
                    &owned_registry
                };

            let params = crate::service::domain::search::hybrid::HybridSearchParams {
                map_name: &sub.map_name,
                index_registry: registry,
                query_text: &sub.query_text,
                query_vector: sub.query_vector.as_deref(),
                predicate: sub.predicate.as_ref(),
                methods: &sub.methods,
                k: sub.k,
                include_value: sub.include_value,
            };

            let Ok(mut new_results) = engine.hybrid_search(params).await else {
                continue;
            };

            if let Some(min_score) = sub.min_score {
                new_results.retain(|r| r.score >= min_score);
            }

            // Compute deltas: ENTER, UPDATE, LEAVE.
            let new_map: HashMap<String, &HybridSearchResult> =
                new_results.iter().map(|r| (r.key.clone(), r)).collect();

            // LEAVE: in cache but not in new results.
            let leaves: Vec<String> = sub
                .current_results
                .iter()
                .filter(|entry| !new_map.contains_key(entry.key()))
                .map(|entry| entry.key().clone())
                .collect();

            for key in &leaves {
                let method_scores = HashMap::new();
                let msg = Message::HybridSearchUpdate {
                    payload: HybridSearchUpdatePayload {
                        subscription_id: sub.subscription_id.clone(),
                        key: key.clone(),
                        score: 0.0,
                        method_scores,
                        value: None,
                        change_type: ChangeEventType::LEAVE,
                    },
                };
                send_to_connection(&conn_reg, sub.connection_id, &msg);
                sub.current_results.remove(key);
            }

            // ENTER and UPDATE.
            for result in &new_results {
                let wire_scores: HashMap<WireSearchMethod, f64> = result
                    .method_scores
                    .iter()
                    .map(|(k, v)| {
                        let wk = match k {
                            SearchMethod::Exact => WireSearchMethod::Exact,
                            SearchMethod::FullText => WireSearchMethod::FullText,
                            SearchMethod::Semantic => WireSearchMethod::Semantic,
                        };
                        (wk, *v)
                    })
                    .collect();

                let change_type = if sub.current_results.contains_key(&result.key) {
                    ChangeEventType::UPDATE
                } else {
                    ChangeEventType::ENTER
                };

                let msg = Message::HybridSearchUpdate {
                    payload: HybridSearchUpdatePayload {
                        subscription_id: sub.subscription_id.clone(),
                        key: result.key.clone(),
                        score: result.score,
                        method_scores: wire_scores,
                        value: result.value.clone(),
                        change_type,
                    },
                };
                send_to_connection(&conn_reg, sub.connection_id, &msg);

                // Update cache.
                sub.current_results.insert(
                    result.key.clone(),
                    CachedHybridResult {
                        score: result.score,
                        method_scores: result.method_scores.clone(),
                        value: result.value.clone(),
                    },
                );
            }
        }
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
        self.registry.subscriptions.clear();
        self.hybrid_registry.subscriptions.clear();
        self.needs_population.clear();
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
                    Operation::HybridSearch {
                        ref ctx,
                        ref payload,
                    } => svc.handle_hybrid_search(ctx, payload).await,
                    Operation::HybridSearchSubscribe {
                        ref ctx,
                        ref payload,
                    } => svc.handle_hybrid_search_subscribe(ctx, payload).await,
                    Operation::HybridSearchUnsubscribe {
                        ref ctx,
                        ref payload,
                    } => Ok(svc.handle_hybrid_search_unsubscribe(ctx, payload)),
                    _ => svc.handle(op),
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

    fn put(index: &TantivyMapIndex, key: &str, value: &rmpv::Value) {
        index
            .write(true, [(key, Some(extract_all_text(value)))])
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

    fn make_unsubscribe_op(subscription_id: &str) -> Operation {
        let ctx = OperationContext::new(
            44,
            service_names::SEARCH,
            Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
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

        idx.write::<&str>(false, [("key-1", None)]).unwrap();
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

        let after = [(
            1,
            IndexOp::Index {
                key: "after".to_string(),
                value: make_rmpv_map(&[("text", "after")]),
                change_type: ChangeEventType::ENTER,
            },
        )];
        assert!(write_to_index(Some(&idx), false, &after).unwrap().is_none());
        assert_eq!(idx.doc_count(), 6);
        let cleared = write_to_index(Some(&idx), true, &after).unwrap();
        assert_eq!(cleared.expect("another index").doc_count(), 1);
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

    // A text, the keys it finds, its words when it is searched as words.
    type Case<'a> = (&'a str, &'a [&'a str], Option<&'a [&'a str]>);

    /// What a text finds, by ranking and by scoring each
    /// document alone, and the terms it reports.
    fn check_texts(cases: &[Case]) {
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
        for (text, keys, words) in cases {
            let mut found = idx.search(text, &SearchOptions::default());
            found.sort_by(|a, b| a.key.cmp(&b.key));
            let found_keys: Vec<&str> = found.iter().map(|doc| doc.key.as_str()).collect();
            assert_eq!(found_keys, *keys, "{text:?}");
            for (key, _) in DOCS {
                let scored = idx.score_single_document(key, text);
                assert_eq!(scored.is_some(), keys.contains(&key), "{key} for {text:?}");
                found.extend(scored);
            }
            if let Some(words) = words {
                for doc in found {
                    assert_eq!(doc.matched_terms, *words, "{text:?}");
                }
            }
        }
    }

    #[test]
    fn a_search_text_is_read_as_documented_or_as_its_words() {
        check_texts(&[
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
        ]);
    }

    #[test]
    fn a_long_search_text_is_read_as_its_words() {
        let numbered: Vec<String> = (0..64).map(|i| format!("w{i}")).collect();
        let cases = [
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
        ];
        for (text, keys, words) in cases {
            check_texts(&[(&text, keys, words)]);
        }
    }

    /// The longest any text of 4,096 bytes takes, by ranking and by scoring one
    /// long document, on 200,021 records. For a release build:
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
        idx.write(true, docs.map(|(key, text)| (key, Some(text))))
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

        let removed = reg.unregister("sub-1");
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

        svc.clone()
            .oneshot(make_unsubscribe_op("sub-1"))
            .await
            .unwrap();
        assert!(reg.get_subscriptions_for_map("my-map").is_empty());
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
        write(&svc, "lazy-map", "k", "hello").await;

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

        let removed = reg.unregister("hsub-1");
        assert!(removed.is_some());
        assert!(reg.get_subscriptions_for_map("my-map").is_empty());

        // Second unregister of the same ID returns None.
        let removed2 = reg.unregister("hsub-1");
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

    fn make_hybrid_unsub_op(sub_id: &str) -> Operation {
        let ctx = OperationContext::new(
            52,
            service_names::SEARCH,
            topgun_core::hlc::Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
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
        // Without engine, subscribe still registers the subscription and returns
        // an empty-results HybridSearchResp (initial snapshot with no results).
        let svc = make_service();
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
    async fn hybrid_search_unsubscribe_removes_subscription_returns_ack() {
        let svc = make_service();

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
            .oneshot(make_hybrid_unsub_op("sub-h1"))
            .await
            .unwrap();
        assert!(
            matches!(resp, OperationResponse::Ack { .. }),
            "expected Ack after unsubscribe"
        );

        // Subscription removed.
        assert!(svc
            .hybrid_registry
            .get_subscriptions_for_map("my-map")
            .is_empty());
    }

    #[tokio::test]
    async fn hybrid_search_unsubscribe_nonexistent_returns_ack() {
        // Unsubscribing a non-existent subscription is a no-op that still returns Ack.
        let svc = make_service();
        let resp = svc
            .oneshot(make_hybrid_unsub_op("no-such-sub"))
            .await
            .unwrap();
        assert!(
            matches!(resp, OperationResponse::Ack { .. }),
            "expected Ack even for non-existent subscription"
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

    /// Wires a `HybridSearchEngine` (FullText-only) onto the service, then
    /// populates the tantivy index with the given documents.
    fn wire_engine_and_index(
        svc: &Arc<SearchService>,
        map_name: &str,
        docs: &[(&str, &str)], // key -> text
    ) {
        let store_factory = make_factory();
        let engine = HybridSearchEngine::new(Arc::clone(svc), store_factory, None);
        svc.set_hybrid_engine(Arc::new(engine));

        // Populate the tantivy index directly.
        let index = TantivyMapIndex::new().unwrap();
        for (key, text) in docs {
            put(&index, key, &make_rmpv_map(&[("text", text)]));
        }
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
        wire_engine_and_index(&svc, "map1", &[("k1", "hello world")]);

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
        wire_engine_and_index(&svc, "map2", &[]);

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
        wire_engine_and_index(&svc, "map3", &[("k1", "hello world rust")]);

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

    // --- One failing request, batch or pass does not end those after it ---

    use crate::service::domain::embedding::{EmbeddingError, EmbeddingProvider};
    use crate::storage::record_store::{CallerProvenance, ExpiryPolicy};

    /// Longer than any step of these tests takes, so only a dead task runs it out.
    const PATIENCE: Duration = Duration::from_secs(10);

    fn lww(text: &str) -> RecordValue {
        RecordValue::Lww {
            value: topgun_core::types::Value::Map(
                [(
                    "text".to_string(),
                    topgun_core::types::Value::String(text.to_string()),
                )]
                .into_iter()
                .collect(),
            ),
            timestamp: Timestamp {
                millis: 1,
                counter: 0,
                node_id: "test".to_string(),
            },
        }
    }

    async fn store_record(svc: &SearchService, map_name: &str, key: &str) {
        store_text(svc, map_name, key, "hello").await;
    }

    async fn store_text(svc: &SearchService, map_name: &str, key: &str, text: &str) {
        svc.record_store_factory
            .get_or_create(map_name, 0)
            .put(key, lww(text), ExpiryPolicy::NONE, CallerProvenance::Client)
            .await
            .expect("the record is stored");
    }

    fn found(svc: &SearchService, map_name: &str) -> Vec<String> {
        let mut keys: Vec<String> = svc
            .execute_search(map_name, "hello", &SearchOptions::default())
            .expect("a search")
            .into_iter()
            .map(|entry| entry.key)
            .collect();
        keys.sort();
        keys
    }

    /// An observer of `map_name` with its running batch task.
    fn observe(
        svc: &SearchService,
        map_name: &str,
    ) -> (SearchMutationObserver, mpsc::UnboundedReceiver<String>) {
        SearchMutationObserver::new(
            map_name.to_string(),
            Arc::clone(&svc.registry),
            Arc::clone(&svc.hybrid_registry),
            Arc::clone(&svc.indexes),
            Arc::clone(&svc.connection_registry),
            SearchConfig {
                batch_interval_ms: 5,
                batch_flush_threshold: 100,
            },
            Arc::clone(&svc.needs_population),
        )
    }

    fn subscribe_text(svc: &SearchService, map_name: &str, connection_id: ConnectionId) {
        svc.registry.register(SearchSubscription::new(
            format!("text-{map_name}"),
            connection_id,
            map_name.to_string(),
            "hello".to_string(),
            SearchOptions::default(),
        ));
    }

    fn subscribe_hybrid(
        svc: &SearchService,
        map_name: &str,
        connection_id: ConnectionId,
        method: SearchMethod,
    ) {
        svc.hybrid_registry.register(HybridSearchSubscription::new(
            format!("hybrid-{map_name}"),
            connection_id,
            map_name.to_string(),
            "hello".to_string(),
            vec![method],
            10,
            None,
            None,
            false,
            None,
        ));
    }

    /// The key of the next update a connection gets.
    async fn next_update(rx: &mut mpsc::Receiver<OutboundMessage>) -> String {
        let message = tokio::time::timeout(PATIENCE, rx.recv())
            .await
            .expect("an update arrives")
            .expect("the connection is open");
        let OutboundMessage::Binary(bytes) = message else {
            panic!("expected a binary frame");
        };
        match rmp_serde::from_slice::<Message>(&bytes).expect("a message") {
            Message::SearchUpdate { payload } => payload.key,
            Message::HybridSearchUpdate { payload } => payload.key,
            other => panic!("expected an update, got {other:?}"),
        }
    }

    #[test]
    fn a_limit_of_zero_finds_nothing_and_a_large_one_is_capped() {
        let idx = TantivyMapIndex::new().unwrap();
        let docs = (0..=MAX_SEARCH_RESULTS).map(|i| (format!("k{i}"), Some("hello".to_string())));
        idx.write(true, docs).unwrap();
        let count = |limit| {
            let options = SearchOptions {
                limit: Some(limit),
                ..SearchOptions::default()
            };
            idx.search("hello", &options).len()
        };
        assert_eq!(count(0), 0);
        assert_eq!(count(1), 1);
        assert_eq!(count(MAX_SEARCH_RESULTS), 10_000);
        assert_eq!(count(MAX_SEARCH_RESULTS + 1), 10_000);
    }

    /// Stores a record that nobody watches: the next search has to read it.
    async fn write(svc: &SearchService, map_name: &str, key: &str, text: &str) {
        store_text(svc, map_name, key, text).await;
        mark_needs_population(&svc.needs_population, map_name);
    }

    /// Stores `text` (`None`: removes the key) and queues the event as the
    /// store's observer does.
    async fn change(
        svc: &SearchService,
        observer: &SearchMutationObserver,
        key: &str,
        text: Option<&str>,
    ) {
        if let Some(text) = text {
            store_text(svc, "m", key, text).await;
            let value = make_rmpv_map(&[("text", text)]);
            observer.enqueue_index(key, value, ChangeEventType::ENTER);
        } else {
            svc.record_store_factory
                .get_or_create("m", 0)
                .remove(key, CallerProvenance::Client)
                .await
                .expect("the record is removed");
            observer.enqueue_remove(key);
        }
    }

    /// Sets the fault of every index write on this thread and returns how many
    /// writes the last one has hit. The batch task of a `current_thread` test
    /// runs on the test's thread.
    fn fault(next: Option<WriteFault>) -> u64 {
        WRITE_FAULT.replace((next, 0)).1
    }

    async fn eventually(what: &str, holds: impl Fn() -> bool) {
        tokio::time::timeout(PATIENCE, async {
            while !holds() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("not in time: {what}"));
    }

    /// What the index of `m` finds as it is, without filling it.
    fn indexed(svc: &SearchService, text: &str) -> Vec<String> {
        let indexes = svc.indexes.read();
        let docs = indexes["m"].search(text, &SearchOptions::default());
        let mut keys: Vec<String> = docs.into_iter().map(|doc| doc.key).collect();
        keys.sort();
        keys
    }

    /// The key and the kind of each update that has arrived.
    fn updates(rx: &mut mpsc::Receiver<OutboundMessage>) -> Vec<(String, ChangeEventType)> {
        let mut updates = Vec::new();
        while let Ok(OutboundMessage::Binary(bytes)) = rx.try_recv() {
            if let Message::SearchUpdate { payload } =
                rmp_serde::from_slice::<Message>(&bytes).expect("a message")
            {
                updates.push((payload.key, payload.change_type));
            }
        }
        updates.sort_by(|a, b| a.0.cmp(&b.0));
        updates
    }

    /// While an index cannot be written its live searches get nothing, and a
    /// search finds all records as soon as an index can be built. The batch is
    /// tried again without another write: the live search gets every change, a
    /// LEAVE too, and only the last one of a key. The log has one line for each
    /// time it stopped.
    #[tokio::test]
    async fn a_batch_that_fails_is_tried_again_and_loses_nothing() {
        for kind in [WriteFault::Make, WriteFault::Commit, WriteFault::Panic] {
            let (svc, mut rx, conn_id) = make_service_with_connection();
            let (observer, _hybrid_rx) = observe(&svc, "m");
            subscribe_text(&svc, "m", conn_id);
            change(&svc, &observer, "gone", Some("hello")).await;
            assert_eq!(next_update(&mut rx).await, "gone");

            let log = Log::start();
            fault(Some(kind));
            change(&svc, &observer, "gone", None).await;
            change(&svc, &observer, "k", Some("hello")).await;
            change(&svc, &observer, "off", Some("hello")).await;
            eventually("the batch fails", || WRITE_FAULT.get().1 >= 1).await;
            change(&svc, &observer, "off", Some("nothing")).await;
            eventually("the batch fails again", || WRITE_FAULT.get().1 >= 2).await;
            assert_eq!(updates(&mut rx), [], "{kind:?}");
            assert_eq!(log.errors(), 1, "{kind:?}");

            fault(None);
            assert_eq!(found(&svc, "m"), ["k"], "{kind:?}");
            let gone = ("gone".to_string(), ChangeEventType::LEAVE);
            let k = ("k".to_string(), ChangeEventType::ENTER);
            let healed = std::time::Instant::now();
            let mut got = Vec::new();
            while got.len() < 2 && healed.elapsed() < 2 * BATCH_RETRY {
                got.extend(updates(&mut rx));
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(got, [gone, k], "{kind:?}");
            assert_eq!(indexed(&svc, "hello"), ["k"], "{kind:?}");

            fault(Some(kind));
            change(&svc, &observer, "later", Some("hello")).await;
            eventually("a later batch fails", || WRITE_FAULT.get().1 >= 1).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(log.errors(), 2, "{kind:?}");
            fault(None);
            assert_eq!(next_update(&mut rx).await, "later", "{kind:?}");
        }
    }

    /// Counts the `ERROR` lines of this thread while it lives.
    struct Log(
        Arc<parking_lot::Mutex<Vec<u8>>>,
        #[allow(dead_code)] tracing::subscriber::DefaultGuard,
    );

    impl Log {
        fn start() -> Self {
            struct Sink(Arc<parking_lot::Mutex<Vec<u8>>>);
            impl std::io::Write for Sink {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let lines = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let sink = Arc::clone(&lines);
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::ERROR)
                .with_writer(move || Sink(Arc::clone(&sink)))
                .finish();
            Self(lines, tracing::subscriber::set_default(subscriber))
        }

        fn errors(&self) -> usize {
            String::from_utf8_lossy(&self.0.lock())
                .matches("ERROR")
                .count()
        }
    }

    /// Segments that were not merged are no reason to write again.
    #[tokio::test]
    async fn a_merge_that_fails_leaves_the_batch_written() {
        let (svc, mut rx, conn_id) = make_service_with_connection();
        let (observer, _hybrid_rx) = observe(&svc, "m");
        subscribe_text(&svc, "m", conn_id);
        fault(Some(WriteFault::Merge));
        change(&svc, &observer, "k", Some("hello")).await;
        assert_eq!(next_update(&mut rx).await, "k");
        tokio::time::sleep(BATCH_RETRY + Duration::from_millis(200)).await;
        assert_eq!(fault(None), 1, "the batch was written again");
    }

    /// What a failing batch keeps has a bound, and then that of the queue counts.
    #[tokio::test(start_paused = true)]
    async fn a_failing_batch_takes_no_more_than_its_bound_from_the_queue() {
        let (svc, _rx, conn_id) = make_service_with_connection();
        let (observer, _hybrid_rx) = observe(&svc, "m");
        subscribe_text(&svc, "m", conn_id);
        fault(Some(WriteFault::Make));
        for i in 0..25_000 {
            let value = make_rmpv_map(&[("text", "plain")]);
            observer.enqueue_index(&format!("k{i}"), value, ChangeEventType::ENTER);
            if i % 5_000 == 4_999 {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
        assert_eq!(observer.event_tx.capacity(), 0, "the queue is full");
        fault(None);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(svc.indexes.read()["m"].doc_count(), 20_000);
    }

    /// A batch that failed is tried once more at a shutdown, at once.
    #[tokio::test]
    async fn a_failed_batch_is_tried_once_more_at_a_shutdown() {
        let (svc, _rx, conn_id) = make_service_with_connection();
        let (observer, _hybrid_rx) = observe(&svc, "m");
        subscribe_text(&svc, "m", conn_id);
        fault(Some(WriteFault::Make));
        change(&svc, &observer, "k", Some("hello")).await;
        eventually("the batch fails", || WRITE_FAULT.get().1 == 1).await;
        fault(None);
        assert!(svc.indexes.read().is_empty());
        let healed = std::time::Instant::now();
        observer.shutdown().await;
        assert_eq!(indexed(&svc, "hello"), ["k"]);
        assert!(healed.elapsed() < BATCH_RETRY / 2, "it waited");
    }

    /// Events of a failed batch that nobody watches any more are left to the next
    /// search.
    #[tokio::test]
    async fn a_failed_batch_of_a_map_nobody_watches_is_not_tried_again() {
        for hybrid in [false, true] {
            let (svc, _rx, conn_id) = make_service_with_connection();
            let (observer, _hybrid_rx) = observe(&svc, "m");
            if hybrid {
                subscribe_hybrid(&svc, "m", conn_id, SearchMethod::FullText);
            } else {
                subscribe_text(&svc, "m", conn_id);
            }
            fault(Some(WriteFault::Make));
            change(&svc, &observer, "k", Some("hello")).await;
            // Tried again while the map is watched.
            eventually("the batch fails twice", || WRITE_FAULT.get().1 == 2).await;
            // A search takes the mark of the failure away before another write
            // joins the events that are kept.
            fault(None);
            assert_eq!(found(&svc, "m"), ["k"]);
            fault(Some(WriteFault::Make));
            change(&svc, &observer, "later", Some("hello")).await;
            svc.registry.subscriptions.clear();
            svc.hybrid_registry.subscriptions.clear();
            tokio::time::sleep(BATCH_RETRY + Duration::from_millis(200)).await;
            assert_eq!(fault(None), 0, "the batch was tried again");
            assert_eq!(found(&svc, "m"), ["k", "later"]);
        }
    }

    /// Somebody who begins to watch a map while events of it are kept gets the
    /// records, not what the index holds.
    #[tokio::test]
    async fn a_subscription_finds_what_a_failed_batch_keeps() {
        let (svc, _rx, conn_id) = make_service_with_connection();
        let (observer, _hybrid_rx) = observe(&svc, "m");
        subscribe_text(&svc, "m", conn_id);
        fault(Some(WriteFault::Make));
        change(&svc, &observer, "k", Some("hello")).await;
        eventually("the batch fails", || WRITE_FAULT.get().1 == 1).await;
        fault(None);
        let mut op = make_subscribe_op("m", "hello");
        if let Operation::SearchSubscribe { ctx, payload } = &mut op {
            ctx.connection_id = Some(conn_id);
            payload.subscription_id = "late".to_string();
        }
        let answer = search_answer(Arc::clone(&svc).oneshot(op).await);
        assert_eq!(answer.results.len(), 1);
    }

    fn search_answer(
        answer: Result<OperationResponse, OperationError>,
    ) -> topgun_core::messages::search::SearchRespPayload {
        match answer.expect("an answer") {
            OperationResponse::Message(message) => match *message {
                Message::SearchResp { payload } => payload,
                other => panic!("expected SearchResp, got {other:?}"),
            },
            other => panic!("expected a message, got {other:?}"),
        }
    }

    /// An event that is older than a filling is not written after it: a later
    /// write of the key may have been skipped or dropped, and nothing would bring
    /// it again.
    #[tokio::test]
    async fn an_event_from_before_a_filling_does_not_bring_an_old_text_back() {
        // The event waits in a batch that failed; the newer write is skipped.
        let (svc, _rx, conn_id) = make_service_with_connection();
        let (observer, _hybrid_rx) = observe(&svc, "m");
        subscribe_text(&svc, "m", conn_id);
        fault(Some(WriteFault::Make));
        change(&svc, &observer, "k", Some("old")).await;
        eventually("the batch fails", || WRITE_FAULT.get().1 == 1).await;
        fault(None);
        svc.registry.subscriptions.clear();
        change(&svc, &observer, "k", Some("hello")).await;
        assert_eq!(found(&svc, "m"), ["k"]);
        subscribe_text(&svc, "m", conn_id);
        tokio::time::sleep(BATCH_RETRY + Duration::from_millis(200)).await;
        assert_eq!(found(&svc, "m"), ["k"]);

        // The event waits in the queue; the newer write does not fit in it. The
        // task of the observer does not run before this one waits.
        let filler = make_rmpv_map(&[("text", "plain")]);
        change(&svc, &observer, "k", Some("old")).await;
        while observer.event_tx.capacity() > 0 {
            observer.enqueue_index("filler", filler.clone(), ChangeEventType::ENTER);
        }
        change(&svc, &observer, "k", Some("hello again")).await;
        change(&svc, &observer, "new", Some("hello")).await;
        assert_eq!(found(&svc, "m"), ["k", "new"]);
        eventually("the queue is empty", || {
            observer.event_tx.capacity() == 10_000
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(found(&svc, "m"), ["k", "new"]);
    }

    /// A removal that is older than a filling does not take a key from a live
    /// search that the key was written again for.
    #[tokio::test]
    async fn a_removal_from_before_a_filling_takes_no_row_away() {
        let (svc, mut rx, conn_id) = make_service_with_connection();
        let (observer, _hybrid_rx) = observe(&svc, "m");
        store_record(&svc, "m", "k").await;
        store_record(&svc, "m", "gone").await;
        subscribe_text(&svc, "m", conn_id);
        fault(Some(WriteFault::Make));
        change(&svc, &observer, "k", None).await;
        change(&svc, &observer, "gone", None).await;
        eventually("the batch fails", || WRITE_FAULT.get().1 == 1).await;
        fault(None);
        svc.registry.subscriptions.clear();
        change(&svc, &observer, "k", Some("hello")).await;

        let mut op = make_subscribe_op("m", "hello");
        if let Operation::SearchSubscribe { ctx, .. } = &mut op {
            ctx.connection_id = Some(conn_id);
        }
        let answer = search_answer(Arc::clone(&svc).oneshot(op).await);
        assert_eq!(answer.results.len(), 1);
        assert_eq!(next_update(&mut rx).await, "k");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(updates(&mut rx), []);
        let subs = svc.registry.get_subscriptions_for_map("m");
        assert!(subs[0].current_results.contains_key("k"));
    }

    /// Searches that waited for the same filling do not fill once more each.
    #[tokio::test]
    async fn searches_that_wait_for_a_filling_share_it() {
        let svc = make_service();
        write(&svc, "m", "k", "hello").await;
        // Both have seen the mark and wait for the lock.
        svc.populate_index_from_store("m").unwrap();
        let first = svc.indexes.read()["m"].covers;
        svc.populate_index_from_store("m").unwrap();
        assert_eq!(svc.indexes.read()["m"].covers, first);
        assert_eq!(found(&svc, "m"), ["k"]);
    }

    /// An event that finds the queue full is not lost to a later search.
    #[tokio::test]
    async fn a_search_finds_what_a_full_queue_refused() {
        for case in ["write", "remove", "clear"] {
            let (svc, _rx, conn_id) = make_service_with_connection();
            let (observer, _hybrid_rx) = observe(&svc, "m");
            store_record(&svc, "m", "first").await;
            mark_needs_population(&svc.needs_population, "m");
            assert_eq!(found(&svc, "m"), ["first"]);
            subscribe_text(&svc, "m", conn_id);
            let filler = make_rmpv_map(&[("text", "plain")]);
            while observer.event_tx.capacity() > 0 {
                observer.enqueue_index("filler", filler.clone(), ChangeEventType::ENTER);
            }
            assert_eq!(found(&svc, "m"), ["first"]);
            let want: &[&str] = match case {
                "write" => {
                    change(&svc, &observer, "k", Some("hello")).await;
                    &["first", "k"]
                }
                "remove" => {
                    change(&svc, &observer, "first", None).await;
                    &[]
                }
                _ => {
                    svc.record_store_factory.get_or_create("m", 0).clear(false);
                    observer.on_clear();
                    &[]
                }
            };
            assert_eq!(found(&svc, "m"), want, "{case}");
        }
    }

    /// Random writes, removes, batches (each may fail in each way), searches and
    /// changes of who watches, on a queue that is often full. A search always
    /// finds what a new index would, once every batch is through.
    #[tokio::test]
    async fn a_search_finds_the_records_whatever_fails_between() {
        const FAULTS: [Option<WriteFault>; 6] = [
            None,
            None,
            Some(WriteFault::Make),
            Some(WriteFault::Commit),
            Some(WriteFault::Merge),
            Some(WriteFault::Panic),
        ];
        let (mut failed, mut dropped, mut skipped) = (0, 0, 0);
        for scene in 0..300_u64 {
            let mut seed = scene;
            let mut random = |below: u64| {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                usize::try_from((seed >> 33) % below).unwrap()
            };
            let (svc, _rx, conn_id) = make_service_with_connection();
            let (event_tx, mut queue) = mpsc::channel(3);
            let (hybrid_tx, _hybrid_rx) = mpsc::unbounded_channel();
            let observer = SearchMutationObserver {
                map_name: "m".to_string(),
                event_tx,
                shutdown_tx: Arc::new(tokio::sync::watch::channel(false).0),
                registry: Arc::clone(&svc.registry),
                hybrid_registry: Arc::clone(&svc.hybrid_registry),
                needs_population: Arc::clone(&svc.needs_population),
            };
            let mut kept = Vec::new();
            let mut batch = |take: usize, kind| {
                while kept.len() < take {
                    let Ok(event) = queue.try_recv() else { break };
                    kept.push(event);
                }
                fault(kind);
                let result = process_batch(
                    std::mem::take(&mut kept),
                    &svc.registry,
                    &svc.indexes,
                    &svc.connection_registry,
                    &hybrid_tx,
                    &svc.needs_population,
                );
                fault(None);
                if let Err(batch) = result {
                    kept = batch.events;
                    failed += 1;
                }
            };
            for step in 0..random(40) {
                match random(10) {
                    0..=4 => {
                        if svc.registry.has_subscriptions_for_map("m") {
                            dropped += u32::from(observer.event_tx.capacity() == 0);
                        } else {
                            skipped += 1;
                        }
                        let text = if random(2) == 0 { "hello" } else { "nothing" };
                        let text = (random(4) > 0).then(|| format!("{text} w{step}"));
                        let key = ["a", "b", "c"][random(3)];
                        change(&svc, &observer, key, text.as_deref()).await;
                    }
                    5 | 6 => batch(random(6), FAULTS[random(6)]),
                    7 => {
                        found(&svc, "m");
                    }
                    8 => subscribe_text(&svc, "m", conn_id),
                    _ => svc.registry.subscriptions.clear(),
                }
            }
            batch(usize::MAX, None);
            let mut want = Vec::new();
            for store in svc.record_store_factory.get_all_for_map("m") {
                store.for_each_boxed(
                    &mut |key, record| {
                        if extract_all_text(&record_to_rmpv(&record.value)).contains("hello") {
                            want.push(key.to_string());
                        }
                    },
                    false,
                );
            }
            want.sort();
            assert_eq!(found(&svc, "m"), want, "scene {scene}");
        }
        assert!(failed > 100 && dropped > 100 && skipped > 100);
    }

    /// A batch ends its writer only after the merge it has started, so many small
    /// ones leave few segments, and it loses no record.
    #[test]
    fn a_thousand_batches_leave_few_segments_and_every_record() {
        let index = TantivyMapIndex::new().unwrap();
        let batch = |key: &str, text: Option<&str>| {
            index
                .write(false, [(key, text.map(str::to_owned))])
                .unwrap();
        };
        for i in 0..1_000 {
            batch(&format!("k{i}"), Some("once"));
        }
        batch("k0", Some("twice"));
        batch("k1", None);

        let segments = index.index.searchable_segments().unwrap().len();
        assert!(segments < 30, "{segments} segments");
        let options = SearchOptions {
            limit: Some(2_000),
            ..SearchOptions::default()
        };
        assert_eq!(index.search("twice", &options)[0].key, "k0");
        let once: HashSet<_> = index
            .search("once", &options)
            .into_iter()
            .map(|doc| doc.key)
            .collect();
        assert_eq!(once, (2..1_000).map(|i| format!("k{i}")).collect());
    }

    /// A batch does not write a grown segment again with every few small ones, and
    /// leaves the large ones alone.
    #[test]
    fn a_batch_merges_only_small_segments() {
        let docs = |from: usize, records: usize| {
            (from..from + records).map(|i| (format!("k{i}"), Some("word".to_string())))
        };
        let of = |index: &TantivyMapIndex, records: u32| -> Vec<_> {
            let metas = index.index.searchable_segment_metas().unwrap();
            let large = metas.iter().filter(|meta| meta.max_doc() >= records);
            large.map(tantivy::SegmentMeta::id).collect()
        };
        let index = TantivyMapIndex::new().unwrap();
        index.write(false, docs(0, 500)).unwrap();
        let grown = of(&index, 500);
        assert_eq!(grown.len(), 1);
        for i in 0..40 {
            index.write(false, docs(500 + i, 1)).unwrap();
        }
        assert_eq!(of(&index, 500), grown);
        assert!(of(&index, 1).len() < 10);

        let index = TantivyMapIndex::new().unwrap();
        for i in 0..10 {
            index.write(false, docs(i * 1_300, 1_300)).unwrap();
        }
        assert_eq!(of(&index, 1_300).len(), 10);
    }

    /// The name of a searched map is the caller's choice, so one without a record
    /// leaves nothing behind.
    #[test]
    fn a_search_of_a_name_without_a_record_leaves_nothing() {
        let svc = make_service();
        for i in 0..1_000 {
            assert!(found(&svc, &format!("name-{i}")).is_empty());
        }
        assert!(svc.indexes.read().is_empty());
        assert!(svc.needs_population.is_empty());
    }

    /// The batch task goes on after telling the live searches panicked. The index
    /// was committed before that, and the batch is not written again.
    #[tokio::test]
    async fn a_batch_that_panics_in_an_evaluation_ends_alone() {
        let (svc, mut rx, conn_id) = make_service_with_connection();
        subscribe_text(&svc, "m", conn_id);
        let (observer, _hybrid_rx) = observe(&svc, "m");
        let log = Log::start();
        fault(Some(WriteFault::Notify));
        change(&svc, &observer, "missed", Some("hello")).await;
        eventually("the batch is over", || log.errors() == 1).await;
        fault(None);
        assert_eq!(indexed(&svc, "hello"), ["missed"]);

        change(&svc, &observer, "later", Some("hello")).await;
        assert_eq!(next_update(&mut rx).await, "later");
        assert_eq!(indexed(&svc, "hello"), ["later", "missed"]);
    }

    /// A filling that fails is the error of its search, once and live. It leaves
    /// no index that a later search would take for a whole one.
    #[tokio::test]
    async fn a_population_that_panics_leaves_no_index() {
        for kind in [WriteFault::Panic, WriteFault::Make] {
            let svc = make_service();
            write(&svc, "m", "first", "hello").await;
            // An index that misses later writes is not kept either.
            assert_eq!(found(&svc, "m"), ["first"]);
            write(&svc, "m", "second", "hello").await;
            fault(Some(kind));
            for op in [
                make_search_op("m", "hello"),
                make_subscribe_op("m", "hello"),
            ] {
                let answer = search_answer(Arc::clone(&svc).oneshot(op).await);
                assert_eq!(answer.error.as_deref(), Some(INDEX_NOT_BUILT));
            }
            assert_eq!(fault(None), 2);
            assert!(!svc.registry.has_any_subscriptions());
            assert!(svc.indexes.read().is_empty());
            assert_eq!(found(&svc, "m"), ["first", "second"]);
        }
    }

    /// A write that nobody watches, made after a filling has read the records, is
    /// found by the next search.
    #[test]
    fn a_write_during_a_filling_is_found() {
        fn now(work: impl Future<Output = ()>) {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(work);
        }
        let svc = make_service();
        now(write(&svc, "m", "first", "hello"));
        let during = Arc::clone(&svc);
        BEFORE_COMMIT.set(Some(Box::new(move || {
            now(write(&during, "m", "second", "hello"));
        })));
        assert_eq!(found(&svc, "m"), ["first"]);
        assert_eq!(found(&svc, "m"), ["first", "second"]);
    }

    /// A reset forgets the indexes, and what is written afterwards is found.
    #[tokio::test]
    async fn a_reset_leaves_no_index() {
        let (svc, _rx, conn_id) = make_service_with_connection();
        write(&svc, "m", "first", "hello").await;
        assert_eq!(found(&svc, "m"), ["first"]);
        subscribe_text(&svc, "m", conn_id);
        svc.reset().await.expect("a reset");
        assert!(svc.indexes.read().is_empty());
        assert!(!svc.registry.has_any_subscriptions());
        write(&svc, "m", "second", "hello").await;
        assert_eq!(found(&svc, "m"), ["first", "second"]);
    }

    /// A text above the limit is an error in each kind of search, and a live one
    /// is not registered. Without a full-text part any length is taken.
    #[tokio::test]
    async fn a_search_text_that_is_too_long_is_refused() {
        // Fewer characters than the limit, but more bytes.
        let long = "\u{e9}".repeat(MAX_SEARCH_TEXT_BYTES / 2 + 1);
        let longest = "a".repeat(MAX_SEARCH_TEXT_BYTES);
        for registry in [true, false] {
            let svc = make_service();
            wire_engine_and_index(&svc, "m", &[]);
            if registry {
                svc.index_observer_factory.register_map("m");
            }
            for (text, error) in [(&long, Some(SEARCH_TEXT_TOO_LONG)), (&longest, None)] {
                for live in [false, true] {
                    let op = if live {
                        make_subscribe_op("m", text)
                    } else {
                        make_search_op("m", text)
                    };
                    let answer = search_answer(Arc::clone(&svc).oneshot(op).await);
                    assert_eq!(answer.error.as_deref(), error);

                    let op = if live {
                        make_hybrid_sub_op("m", text, "sub")
                    } else if registry {
                        make_hybrid_search_op("m", text)
                    } else {
                        continue;
                    };
                    let answer = Arc::clone(&svc).oneshot(op).await.expect("an answer");
                    let OperationResponse::Message(message) = answer else {
                        panic!("expected a message, got {answer:?}");
                    };
                    let Message::HybridSearchResp { payload } = *message else {
                        panic!("expected HybridSearchResp");
                    };
                    assert_eq!(payload.error.as_deref(), error);
                }
                assert_eq!(svc.registry.has_any_subscriptions(), error.is_none());
                assert_eq!(svc.hybrid_registry.has_any_subscriptions(), error.is_none());
            }
            let mut op = make_hybrid_sub_op("m", &long, "embedded");
            if let Operation::HybridSearchSubscribe { payload, .. } = &mut op {
                payload.methods = vec![WireSearchMethod::Exact];
            }
            Arc::clone(&svc).oneshot(op).await.expect("an answer");
            assert_eq!(svc.hybrid_registry.get_subscriptions_for_map("m").len(), 2);
        }
    }

    /// A record of 1 KB: a word that all have, one that it has alone, and others
    /// that one in some 350 has.
    fn text_of(record: usize) -> String {
        let word = |i: usize| (record + 1).wrapping_mul(2_654_435_761) + i * i * 31;
        (0..140)
            .map(|i| format!("w{:05} ", word(i) % 50_000))
            .chain([format!("all r{record}")])
            .collect()
    }

    /// Prints how long searches of the index take, which open every segment.
    fn report_searches(index: &TantivyMapIndex, records: usize) {
        let words = |from: usize, count: usize| -> String {
            let word = |i: usize| format!("w{:05} ", (from * 7_919 + i * 1_237) % 50_000);
            (0..count).map(word).collect()
        };
        let texts: [(&str, &dyn Fn(usize) -> String); 3] = [
            ("a rare word", &|run| format!("r{}", run * 7_919 % records)),
            ("a common word", &|_| "all".to_string()),
            ("8 words", &|run| words(run, 7) + "all"),
        ];
        for (name, text) in texts {
            let mut times = Vec::new();
            let mut hits = 0;
            for run in 0..300 {
                let text = text(run);
                let start = std::time::Instant::now();
                hits += index.search(&text, &SearchOptions::default()).len();
                times.push(start.elapsed());
            }
            report(name, hits / 300, times, index);
        }
    }

    /// How long a batch holds the lock that every search of the node waits for:
    /// on a watched map that grows, on one whose records are rewritten, and with
    /// a batch for each write. By hand, in release:
    /// `cargo test --release -p topgun-server --lib -- --ignored --nocapture a_batch_holds`
    #[test]
    #[ignore = "a time of a release build, and it takes minutes"]
    fn a_batch_holds_the_lock_for_a_short_time() {
        const LIMIT: Duration = Duration::from_millis(250);
        let mut longest = Duration::ZERO;
        let mut run = |name: &str,
                       index: &TantivyMapIndex,
                       batches: usize,
                       size: usize,
                       next: &mut dyn FnMut() -> usize| {
            let mut times = Vec::new();
            for _ in 0..batches {
                let ops: Vec<_> = (0..size)
                    .map(|_| {
                        let record = next();
                        let op = IndexOp::Index {
                            key: format!("k{record}"),
                            value: make_rmpv_map(&[("text", &text_of(record))]),
                            change_type: ChangeEventType::ENTER,
                        };
                        (1, op)
                    })
                    .collect();
                let start = std::time::Instant::now();
                write_to_index(Some(index), false, &ops).unwrap();
                times.push(start.elapsed());
            }
            longest = longest.max(report(name, size, times, index));
        };
        let mut seed = 7_u64;
        let mut random = |below: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(seed >> 33).unwrap() % below
        };
        let filled = |records: usize| {
            let index = TantivyMapIndex::new().unwrap();
            let docs = (0..records).map(|i| (format!("k{i}"), Some(text_of(i))));
            index.write(true, docs).unwrap();
            index
        };

        let index = TantivyMapIndex::new().unwrap();
        let mut records = 0..;
        for _ in 0..4 {
            run("grows", &index, 1_000, 100, &mut || records.next().unwrap());
            run("grown", &index, 500, 1, &mut || records.next().unwrap());
        }
        report_searches(&index, 400_000);
        let index = filled(100_000);
        run("rewrites", &index, 1_500, 100, &mut || random(100_000));
        run("rewritten", &index, 500, 1, &mut || random(100_000));
        report_searches(&index, 100_000);
        let index = filled(10_000);
        run("10,000 records", &index, 5_000, 1, &mut || random(10_000));
        assert!(longest <= LIMIT, "{longest:?}");
    }

    /// Prints the times of batches of `size`, or of searches with so many results,
    /// and returns the longest.
    fn report(
        name: &str,
        size: usize,
        mut times: Vec<Duration>,
        index: &TantivyMapIndex,
    ) -> Duration {
        times.sort();
        let batches = times.len();
        println!(
            "{name}: {batches} batches of {size}: mean {:?}, p50 {:?}, p99 {:?}, longest {:?}; {} \
             records, {} segments",
            times.iter().sum::<Duration>() / u32::try_from(batches).unwrap(),
            times[batches / 2],
            times[batches * 99 / 100],
            times[batches - 1],
            index.doc_count(),
            index.index.searchable_segments().unwrap().len()
        );
        times[batches - 1]
    }

    /// How long a filling holds that lock, and the batches after it. By hand, in
    /// release, as the one above.
    #[tokio::test]
    #[ignore = "a time of a release build, and it takes minutes"]
    async fn a_filling_holds_the_lock_as_long_as_its_records_take() {
        for records in [100_000, 1_000_000] {
            let svc = make_service();
            for i in 0..records {
                let partition = u32::try_from(i % 271).unwrap();
                let store = svc.record_store_factory.get_or_create("m", partition);
                let (key, value) = (format!("k{i}"), lww(&text_of(i)));
                let provenance = CallerProvenance::Client;
                store
                    .put(&key, value, ExpiryPolicy::NONE, provenance)
                    .await
                    .unwrap();
            }
            for _ in 0..3 {
                mark_needs_population(&svc.needs_population, "m");
                let start = std::time::Instant::now();
                found(&svc, "m");
                println!("{records} records filled in {:?}", start.elapsed());
            }
            let indexes = svc.indexes.read();
            for size in [1, 100] {
                let mut times = Vec::new();
                for batch in 0..200 {
                    let docs = (0..size).map(|i| {
                        let record = (batch * size + i) * 7_919 % records;
                        (format!("k{record}"), Some(text_of(record)))
                    });
                    let docs: Vec<_> = docs.collect();
                    let start = std::time::Instant::now();
                    indexes["m"].write(false, docs).unwrap();
                    times.push(start.elapsed());
                }
                report("after a filling", size, times, &indexes["m"]);
            }
        }
    }

    struct PanickingProvider;

    #[async_trait]
    impl EmbeddingProvider for PanickingProvider {
        fn name(&self) -> &'static str {
            "panicking"
        }

        fn dimension(&self) -> u16 {
            3
        }

        async fn embed(&self, _text: &str) -> Result<Vec<f32>, EmbeddingError> {
            panic!("injected")
        }
    }

    /// The notifier goes on with the next map after the pass of one panicked.
    #[tokio::test]
    async fn a_notifier_pass_that_panics_ends_alone() {
        let (svc, mut rx, conn_id) = make_service_with_connection();
        svc.set_hybrid_engine(Arc::new(HybridSearchEngine::new(
            Arc::clone(&svc),
            make_factory(),
            Some(Arc::new(PanickingProvider)),
        )));
        subscribe_hybrid(&svc, "panics", conn_id, SearchMethod::Semantic);
        subscribe_hybrid(&svc, "m", conn_id, SearchMethod::FullText);
        store_record(&svc, "m", "first").await;
        svc.needs_population
            .insert("m".to_string(), AtomicBool::new(true));

        let (tx, hybrid_rx) = mpsc::unbounded_channel();
        svc.spawn_hybrid_notifier(hybrid_rx);
        for map_name in ["panics", "m"] {
            let _ = tx.send(map_name.to_string());
        }
        assert_eq!(next_update(&mut rx).await, "first");
    }

    /// A hybrid subscription whose first search fails gets the error, not an
    /// empty answer, and is not registered.
    #[tokio::test]
    async fn a_hybrid_subscription_that_fails_is_refused_with_its_error() {
        use topgun_core::vector::DistanceMetric;

        let (svc, _rx, _conn_id) = make_service_with_connection();
        wire_engine_and_index(&svc, "m", &[]);
        svc.index_observer_factory
            .register_map("m")
            .add_vector_index("v", 3, DistanceMetric::Cosine);

        let cases: [(&[f32], Option<&str>); 3] = [
            (
                &[1.0, 0.0],
                Some("the query vector does not have the length of this map's vector index"),
            ),
            (
                &[1.0, 0.0, f32::NAN],
                Some("the query vector holds a value that is not a finite number"),
            ),
            (&[1.0, 0.0, 0.0], None),
        ];
        for (vector, error) in cases {
            let mut op = make_hybrid_sub_op("m", "hello", "sub");
            if let Operation::HybridSearchSubscribe { payload, .. } = &mut op {
                payload.methods = vec![WireSearchMethod::Semantic];
                payload.query_vector = Some(vector.iter().flat_map(|v| v.to_le_bytes()).collect());
            }
            let answer = Arc::clone(&svc).oneshot(op).await.expect("an answer");
            let OperationResponse::Message(message) = answer else {
                panic!("expected a message, got {answer:?}");
            };
            let Message::HybridSearchResp { payload } = *message else {
                panic!("expected HybridSearchResp");
            };
            assert_eq!(payload.request_id, "sub");
            assert_eq!(payload.error.as_deref(), error);
            assert_eq!(
                svc.hybrid_registry.has_subscriptions_for_map("m"),
                error.is_none(),
                "{vector:?}"
            );
        }
    }
}
