//! Tri-hybrid search engine combining exact-match, full-text BM25, and semantic
//! ANN vector search into a single result list via Reciprocal Rank Fusion.
//!
//! `HybridSearchEngine` is the orchestrator: it dispatches each requested
//! `SearchMethod` against its respective index, collects ranked lists, calls
//! `rrf::fuse`, and enriches results with record values when requested.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use topgun_core::messages::base::PredicateNode;

use crate::service::domain::embedding::EmbeddingProvider;
use crate::service::domain::index::registry::IndexRegistry;
use crate::service::domain::index::vector_index::VectorIndex;
use crate::service::domain::predicate::{value_to_rmpv, QueryPatterns, TURN};
use crate::service::domain::search::rrf::{self, RankedEntry};
use crate::service::domain::search::{read_visible, SearchService};
use crate::storage::record::RecordValue;
use crate::storage::RecordStoreFactory;

// ---------------------------------------------------------------------------
// SearchMethod
// ---------------------------------------------------------------------------

/// Which search method(s) to invoke.
///
/// serde derives are pre-positioned for the wire protocol follow-up spec that will add
/// `HybridSearch`/`HybridSearchResp` message variants. They are not used in this spec
/// but add negligible overhead and avoid a breaking rename when the follow-up lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SearchMethod {
    /// Predicate-based exact match via `IndexRegistry`.
    Exact,
    /// BM25 full-text search via tantivy `SearchService`.
    FullText,
    /// Approximate nearest neighbor via `VectorIndex`.
    Semantic,
}

// ---------------------------------------------------------------------------
// HybridSearchResult
// ---------------------------------------------------------------------------

/// Result of a hybrid search query.
#[derive(Debug, Clone)]
pub struct HybridSearchResult {
    /// Record key.
    pub key: String,
    /// Fused RRF score.
    pub score: f64,
    /// Per-method scores for transparency/debugging.
    pub method_scores: HashMap<SearchMethod, f64>,
    /// Record value (populated when `include_value` is true).
    pub value: Option<rmpv::Value>,
}

// ---------------------------------------------------------------------------
// HybridSearchError
// ---------------------------------------------------------------------------

/// Error type for hybrid search operations. Its text is what the client is told,
/// so it is fixed; what caused it is its source and goes to the log only, because
/// it may name an address or a key of the operator (`TG-SRCH-002`).
#[derive(Debug, thiserror::Error)]
pub enum HybridSearchError {
    #[error("{}", super::SEARCH_TEXT_TOO_LONG)]
    TextTooLong,
    #[error("query_vector length is not a multiple of 4")]
    VectorBytes,
    #[error("hybrid search engine not configured")]
    NoEngine,
    #[error("no search method given")]
    NoMethod,
    /// `exact` finds what matches the predicate, so alone and without one it could
    /// never find anything.
    #[error("exact search needs a predicate")]
    NoPredicate,
    #[error("a live hybrid search returns at most 200 results")]
    TooManyLiveResults,
    #[error("semantic search needs a vector index on this map")]
    NoVectorIndex,
    #[error("no embedding provider configured for semantic search")]
    NoEmbeddingProvider,
    #[error("the embedding provider failed")]
    Embedding(#[source] anyhow::Error),
    /// A read of the stored map failed: the store scan of `exact`, or the
    /// population the `fullText` leg waited for. Never answered as an empty
    /// result list (`TG-READ-001`).
    #[error("{}", super::STORE_SCAN_FAILED)]
    Store(#[source] anyhow::Error),
    /// The search of the vector index panicked. The text is that of any search that
    /// panics.
    #[error("the search could not be served: internal")]
    Internal(#[source] anyhow::Error),
    /// The query vector, the caller's or the provider's, cannot be compared
    /// with the vectors of the index (`TG-SRCH-003`).
    #[error("the query vector does not have the length of this map's vector index")]
    VectorLength,
    /// With such a value every distance is meaningless (`TG-SRCH-003`).
    #[error("the query vector holds a value that is not a finite number")]
    VectorNotFinite,
    /// A `regex` or `like` pattern of the predicate does not compile or is to be read
    /// from the record, or its patterns are too many or too large (`TG-PRED-001`).
    #[error("a regular expression of the predicate is invalid, or its patterns are too many or too large")]
    Pattern,
    /// A live search took longer than a notifier pass gives it (`TG-SRCH-003`).
    #[error("it took too long")]
    TooSlow,
}

/// The most results a live hybrid search holds: every one of them may leave in one
/// notifier pass, and the queue of its connection has room for 256 frames.
const MAX_LIVE_RESULTS: usize = 200;

/// How long a search waits for the vector of its text. Less than the five seconds of
/// an operation, so a provider that does not answer is named as the cause.
const MAX_EMBEDDING_TIME: Duration = Duration::from_secs(4);

/// What a search needs beside its parameters, from [`HybridSearchEngine::prepare`].
pub(crate) struct Prepared {
    /// The compiled patterns of the predicate, if it has one.
    patterns: Option<QueryPatterns>,
    /// The index `semantic` searches: the one its vector was checked against.
    pub(crate) index: Option<Arc<VectorIndex>>,
    /// The vector of the text, unless the caller gave one or none is needed.
    pub(crate) embedded: Option<Vec<f32>>,
}

/// How many hits of each part a search looks at, and results it gives, at the most.
const MAX_HITS: usize = super::MAX_SEARCH_RESULTS as usize;

/// How many keys the searches of one pass share the records of.
const MAX_SHARED_KEYS: usize = 10_000;

/// How many bytes these records may take in memory together.
const MAX_SHARED_BYTES: usize = 64 * 1024 * 1024;

/// After how many reads a search lets other tasks run, also if they were quick: a read
/// from memory never waits.
const READS_A_TURN: usize = 256;

/// The predicate of a search with its compiled patterns.
pub(crate) type Condition<'a> = (&'a PredicateNode, QueryPatterns);

/// A part of a search that ranks: what it asks which index.
enum Part<'a> {
    Text(&'a str),
    Vector(&'a Arc<VectorIndex>, &'a [f32]),
}

/// What a key holds that a reader may see.
#[derive(Clone)]
enum Row {
    Record(Arc<rmpv::Value>),
    /// No record to return: the key of an OR-Map, which holds several values, or a search
    /// without values.
    Bare,
}

/// About how many bytes `value` takes in memory.
fn held_by(value: &rmpv::Value) -> usize {
    let inner = match value {
        rmpv::Value::String(text) => text.as_bytes().len(),
        rmpv::Value::Binary(bytes) | rmpv::Value::Ext(_, bytes) => bytes.len(),
        rmpv::Value::Array(items) => items.iter().map(held_by).sum(),
        rmpv::Value::Map(fields) => fields.iter().map(|(k, v)| held_by(k) + held_by(v)).sum(),
        _ => 0,
    };
    size_of::<rmpv::Value>() + inner
}

/// The hits of a ranking, best first, each with its score or distance.
type Hits = Vec<(String, f64)>;

/// What the live searches of a map share in one pass (`TG-SRCH-002` (g)). A search asked
/// once has one of its own.
pub(crate) struct Shared {
    /// The one time at which all of them judge what a reader may see.
    now: u64,
    /// How many keys `rows` takes, and how many bytes more. What does not fit is read
    /// again by each search.
    room: usize,
    bytes: usize,
    rows: HashMap<String, Option<Row>>,
    /// The rankings of one text by the number of hits asked for. The searches of a pass
    /// come in the order of their texts, so no other text is held beside it.
    text: String,
    rankings: HashMap<usize, Arc<Hits>>,
}

/// One search on its way through its hits (`TG-SRCH-002` (e)).
struct Walk<'a> {
    factory: &'a RecordStoreFactory,
    map_name: &'a str,
    condition: Option<&'a Condition<'a>>,
    include_value: bool,
    shared: &'a mut Shared,
    /// The keys judged so far, with what they hold if they are results. One that is none
    /// and whose row is shared is not noted: it is judged again from the same row.
    judged: HashMap<String, Option<Row>>,
    steps: usize,
    turn: Instant,
}

impl Walk<'_> {
    /// Whether `key` is a result: visible, and its record matches the predicate. It is
    /// read once, and its verdict stays, whatever is written meanwhile.
    async fn keeps(&mut self, key: &str) -> bool {
        if let Some(row) = self.judged.get(key) {
            return row.is_some();
        }
        // Else neither another task nor the limit of the operation gets a turn.
        self.steps += 1;
        if self.steps.is_multiple_of(READS_A_TURN) || self.turn.elapsed() >= TURN {
            tokio::task::yield_now().await;
            self.turn = Instant::now();
        }
        let (row, shared) = if let Some(row) = self.shared.rows.get(key) {
            (row.clone(), true)
        } else {
            let record = read_visible(self.factory, self.map_name, key, self.shared.now).await;
            let row = record.map(|record| match record {
                RecordValue::Lww { value, .. } => Row::Record(Arc::new(value_to_rmpv(&value))),
                RecordValue::OrMap { .. } | RecordValue::OrTombstones { .. } => Row::Bare,
            });
            let bytes = match &row {
                Some(Row::Record(record)) if self.shared.room > 0 => held_by(record) + key.len(),
                _ => key.len(),
            };
            let fits = self.shared.rows.len() < self.shared.room && bytes <= self.shared.bytes;
            if fits {
                self.shared.bytes -= bytes;
                self.shared.rows.insert(key.to_string(), row.clone());
                #[cfg(test)]
                super::SHARED_BYTES.set(super::SHARED_BYTES.get() + bytes);
            }
            (row, fits)
        };
        let row = row.filter(|row| match (self.condition, row) {
            (None, _) => true,
            (Some((predicate, patterns)), Row::Record(record)) => {
                patterns.matches(predicate, None, record)
            }
            (Some(_), Row::Bare) => false,
        });
        let row = row.map(|row| if self.include_value { row } else { Row::Bare });
        let keeps = row.is_some();
        if keeps || !shared {
            self.judged.insert(key.to_string(), row);
        }
        keeps
    }

    /// The first `k` of `hits` that are results, ranked among themselves.
    async fn best(&mut self, hits: &Hits, k: usize) -> Vec<RankedEntry> {
        let mut best = Vec::new();
        let mut rank = 0;
        for (key, score) in hits {
            if best.len() >= k {
                break;
            }
            if self.keeps(key).await {
                rank += 1;
                best.push(RankedEntry {
                    key: key.clone(),
                    rank,
                    original_score: *score,
                });
            }
        }
        best
    }
}

// ---------------------------------------------------------------------------
// HybridSearchParams
// ---------------------------------------------------------------------------

/// Parameters for a hybrid search query.
///
/// Groups the per-call inputs into a single struct to keep
/// `hybrid_search` under the 7-argument clippy limit.
pub struct HybridSearchParams<'a> {
    pub map_name: &'a str,
    pub index_registry: &'a IndexRegistry,
    pub query_text: &'a str,
    pub query_vector: Option<&'a [f32]>,
    pub predicate: Option<&'a PredicateNode>,
    pub methods: &'a [SearchMethod],
    pub k: usize,
    pub include_value: bool,
}

// ---------------------------------------------------------------------------
// HybridSearchEngine
// ---------------------------------------------------------------------------

/// Orchestrates tri-hybrid search: exact-match, BM25 full-text, and ANN semantic.
///
/// Holds shared references to the search service and record store. The
/// embedding provider is optional — semantic search requires either a
/// pre-computed query vector or a configured provider.
pub struct HybridSearchEngine {
    search_service: Arc<SearchService>,
    record_store_factory: Arc<RecordStoreFactory>,
    embedding_provider: Option<Arc<dyn EmbeddingProvider>>,
    /// RRF smoothing constant k (default 60 per the standard RRF paper).
    rrf_k: u32,
    /// What evaluating a predicate on this text for one record counts as in a pass,
    /// beside the time it takes.
    #[cfg(test)]
    pub(crate) slowed: Mutex<HashMap<String, Duration>>,
    /// The search of the vector index panics.
    #[cfg(test)]
    pub(crate) vector_panic: std::sync::atomic::AtomicBool,
    /// How many keys the searches of one pass may share.
    #[cfg(test)]
    pub(crate) shared_keys: std::sync::atomic::AtomicUsize,
    /// How many bytes of records they may share.
    #[cfg(test)]
    pub(crate) shared_bytes: std::sync::atomic::AtomicUsize,
}

impl HybridSearchEngine {
    /// Create a new engine. `rrf_k` defaults to 60.
    pub fn new(
        search_service: Arc<SearchService>,
        record_store_factory: Arc<RecordStoreFactory>,
        embedding_provider: Option<Arc<dyn EmbeddingProvider>>,
    ) -> Self {
        Self {
            search_service,
            record_store_factory,
            embedding_provider,
            rrf_k: 60,
            #[cfg(test)]
            slowed: Mutex::default(),
            #[cfg(test)]
            vector_panic: std::sync::atomic::AtomicBool::default(),
            #[cfg(test)]
            shared_keys: std::sync::atomic::AtomicUsize::new(MAX_SHARED_KEYS),
            #[cfg(test)]
            shared_bytes: std::sync::atomic::AtomicUsize::new(MAX_SHARED_BYTES),
        }
    }

    /// Execute a hybrid search across the requested methods.
    ///
    /// `exact` scans the stored map (`TG-READ-001`), and the map's full-text index is
    /// populated first when `fullText` needs it. No lock guard is held across an await.
    ///
    /// # Errors
    ///
    /// As [`prepare`](Self::prepare) and [`search_prepared`](Self::search_prepared), and
    /// `Store` when the population failed.
    pub async fn hybrid_search(
        &self,
        params: HybridSearchParams<'_>,
    ) -> Result<Vec<HybridSearchResult>, HybridSearchError> {
        let mut prepared = self.prepare(&params, false).await?;
        let embedded = prepared.embedded.take();
        let params = HybridSearchParams {
            query_vector: params.query_vector.or(embedded.as_deref()),
            ..params
        };
        if params.methods.contains(&SearchMethod::FullText) && !params.query_text.is_empty() {
            let populations = &self.search_service.populations;
            let ready = populations.ensure(params.map_name, 0).await;
            ready.map_err(HybridSearchError::Store)?;
        }
        self.search_prepared(params, prepared).await
    }

    /// Refuses a search that cannot be served, `live` or asked once, and asks the
    /// embedding provider for the vector of its text if it needs one. Nothing of the
    /// map is read, and the provider is asked last, because its answers may cost
    /// money.
    ///
    /// # Errors
    ///
    /// `Pattern` for a pattern of the predicate this server refuses, whatever the
    /// methods; those of [`check`](Self::check); `Embedding` when the provider failed
    /// or did not answer in time; `VectorLength` or `VectorNotFinite` when its vector
    /// does not fit the index.
    pub(crate) async fn prepare(
        &self,
        params: &HybridSearchParams<'_>,
        live: bool,
    ) -> Result<Prepared, HybridSearchError> {
        let patterns = match params.predicate {
            Some(predicate) => Some(
                QueryPatterns::compile(predicate)
                    .await
                    .ok_or(HybridSearchError::Pattern)?,
            ),
            None => None,
        };
        let index = self.check(params, live)?;
        let embedded = match (&index, params.query_vector) {
            (Some(index), None) => Some(self.embed(params.query_text, index).await?),
            _ => None,
        };
        Ok(Prepared {
            patterns,
            index,
            embedded,
        })
    }

    /// Refuses what can be refused without waiting, and gives the index that
    /// `semantic` searches. The caller's vector is held to that very index: one can
    /// be made again with another length while a live search runs, and a distance
    /// panics on unequal lengths (`TG-SRCH-003`).
    ///
    /// # Errors
    ///
    /// In this order: `NoMethod`, `NoPredicate`, `TooManyLiveResults`, and for
    /// `semantic`, also beside other methods, `NoVectorIndex`,
    /// `NoEmbeddingProvider`, `VectorLength`, `VectorNotFinite`.
    pub(crate) fn check(
        &self,
        params: &HybridSearchParams<'_>,
        live: bool,
    ) -> Result<Option<Arc<VectorIndex>>, HybridSearchError> {
        if params.methods.is_empty() {
            return Err(HybridSearchError::NoMethod);
        }
        let only_exact = params.methods.iter().all(|m| *m == SearchMethod::Exact);
        if only_exact && params.predicate.is_none() {
            return Err(HybridSearchError::NoPredicate);
        }
        if live && params.k > MAX_LIVE_RESULTS {
            return Err(HybridSearchError::TooManyLiveResults);
        }
        if !params.methods.contains(&SearchMethod::Semantic) {
            return Ok(None);
        }
        let registry = params.index_registry;
        let index = registry
            .first_vector_index_attribute()
            .and_then(|attribute| registry.get_vector_index(&attribute))
            .ok_or(HybridSearchError::NoVectorIndex)?;
        match params.query_vector {
            Some(vector) => fits(&index, vector)?,
            None if self.embedding_provider.is_none() => {
                return Err(HybridSearchError::NoEmbeddingProvider);
            }
            None => {}
        }
        Ok(Some(index))
    }

    /// The vector of `text`, for a search of `index`.
    async fn embed(&self, text: &str, index: &VectorIndex) -> Result<Vec<f32>, HybridSearchError> {
        let provider = self
            .embedding_provider
            .as_ref()
            .ok_or(HybridSearchError::NoEmbeddingProvider)?;
        let vector = tokio::time::timeout(MAX_EMBEDDING_TIME, provider.embed(text))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|answer| answer.map_err(anyhow::Error::from))
            .map_err(HybridSearchError::Embedding)?;
        fits(index, &vector)?;
        Ok(vector)
    }

    /// Runs a search that [`prepare`](Self::prepare) let through: scans the map for
    /// `exact`, and the rest as [`search_parts`](Self::search_parts).
    ///
    /// # Errors
    ///
    /// `Store` when the scan failed, and those of
    /// [`search_parts`](Self::search_parts).
    pub(crate) async fn search_prepared(
        &self,
        params: HybridSearchParams<'_>,
        prepared: Prepared,
    ) -> Result<Vec<HybridSearchResult>, HybridSearchError> {
        let condition = params.predicate.zip(prepared.patterns);
        let exact = match &condition {
            Some(condition) if params.methods.contains(&SearchMethod::Exact) => self
                .exact_matches(
                    params.map_name,
                    std::slice::from_ref(condition),
                    Duration::MAX,
                )
                .await?
                .pop()
                .flatten(),
            _ => None,
        };
        let index = prepared.index.as_ref();
        self.search_parts(
            params,
            condition.as_ref(),
            exact,
            index,
            &mut self.shared(1),
        )
        .await
    }

    /// What `searches` searches of one pass share, or one that is asked once: records only
    /// if there are more than one, up to [`MAX_SHARED_KEYS`] and [`MAX_SHARED_BYTES`].
    pub(crate) fn shared(&self, searches: usize) -> Shared {
        #[cfg(not(test))]
        let (room, bytes) = (MAX_SHARED_KEYS, MAX_SHARED_BYTES);
        #[cfg(test)]
        let (room, bytes) = {
            use std::sync::atomic::Ordering::Relaxed;
            (
                self.shared_keys.load(Relaxed),
                self.shared_bytes.load(Relaxed),
            )
        };
        Shared {
            now: self.record_store_factory.now_ms(),
            room: if searches > 1 { room } else { 0 },
            bytes,
            rows: HashMap::new(),
            text: String::new(),
            rankings: HashMap::new(),
        }
    }

    /// Fuses the best hits of `fullText`, of the map's full-text index as it is, and of
    /// `semantic`, on `index`, with `exact`, the keys that matched the predicate.
    ///
    /// Every key is read once and is a result only if a reader may see it
    /// (`TG-TTL-001`) and the record that was read, which is the one returned, matches
    /// `condition`, whatever part gave it (`TG-SRCH-002` (e)). Only results count among
    /// the `k` and in the ranks. A key whose read fails is left out.
    ///
    /// # Errors
    ///
    /// `Internal` when the search of the vector index panicked, `NoEmbeddingProvider`
    /// for a `semantic` part without a vector.
    pub(crate) async fn search_parts(
        &self,
        params: HybridSearchParams<'_>,
        condition: Option<&Condition<'_>>,
        exact: Option<Vec<String>>,
        index: Option<&Arc<VectorIndex>>,
        shared: &mut Shared,
    ) -> Result<Vec<HybridSearchResult>, HybridSearchError> {
        let k = params.k.min(MAX_HITS);
        if k == 0 {
            return Ok(Vec::new());
        }
        let mut walk = Walk {
            factory: &self.record_store_factory,
            map_name: params.map_name,
            condition,
            include_value: params.include_value,
            shared,
            judged: HashMap::new(),
            steps: 0,
            turn: Instant::now(),
        };
        let mut ranked_lists: Vec<Vec<RankedEntry>> = Vec::new();
        // Track which list index corresponds to which method for method_scores mapping.
        let mut method_order: Vec<SearchMethod> = Vec::new();

        if let Some(exact) = exact {
            // Every match ranks equal: 1/(rrf_k+1) for each.
            let exact = exact.into_iter().map(|key| RankedEntry {
                key,
                rank: 1,
                original_score: 1.0,
            });
            ranked_lists.push(exact.collect());
            method_order.push(SearchMethod::Exact);
        }
        if params.methods.contains(&SearchMethod::FullText) && !params.query_text.is_empty() {
            let part = Part::Text(params.query_text);
            ranked_lists.push(self.rank(&mut walk, &part, k).await?);
            method_order.push(SearchMethod::FullText);
        }
        if let Some(index) = index {
            // A pass never asks the provider: the subscription keeps its vector.
            let vector = params
                .query_vector
                .ok_or(HybridSearchError::NoEmbeddingProvider)?;
            let part = Part::Vector(index, vector);
            ranked_lists.push(self.rank(&mut walk, &part, k).await?);
            method_order.push(SearchMethod::Semantic);
        }

        #[cfg(test)]
        {
            let bodies = walk.judged.values();
            let bodies = bodies.filter(|row| matches!(row, Some(Row::Record(_))));
            super::BODIES.set(super::BODIES.get().max(bodies.count()));
        }
        let mut results = Vec::new();
        // The parts that rank gave keys that are judged already.
        let mut unread = MAX_HITS;
        for fused in rrf::fuse(&ranked_lists, self.rrf_k, usize::MAX) {
            if results.len() == k {
                break;
            }
            if !walk.judged.contains_key(&fused.key) {
                if unread == 0 {
                    continue;
                }
                unread -= 1;
                walk.keeps(&fused.key).await;
            }
            let Some(Some(row)) = walk.judged.remove(&fused.key) else {
                continue;
            };
            let value = match row {
                Row::Record(record) => Some(Arc::unwrap_or_clone(record)),
                Row::Bare => None,
            };
            let scores = fused.method_scores.iter();
            results.push(HybridSearchResult {
                key: fused.key,
                score: fused.score,
                method_scores: scores
                    .map(|(at, score)| (method_order[*at], *score))
                    .collect(),
                value,
            });
        }
        Ok(results)
    }

    /// The best `k` hits of `part` that are results, fewer if [`MAX_HITS`] hits hold no
    /// more (`TG-SRCH-002` (f)). The index is asked for more until there are enough,
    /// and the last round counts.
    async fn rank(
        &self,
        walk: &mut Walk<'_>,
        part: &Part<'_>,
        k: usize,
    ) -> Result<Vec<RankedEntry>, HybridSearchError> {
        // Some hits will not match.
        let first = if walk.condition.is_some() { 4 * k } else { k };
        let mut asked = first.min(MAX_HITS);
        loop {
            let (hits, next) = match part {
                Part::Text(text) => {
                    let hits = self.rank_text(walk, text, asked);
                    #[cfg(test)]
                    self.search_service.rank_hold.pass(walk.map_name).await;
                    // This index gives all it has, so a text is ranked twice at the most.
                    let next = (hits.len() >= asked).then_some(MAX_HITS);
                    (hits, next)
                }
                Part::Vector(index, vector) => {
                    let (hits, held) = self.nearest(index, vector, asked).await?;
                    // This one leaves out removed keys after it has cut its list, so
                    // the number of hits says nothing.
                    (Arc::new(hits), (asked < held).then_some(4 * asked))
                }
            };
            let best = walk.best(&hits, k).await;
            match next {
                Some(next) if best.len() < k && asked < MAX_HITS => asked = next.min(MAX_HITS),
                _ => return Ok(best),
            }
        }
    }

    /// The best `limit` hits for `text` in the current index of the map, ranked once for
    /// all searches of a pass that ask the same.
    fn rank_text(&self, walk: &mut Walk<'_>, text: &str, limit: usize) -> Arc<Hits> {
        if walk.shared.text != text {
            walk.shared.text = text.to_string();
            walk.shared.rankings.clear();
        }
        let ranked = walk.shared.rankings.entry(limit).or_insert_with(|| {
            let indexes = self.search_service.indexes.read();
            // A map without a stored record has no index.
            let index = indexes.get(walk.map_name);
            Arc::new(index.map_or_else(Vec::new, |index| index.rank(text, limit)))
        });
        Arc::clone(ranked)
    }

    /// The keys of `map_name` whose stored or resident `Lww` value matches each
    /// of `predicates`, each with its compiled patterns: one list per predicate, from
    /// one `scan_merged` of the
    /// map (`TG-READ-001`). No scalar index is consulted, so an index that
    /// misses a key cannot drop a match.
    ///
    /// The scan lets other tasks run every [`TURN`]. A predicate that has used
    /// `limit` of it is left out of the rest and has no list; without any left the
    /// scan ends.
    ///
    /// # Errors
    ///
    /// `HybridSearchError::Store` when the scan fails; never a partial list.
    pub(crate) async fn exact_matches(
        &self,
        map_name: &str,
        predicates: &[Condition<'_>],
        limit: Duration,
    ) -> Result<Vec<Option<Vec<String>>>, HybridSearchError> {
        // Behind locks only because a batch is judged in a future of its own; none is
        // held across an await.
        let lists = Mutex::new(vec![Some(Vec::new()); predicates.len()]);
        let used = Mutex::new(vec![Duration::ZERO; predicates.len()]);
        let turn = Mutex::new(Instant::now());
        let scanned = self
            .record_store_factory
            .scan_merged_batches(map_name, |batch| {
                let (lists, used, turn) = (&lists, &used, &turn);
                async move {
                    for (key, value) in batch {
                        let RecordValue::Lww { value, .. } = &value else {
                            continue;
                        };
                        let row = value_to_rmpv(value);
                        for (at, (predicate, patterns)) in predicates.iter().enumerate() {
                            if patterns.lack_room() {
                                for (_, patterns) in predicates {
                                    patterns.drop_caches();
                                }
                            }
                            if let Some(list) = &mut lists.lock()[at] {
                                let started = Instant::now();
                                if patterns.matches(predicate, None, &row) {
                                    list.push(key.clone());
                                }
                                used.lock()[at] += started.elapsed();
                            }
                            #[cfg(test)]
                            {
                                used.lock()[at] += self.slowed_by(predicate);
                            }
                            if used.lock()[at] >= limit {
                                let mut lists = lists.lock();
                                lists[at] = None;
                                // Ends the scan: nobody waits for the rest of it.
                                let left = lists.iter().any(Option::is_some);
                                anyhow::ensure!(left, "every predicate is out of time");
                            }
                            if turn.lock().elapsed() >= TURN {
                                tokio::task::yield_now().await;
                                *turn.lock() = Instant::now();
                            }
                        }
                    }
                    Ok(())
                }
            })
            .await;
        let mut lists = lists.into_inner();
        if let Err(error) = scanned {
            if lists.iter().any(Option::is_some) {
                return Err(HybridSearchError::Store(error));
            }
        }
        // Every match ranks equally; a stable order makes the `k` cut-off of the
        // fusion deterministic.
        for list in lists.iter_mut().flatten() {
            list.sort_unstable();
        }
        Ok(lists)
    }

    #[cfg(test)]
    fn slowed_by(&self, predicate: &PredicateNode) -> Duration {
        let value = predicate.value.as_ref().and_then(rmpv::Value::as_str);
        let slowed = self.slowed.lock();
        value
            .and_then(|value| slowed.get(value))
            .copied()
            .unwrap_or_default()
    }

    /// The `limit` nearest to `vector` in `index`, and how many entries the index holds,
    /// those of removed keys included. On a blocking thread, because it computes for as
    /// long as the index is large. A panic there is the error of this search
    /// (`TG-SRCH-002` (b)).
    async fn nearest(
        &self,
        index: &Arc<VectorIndex>,
        vector: &[f32],
        limit: usize,
    ) -> Result<(Hits, usize), HybridSearchError> {
        let (index, vector) = (Arc::clone(index), vector.to_vec());
        #[cfg(test)]
        let panics = self.vector_panic.load(std::sync::atomic::Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            assert!(!panics, "injected");
            let stats = index.stats();
            let held = usize::try_from(stats.vector_count + stats.pending_updates);
            // Twice as many candidates as hits, as in a `VECTOR_SEARCH`, for its recall.
            let hits = index.search_nearest(&vector, limit, limit * 2);
            (hits, held.unwrap_or(usize::MAX))
        })
        .await
        .map_err(|error| HybridSearchError::Internal(error.into()))
    }
}

/// Whether `vector`, the caller's or the provider's, can be compared with the vectors
/// of `index` (`TG-SRCH-003`).
fn fits(index: &VectorIndex, vector: &[f32]) -> Result<(), HybridSearchError> {
    if vector.len() != usize::from(index.dimension()) {
        return Err(HybridSearchError::VectorLength);
    }
    if !vector.iter().all(|value| value.is_finite()) {
        return Err(HybridSearchError::VectorNotFinite);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dashmap::DashMap;
    use parking_lot::RwLock;

    use super::*;
    use crate::network::connection::ConnectionRegistry;
    use crate::service::domain::embedding::noop::NoopEmbeddingProvider;
    use crate::service::domain::embedding::NoopConfig;
    use crate::service::domain::index::registry::IndexRegistry;
    use crate::service::domain::search::{HybridSearchRegistry, SearchRegistry, SearchService};
    use crate::storage::datastores::NullDataStore;
    use crate::storage::impls::StorageConfig;
    use crate::storage::RecordStoreFactory;

    fn make_search_service(factory: Arc<RecordStoreFactory>) -> Arc<SearchService> {
        let reg = Arc::new(SearchRegistry::new());
        let hybrid_reg = Arc::new(HybridSearchRegistry::new());
        let indexes = Arc::new(RwLock::new(std::collections::HashMap::new()));
        let conn_reg = Arc::new(ConnectionRegistry::new());
        let needs_population = Arc::new(DashMap::new());
        Arc::new(SearchService::new(
            reg,
            hybrid_reg,
            indexes,
            factory,
            conn_reg,
            needs_population,
            Arc::new(crate::service::domain::index::IndexObserverFactory::new()),
        ))
    }

    fn make_empty_factory() -> Arc<RecordStoreFactory> {
        Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ))
    }

    /// A provider that counts its calls and answers nothing but `answer`; without one
    /// it does not answer at all.
    struct TestProvider {
        calls: std::sync::atomic::AtomicUsize,
        answer: Option<&'static str>,
    }

    #[async_trait::async_trait]
    impl EmbeddingProvider for TestProvider {
        fn name(&self) -> &'static str {
            "test"
        }
        fn dimension(&self) -> u16 {
            3
        }
        async fn embed(
            &self,
            _text: &str,
        ) -> Result<Vec<f32>, crate::service::domain::embedding::EmbeddingError> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(answer) = self.answer else {
                return std::future::pending().await;
            };
            Err(crate::service::domain::embedding::EmbeddingError::Http(
                answer.to_string(),
            ))
        }
    }

    /// An engine whose provider answers `answer`, and that provider.
    fn engine_with(answer: Option<&'static str>) -> (HybridSearchEngine, Arc<TestProvider>) {
        let provider = Arc::new(TestProvider {
            calls: std::sync::atomic::AtomicUsize::new(0),
            answer,
        });
        let factory = make_empty_factory();
        let svc = make_search_service(Arc::clone(&factory));
        let engine = HybridSearchEngine::new(svc, factory, Some(Arc::clone(&provider) as _));
        (engine, provider)
    }

    fn vector_registry() -> IndexRegistry {
        let registry = IndexRegistry::new();
        registry.add_vector_index("v", 3, topgun_core::vector::DistanceMetric::Cosine);
        registry
    }

    /// TG-SRCH-002 (b): a search that could not find anything is an error, once and
    /// live, in fixed words and in this order, and the provider is not asked for it.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_search_that_cannot_be_served_is_refused_before_the_provider_is_asked() {
        use SearchMethod::{Exact, FullText, Semantic};

        const NO_METHOD: &str = "no search method given";
        const NO_PREDICATE: &str = "exact search needs a predicate";
        const TOO_MANY: &str = "a live hybrid search returns at most 200 results";
        const NO_INDEX: &str = "semantic search needs a vector index on this map";
        const NO_PROVIDER: &str = "no embedding provider configured for semantic search";
        const LENGTH: &str = "the query vector does not have the length of this map's vector index";

        // engine, registry, methods, predicate, vector, k; the error once and live.
        type Case<'a> = (
            &'a HybridSearchEngine,
            &'a IndexRegistry,
            &'a [SearchMethod],
            Option<&'a PredicateNode>,
            Option<&'a [f32]>,
            usize,
            Option<&'a str>,
            Option<&'a str>,
        );

        let (asked, provider) = engine_with(None);
        let factory = make_empty_factory();
        let alone =
            HybridSearchEngine::new(make_search_service(Arc::clone(&factory)), factory, None);
        let (plain, indexed) = (IndexRegistry::new(), vector_registry());
        let predicate = PredicateNode::default();
        let predicate = Some(&predicate);
        let short: Option<&[f32]> = Some(&[1.0]);
        let good: Option<&[f32]> = Some(&[1.0, 0.0, 0.0]);

        let both = |error| (Some(error), Some(error));
        let mut cases: Vec<Case<'_>> = Vec::new();
        let mut case = |engine, registry, methods, predicate, vector, k, errors: (_, _)| {
            cases.push((
                engine, registry, methods, predicate, vector, k, errors.0, errors.1,
            ));
        };
        case(&alone, &plain, &[], predicate, None, 201, both(NO_METHOD));
        case(
            &alone,
            &plain,
            &[Exact],
            None,
            None,
            201,
            both(NO_PREDICATE),
        );
        case(
            &alone,
            &plain,
            &[Exact; 2],
            None,
            None,
            5,
            both(NO_PREDICATE),
        );
        case(&alone, &plain, &[Exact], predicate, None, 5, (None, None));
        case(
            &alone,
            &plain,
            &[Exact, FullText],
            None,
            None,
            5,
            (None, None),
        );
        case(&alone, &plain, &[FullText], None, None, 200, (None, None));
        case(
            &alone,
            &plain,
            &[FullText],
            None,
            None,
            201,
            (None, Some(TOO_MANY)),
        );
        case(
            &asked,
            &plain,
            &[Semantic],
            None,
            None,
            201,
            (Some(NO_INDEX), Some(TOO_MANY)),
        );
        case(&asked, &plain, &[Semantic], None, good, 5, both(NO_INDEX));
        case(
            &alone,
            &plain,
            &[FullText, Semantic],
            None,
            None,
            5,
            both(NO_INDEX),
        );
        case(
            &alone,
            &indexed,
            &[Semantic],
            None,
            None,
            5,
            both(NO_PROVIDER),
        );
        case(&asked, &indexed, &[Semantic], None, short, 5, both(LENGTH));
        case(
            &alone,
            &indexed,
            &[Exact, Semantic],
            None,
            good,
            5,
            (None, None),
        );
        for (engine, index_registry, methods, predicate, query_vector, k, once, live) in cases {
            for (live, error) in [(false, once), (true, live)] {
                let params = HybridSearchParams {
                    map_name: "test-map",
                    index_registry,
                    query_text: "hello",
                    query_vector,
                    predicate,
                    methods,
                    k,
                    include_value: false,
                };
                let answer = engine.prepare(&params, live).await.err();
                let answer = answer.map(|error| error.to_string());
                assert_eq!(answer.as_deref(), error, "{methods:?}, k {k}, live {live}");
            }
        }
        let calls = provider.calls.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(calls, 0, "the provider was asked");
    }

    /// TG-SRCH-002 (b): what a provider answers stays in the error for the log, and
    /// one that does not answer is given up after four seconds.
    #[tokio::test(start_paused = true)]
    async fn an_embedding_provider_that_fails_is_named_without_its_answer() {
        for (answer, seconds) in [(Some("key sk-1 of 10.0.0.7"), 0), (None, 4)] {
            let (engine, provider) = engine_with(answer);
            let started = tokio::time::Instant::now();
            let error = engine
                .hybrid_search(HybridSearchParams {
                    map_name: "test-map",
                    index_registry: &vector_registry(),
                    query_text: "hello",
                    query_vector: None,
                    predicate: None,
                    methods: &[SearchMethod::FullText, SearchMethod::Semantic],
                    k: 10,
                    include_value: false,
                })
                .await
                .unwrap_err();
            assert_eq!(started.elapsed().as_secs(), seconds);
            assert_eq!(error.to_string(), "the embedding provider failed");
            let logged = super::super::for_log(error);
            assert!(
                logged.contains(answer.unwrap_or("deadline has elapsed")),
                "{logged}"
            );
            let calls = provider.calls.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(calls, 1);
        }
    }

    // -----------------------------------------------------------------------
    // Single-method passthrough: FullText only
    // -----------------------------------------------------------------------

    /// When only `FullText` is requested against an empty map, results are empty.
    #[tokio::test]
    async fn test_fulltext_only_empty_map_returns_empty() {
        let factory = make_empty_factory();
        let svc = make_search_service(Arc::clone(&factory));
        let engine = HybridSearchEngine::new(svc, factory, None);
        let registry = IndexRegistry::new();

        let results = engine
            .hybrid_search(HybridSearchParams {
                map_name: "test-map",
                index_registry: &registry,
                query_text: "hello",
                query_vector: None,
                predicate: None,
                methods: &[SearchMethod::FullText],
                k: 10,
                include_value: false,
            })
            .await
            .unwrap();

        assert!(results.is_empty());
    }

    /// TG-SRCH-003 (c): the scan goes on for as long as a predicate has time left, and
    /// ends once none has. Another failure of it stays one.
    #[tokio::test]
    async fn a_scan_ends_when_every_predicate_is_out_of_time() {
        use crate::storage::factory::test_store::TestStore;
        use crate::storage::factory::ttl_fixture::ts;
        use topgun_core::types::Value;

        let store = Arc::new(TestStore::new(1));
        for n in 0..10 {
            let row = RecordValue::Lww {
                value: Value::String("x".to_string()),
                timestamp: ts(1_000),
                ttl_ms: None,
            };
            store.put_row("m", &format!("k{n}"), row);
        }
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&store) as _,
            Vec::new(),
        ));
        let engine =
            HybridSearchEngine::new(make_search_service(Arc::clone(&factory)), factory, None);
        let named = |name: &str| PredicateNode {
            value: Some(name.into()),
            ..PredicateNode::default()
        };
        let (slow, slower, quick) = (named("slow"), named("slower"), named("quick"));
        let slowest = named("slowest");
        *engine.slowed.lock() = HashMap::from([
            ("slow".to_string(), Duration::from_millis(400)),
            ("slower".to_string(), Duration::from_millis(600)),
            ("slowest".to_string(), Duration::from_secs(1)),
        ]);
        let scan = async |predicates: &[&PredicateNode]| {
            let before = store.calls();
            let predicates: Vec<_> = (predicates.iter())
                .map(|predicate| (*predicate, QueryPatterns::default()))
                .collect();
            let limit = Duration::from_secs(1);
            let lists = engine.exact_matches("m", &predicates, limit).await;
            (lists, store.calls() - before)
        };
        let (lists, all) = scan(&[&slow, &quick]).await;
        assert_eq!(lists.unwrap(), [None, Some(Vec::new())]);
        let (lists, some) = scan(&[&slow, &slower]).await;
        assert_eq!(lists.unwrap(), [None, None]);
        assert!(all >= 10 && some <= 4, "{all} reads, then {some}");
        store.fail_resumed_scans("m");
        // It fails after the first record, when one of the two is out already.
        assert!(scan(&[&slowest, &quick]).await.0.is_err());
    }

    /// TG-SRCH-003 (b): the vector of the caller or of the provider is held to
    /// the index that is searched.
    #[tokio::test]
    async fn a_query_vector_that_does_not_fit_the_index_is_an_error() {
        use topgun_core::vector::DistanceMetric;

        const LENGTH: &str = "the query vector does not have the length of this map's vector index";
        const FINITE: &str = "the query vector holds a value that is not a finite number";
        let factory = make_empty_factory();
        let svc = make_search_service(Arc::clone(&factory));
        let provider = Arc::new(NoopEmbeddingProvider::new(&NoopConfig { dimension: 4 }));
        let engine = HybridSearchEngine::new(svc, factory, Some(provider));
        let registry = IndexRegistry::new();
        registry.add_vector_index("v", 3, DistanceMetric::Cosine);

        let cases: [(Option<&[f32]>, Option<&str>); 7] = [
            (Some(&[1.0, 0.0, 0.0]), None),
            (Some(&[1.0, 0.0]), Some(LENGTH)),
            (Some(&[1.0, 0.0, 0.0, 0.0]), Some(LENGTH)),
            (Some(&[]), Some(LENGTH)),
            (Some(&[1.0, f32::NAN, 0.0]), Some(FINITE)),
            (Some(&[1.0, 0.0, f32::INFINITY]), Some(FINITE)),
            // The provider makes four values, the index has three.
            (None, Some(LENGTH)),
        ];
        for (query_vector, error) in cases {
            let answer = engine
                .hybrid_search(HybridSearchParams {
                    map_name: "test-map",
                    index_registry: &registry,
                    query_text: "hello",
                    query_vector,
                    predicate: None,
                    methods: &[SearchMethod::Semantic],
                    k: 10,
                    include_value: false,
                })
                .await;
            let text = answer.err().map(|error| error.to_string());
            assert_eq!(text.as_deref(), error, "{query_vector:?}");
        }
    }

    // -----------------------------------------------------------------------
    // method_scores contains entries only for methods that produced a hit
    // -----------------------------------------------------------------------

    /// Verifies that `method_scores` is empty when no methods produce results.
    #[tokio::test]
    async fn test_method_scores_empty_when_no_hits() {
        let factory = make_empty_factory();
        let svc = make_search_service(Arc::clone(&factory));
        let engine = HybridSearchEngine::new(svc, factory, None);
        let registry = IndexRegistry::new();

        // FullText on an empty map: no docs, no fused results.
        let results = engine
            .hybrid_search(HybridSearchParams {
                map_name: "test-map",
                index_registry: &registry,
                query_text: "anything",
                query_vector: None,
                predicate: None,
                methods: &[SearchMethod::FullText],
                k: 10,
                include_value: false,
            })
            .await
            .unwrap();

        // No results means no method_scores to inspect, but the call must succeed.
        assert!(results.is_empty());
    }

    // -----------------------------------------------------------------------
    // SearchMethod serde round-trip
    // -----------------------------------------------------------------------

    /// Verifies that `SearchMethod` serde derives produce camelCase JSON output.
    #[test]
    fn test_search_method_serde_camel_case() {
        let json = serde_json::to_string(&SearchMethod::FullText).unwrap();
        assert_eq!(json, "\"fullText\"");
        let json = serde_json::to_string(&SearchMethod::Exact).unwrap();
        assert_eq!(json, "\"exact\"");
        let json = serde_json::to_string(&SearchMethod::Semantic).unwrap();
        assert_eq!(json, "\"semantic\"");
    }

    // -----------------------------------------------------------------------
    // TG-READ-001: exact never trusts a scalar index as complete
    // -----------------------------------------------------------------------

    /// AC20: a hash index on `status` that misses key `k`, while `k` with
    /// `status: 'open'` is only in the data store: `exact` still returns `k`.
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_read_001_exact_returns_a_stored_key_the_index_misses() {
        use topgun_core::messages::base::PredicateOp;

        use crate::storage::factory::test_store::TestStore;
        use crate::storage::MapDataStore;

        let store = Arc::new(TestStore::new(100));
        store
            .add(
                "m",
                "k",
                &RecordValue::Lww {
                    value: topgun_core::types::Value::Map(std::collections::BTreeMap::from([(
                        "status".to_string(),
                        topgun_core::types::Value::String("open".to_string()),
                    )])),
                    timestamp: topgun_core::hlc::Timestamp {
                        millis: 1_000,
                        counter: 0,
                        node_id: "n".to_string(),
                    },
                    ttl_ms: None,
                },
                1_000,
            )
            .await
            .unwrap();
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            store,
            Vec::new(),
        ));
        let svc = make_search_service(Arc::clone(&factory));
        let engine = HybridSearchEngine::new(svc, factory, None);
        let registry = IndexRegistry::new();
        registry.add_hash_index("status");
        let predicate = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("status".to_string()),
            value: Some(rmpv::Value::String("open".into())),
            ..PredicateNode::default()
        };

        let results = engine
            .hybrid_search(HybridSearchParams {
                map_name: "m",
                index_registry: &registry,
                query_text: "",
                query_vector: None,
                predicate: Some(&predicate),
                methods: &[SearchMethod::Exact],
                k: 10,
                include_value: true,
            })
            .await
            .unwrap();

        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].key, "k");
        assert!(
            results[0].value.is_some(),
            "includeValue reads the stored value"
        );
    }

    // -----------------------------------------------------------------------
    // TG-TTL-001: every fused key is checked by a point read
    // -----------------------------------------------------------------------

    mod ttl_reads {
        use std::sync::Arc;

        use topgun_core::hash_to_partition;
        use topgun_core::types::Value;

        use super::make_search_service;
        use crate::service::domain::index::registry::IndexRegistry;
        use crate::service::domain::search::hybrid::{
            HybridSearchEngine, HybridSearchParams, HybridSearchResult, SearchMethod,
        };
        use crate::storage::expiry::ManualClock;
        use crate::storage::factory::test_store::TestStore;
        use crate::storage::factory::ttl_fixture::{expired_now, ts, wall_stamp, TTL_MS};
        use crate::storage::impls::StorageConfig;
        use crate::storage::key_writer::KeyWriteToken;
        use crate::storage::record::RecordValue;
        use crate::storage::record_store::CallerProvenance;
        use crate::storage::RecordStoreFactory;

        const MAP: &str = "m";

        fn lww(millis: u64, ttl_ms: Option<u64>) -> RecordValue {
            RecordValue::Lww {
                value: Value::String("v".to_string()),
                timestamp: ts(millis),
                ttl_ms,
            }
        }

        /// A map with an expired stored-only key, an expired resident-only key
        /// and a stored key without a TTL, read with the clock 30 days on.
        async fn setup() -> (HybridSearchEngine, Arc<TestStore>) {
            let w = wall_stamp();
            let store = Arc::new(TestStore::new(100));
            store.put_row(MAP, "gone_stored", lww(w, Some(TTL_MS)));
            store.put_row(MAP, "kept", lww(w, None));
            let factory = Arc::new(
                RecordStoreFactory::new(StorageConfig::default(), store.clone(), Vec::new())
                    .with_clock(Arc::new(ManualClock::new(expired_now()))),
            );
            factory
                .get_or_create(MAP, hash_to_partition("gone_resident"))
                .put(
                    &KeyWriteToken::for_test(MAP, "gone_resident"),
                    "gone_resident",
                    lww(w, Some(TTL_MS)),
                    CallerProvenance::Replication,
                )
                .await
                .unwrap();
            let svc = make_search_service(Arc::clone(&factory));
            (HybridSearchEngine::new(svc, factory, None), store)
        }

        /// The fused list holds every key of the map: the exact leg is given
        /// them, as an index that has not yet dropped an expired key would.
        async fn run(engine: &HybridSearchEngine, include_value: bool) -> Vec<HybridSearchResult> {
            let registry = IndexRegistry::new();
            engine
                .search_parts(
                    HybridSearchParams {
                        map_name: MAP,
                        index_registry: &registry,
                        query_text: "",
                        query_vector: None,
                        predicate: None,
                        methods: &[SearchMethod::Exact],
                        k: 10,
                        include_value,
                    },
                    None,
                    Some(
                        ["gone_resident", "gone_stored", "kept"]
                            .map(str::to_string)
                            .to_vec(),
                    ),
                    None,
                    &mut engine.shared(1),
                )
                .await
                .expect("the search answers")
        }

        fn keys(results: &[HybridSearchResult]) -> Vec<String> {
            let mut keys: Vec<String> = results.iter().map(|r| r.key.clone()).collect();
            keys.sort();
            keys
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn hybrid_search_hides_expired_without_include_value() {
            let (engine, _store) = setup().await;
            let results = run(&engine, false).await;
            assert_eq!(keys(&results), vec!["kept"]);
            assert!(results[0].value.is_none());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn hybrid_search_hides_expired_with_include_value() {
            let (engine, _store) = setup().await;
            let results = run(&engine, true).await;
            assert_eq!(keys(&results), vec!["kept"]);
            assert_eq!(results[0].value, Some(rmpv::Value::String("v".into())));
        }

        /// A fused key whose point read fails is left out and the search
        /// still answers, with every other key.
        #[tokio::test(flavor = "multi_thread")]
        async fn hybrid_search_drops_a_hit_whose_read_fails() {
            let (engine, store) = setup().await;
            store.put_row(MAP, "gone_stored", lww(wall_stamp(), None));
            store.fail_loads(MAP, "kept");

            for include_value in [false, true] {
                let results = run(&engine, include_value).await;
                assert_eq!(
                    keys(&results),
                    vec!["gone_stored"],
                    "include_value {include_value}"
                );
            }
        }
    }
}
