//! `PredicateEngine` module providing pure-function predicate evaluation.
//!
//! Evaluates `PredicateNode` trees and `where` filters against
//! `rmpv::Value` record data. Used by `QueryService` for initial query evaluation
//! and by live-query delivery (`QueryRegistry::deliver_mutation`) for standing
//! query re-evaluation.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use dashmap::DashMap;
use parking_lot::Mutex;
use regex::{Regex, RegexBuilder};
use regex_automata::nfa::thompson::{self, WhichCaptures};
use regex_automata::{meta, util::syntax, Input, MatchKind};
use topgun_core::messages::base::{PredicateNode, PredicateOp, Query, SortDirection, SortField};
use topgun_core::messages::query::QueryResultEntry;
use topgun_core::types::Value;

// ---------------------------------------------------------------------------
// Value conversion
// ---------------------------------------------------------------------------

/// Converts a `Value` (from `RecordValue::Lww`) to `rmpv::Value` for predicate evaluation.
///
/// Used by the query module for constructing `QueryUpdatePayload` values
/// during mutation observation and for initial query evaluation.
pub(crate) fn value_to_rmpv(value: &Value) -> rmpv::Value {
    match value {
        Value::Null => rmpv::Value::Nil,
        Value::Bool(b) => rmpv::Value::Boolean(*b),
        Value::Int(i) => rmpv::Value::Integer((*i).into()),
        Value::Float(f) => rmpv::Value::F64(*f),
        Value::String(s) => rmpv::Value::String(s.clone().into()),
        Value::Bytes(b) => rmpv::Value::Binary(b.clone()),
        Value::Array(a) => rmpv::Value::Array(a.iter().map(value_to_rmpv).collect()),
        Value::Map(m) => rmpv::Value::Map(
            m.iter()
                .map(|(k, v)| (rmpv::Value::String(k.clone().into()), value_to_rmpv(v)))
                .collect(),
        ),
    }
}

// ---------------------------------------------------------------------------
// Evaluation context
// ---------------------------------------------------------------------------

/// Evaluation context for predicate resolution.
///
/// Carries the authenticated principal (as `rmpv::Value` for uniform dot-path
/// access) and the record being evaluated.
pub struct EvalContext<'a> {
    pub auth: Option<&'a rmpv::Value>,
    pub data: &'a rmpv::Value,
}

impl<'a> EvalContext<'a> {
    /// Creates a data-only context with no auth. Backward-compatible shorthand.
    #[must_use]
    pub fn data_only(data: &'a rmpv::Value) -> Self {
        EvalContext { auth: None, data }
    }
}

// ---------------------------------------------------------------------------
// Predicate evaluation
// ---------------------------------------------------------------------------

/// Evaluates a `PredicateNode` tree against an evaluation context.
///
/// The `ctx.data` value is expected to be an `rmpv::Value::Map` for field-level
/// access. Returns `false` if data is not a Map. `ctx.auth` is used when the
/// predicate contains a `value_ref` pointing to the `auth` namespace.
///
/// Query scope: an attribute `auth.…` is a record path, because the client
/// evaluates the same predicate locally against the record. Two more answers
/// are a query's alone, so that a stored policy keeps the ones it has
/// (`TG-PRED-001`): a null value that matches nothing, and the search for a
/// literal pattern as text.
///
/// Compiles the predicate's patterns at each call: whoever asks for many records
/// compiles them once ([`QueryPatterns`]).
#[must_use]
pub fn evaluate_predicate(predicate: &PredicateNode, ctx: &EvalContext) -> bool {
    let patterns = QueryPatterns::compile_now(predicate).unwrap_or_default();
    evaluate_query(predicate, ctx, None, &|pattern| patterns.get(pattern))
}

/// Evaluates a client's predicate, whose compiled patterns `find` gives, on one
/// record. With its `key`, the attribute `_key` names that, whatever the record
/// holds under the name (`TG-PRED-001`).
fn evaluate_query(
    predicate: &PredicateNode,
    ctx: &EvalContext,
    key: Option<&str>,
    find: FindPattern,
) -> bool {
    let matching = Matching {
        find,
        spent: Cell::new(0),
    };
    let query = QueryScope {
        key,
        unknown: false,
        matching: Some(&matching),
    };
    evaluate_scoped(predicate, ctx, None, query)
}

/// Evaluates a permission-policy condition (`TG-AUTHZ-002`) with no resource:
/// a comparison with any `resource.…` reference is unknown, a null check on
/// `resource.map` or `resource.key` is definitive (both are null), and a null
/// check on any other `resource` reference is unknown.
/// [`evaluate_policy_condition_on`] is the entry the policy evaluator uses.
///
/// An attribute `auth` or `auth.…` names the authenticated principal
/// (`ctx.auth`) and is never read from the record, so no record content can
/// satisfy or defeat a condition's reference to the caller. Every other
/// attribute reads `ctx.data`.
///
/// A leaf other than `IsNull`/`IsNotNull` whose attribute or `value_ref` is an
/// `auth` reference that does not resolve in the principal (no principal, or a
/// field it does not carry) evaluates to `unknown`, before the record side is
/// looked at; `Not` evaluates its child with `!unknown`. Called with
/// `unknown = false` for an allow and `true` for a deny, an unresolved
/// reference never makes an allow match nor keeps a deny from applying. This
/// is a sound over-approximation of Kleene three-valued evaluation: a leaf
/// with an unresolved `auth` reference is unknown even where the record side
/// alone would be false; it never fails open.
#[must_use]
pub fn evaluate_policy_condition(
    predicate: &PredicateNode,
    ctx: &EvalContext,
    unknown: bool,
) -> bool {
    evaluate_scoped(
        predicate,
        ctx,
        Some(PolicyScope {
            unknown,
            resource: None,
        }),
        QueryScope::default(),
    )
}

/// Evaluates a permission-policy condition against the evaluated resource
/// `{map, key?}` (`TG-AUTHZ-002`, `TG-AUTHZ-003`).
///
/// As [`evaluate_policy_condition`], and in addition `resource.map` and
/// `resource.key` (attribute or `value_ref`) name the evaluated map and key,
/// never a record field. A leaf is `unknown` when it names `resource.key` and
/// the operation has no key, when it names `resource` or any `resource.…`
/// field other than `map` and `key`, or when its `value_ref` names a namespace
/// other than `auth`, `data` and `resource`. A null check on `resource.map` or
/// `resource.key` is definitive (an absent key is null); one on any other
/// `resource` reference is unknown.
///
/// A malformed node ([`malformed`]) is unknown too, and so is a leaf whose
/// `value_ref` names a pattern that does not compile, whatever the record holds
/// and also without one: were it false, `Not` would open access. That pattern can
/// be a client's, so it has the limits of one: too large, or matched against a text
/// too long for it, the leaf is unknown as well.
///
/// `ctx.data` is `Nil` exactly where the operation does not show its record: a
/// read, which is decided for a whole map, or the value of an OR-Map add. A leaf
/// or a null check on a record field ([`names_record_field`]) is unknown there. A
/// record without fields is an empty map.
#[must_use]
pub fn evaluate_policy_condition_on(
    predicate: &PredicateNode,
    ctx: &EvalContext,
    unknown: bool,
    resource: &rmpv::Value,
) -> bool {
    evaluate_scoped(
        predicate,
        ctx,
        Some(PolicyScope {
            unknown,
            resource: Some(resource),
        }),
        QueryScope::default(),
    )
}

/// Policy scope: the value an unknown leaf takes at this depth, and the
/// evaluated resource. Query scope carries none, so it cannot see a resource.
#[derive(Clone, Copy)]
struct PolicyScope<'a> {
    unknown: bool,
    resource: Option<&'a rmpv::Value>,
}

/// What a client's predicate is evaluated with. The default is a policy's, which
/// has none of it.
#[derive(Clone, Copy, Default)]
struct QueryScope<'a> {
    /// The record's key, in a query that knows it.
    key: Option<&'a str>,
    /// The value a pattern leaf that was not matched takes at this depth, so that
    /// the record is left out, also under `not`.
    unknown: bool,
    matching: Option<&'a Matching<'a>>,
}

/// The matching of one record against the patterns of one predicate.
struct Matching<'a> {
    find: FindPattern<'a>,
    /// Compiled size times length of the text, over the leaves matched so far.
    spent: Cell<u64>,
}

/// Gives the compiled form of a pattern, or `None` where it has none.
type FindPattern<'a> = &'a dyn Fn(Pattern) -> Option<Arc<ClientPattern>>;

fn evaluate_scoped(
    predicate: &PredicateNode,
    ctx: &EvalContext,
    scope: Option<PolicyScope>,
    query: QueryScope,
) -> bool {
    // Before the record is read: a writer could leave the field out, and a read
    // has no record.
    if let Some(scope) = scope {
        if malformed(predicate, |pattern| PATTERNS.get(pattern)).is_some()
            || ctx.data.is_nil() && names_record_field(predicate)
        {
            return scope.unknown;
        }
    }

    match predicate.op {
        // L2 combinators
        PredicateOp::And => {
            let children = predicate.children.as_deref().unwrap_or(&[]);
            children
                .iter()
                .all(|child| evaluate_scoped(child, ctx, scope, query))
        }
        PredicateOp::Or => {
            let children = predicate.children.as_deref().unwrap_or(&[]);
            children
                .iter()
                .any(|child| evaluate_scoped(child, ctx, scope, query))
        }
        PredicateOp::Not => {
            let children = predicate.children.as_deref().unwrap_or(&[]);
            if children.is_empty() {
                // Vacuously true if no children
                true
            } else {
                // The negation flips which outcome counts as safe, so an
                // unknown child must take the opposite value for `Not` to
                // return the caller's `unknown`.
                let flipped = scope.map(|s| PolicyScope {
                    unknown: !s.unknown,
                    ..s
                });
                let query = QueryScope {
                    unknown: !query.unknown,
                    ..query
                };
                !evaluate_scoped(&children[0], ctx, flipped, query)
            }
        }
        // Null-check operators (don't require a value field)
        PredicateOp::IsNull | PredicateOp::IsNotNull => {
            evaluate_null_check(predicate, ctx, scope, query.key)
        }
        // L1 leaf operators (require attribute + value)
        _ => evaluate_leaf(predicate, ctx, scope, query),
    }
}

/// Evaluates `where` against a record: each entry as the `Eq` leaf of its name
/// and value, a path included, and all of them must hold (`TG-PRED-001`). A null
/// value matches nothing: the client sends one for a value its caller does not
/// have. With no entry every record matches.
#[must_use]
pub fn evaluate_where<S: BuildHasher>(
    where_clause: &HashMap<String, rmpv::Value, S>,
    data: &rmpv::Value,
) -> bool {
    where_holds(where_clause, data, None)
}

fn where_holds<S: BuildHasher>(
    where_clause: &HashMap<String, rmpv::Value, S>,
    data: &rmpv::Value,
    key: Option<&str>,
) -> bool {
    where_clause.iter().all(|(name, expected)| {
        record_field(data, key, name).is_some_and(|actual| query_equal(&actual, expected))
    })
}

/// Whether a record matches both the query's `where` and its predicate, where it
/// has them. With the record's `key` given, `_key` names it (`TG-PRED-001`). For
/// live queries: the patterns come from [`LIVE_PATTERNS`].
pub(crate) fn matches_query(query: &Query, key: Option<&str>, data: &rmpv::Value) -> bool {
    let (entries, predicate) = (query.r#where.as_ref(), query.predicate.as_ref());
    entries.is_none_or(|entries| where_holds(entries, data, key))
        && predicate.is_none_or(|predicate| {
            let ctx = EvalContext::data_only(data);
            evaluate_query(predicate, &ctx, key, &|pattern| LIVE_PATTERNS.get(pattern))
        })
}

/// Evaluates a complete `Query` against a set of key-value entries.
///
/// Returns filtered, sorted, limited results. `_key` is a field of the record
/// here. No query a client sends is answered through this.
#[must_use]
pub fn execute_query(entries: Vec<(String, rmpv::Value)>, query: &Query) -> Vec<QueryResultEntry> {
    // 1. Filter
    let predicate = query.predicate.as_ref();
    let patterns = predicate
        .and_then(QueryPatterns::compile_now)
        .unwrap_or_default();
    let filtered: Vec<(String, rmpv::Value)> = entries
        .into_iter()
        .filter(|(_, data)| {
            (query.r#where.as_ref()).is_none_or(|entries| where_holds(entries, data, None))
                && predicate.is_none_or(|predicate| patterns.matches(predicate, None, data))
        })
        .collect();

    // 2. Sort
    let mut sorted = filtered;
    if let Some(sort_fields) = &query.sort {
        // Apply first sort field only — this function is the tests-only fallback path;
        // the production DAG engine (ClusterQueryCoordinator) handles full multi-field
        // sort via SortProcessor.
        if let Some(SortField { field, direction }) = sort_fields.first() {
            let field = field.clone();
            let desc = *direction == SortDirection::Desc;
            sorted.sort_by(|(_, a), (_, b)| {
                let va = a.as_map().and_then(|m| find_field_in_map(m, &field));
                let vb = b.as_map().and_then(|m| find_field_in_map(m, &field));
                let ord = compare_rmpv_values(va, vb);
                if desc {
                    ord.reverse()
                } else {
                    ord
                }
            });
        }
    }

    // 3. Limit
    let limited = if let Some(limit) = query.limit {
        sorted.into_iter().take(limit as usize).collect()
    } else {
        sorted
    };

    // 4. Convert to `QueryResultEntry`
    limited
        .into_iter()
        .map(|(key, value)| QueryResultEntry { key, value })
        .collect()
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Evaluates a leaf predicate (Eq, Neq, Gt, Gte, Lt, Lte, Like, Regex, In, Between).
///
/// Attribute lookup uses dot-path traversal to support nested fields (e.g., `"address.city"`).
/// Comparison value is resolved from `value_ref` (if set) or `value` field. In query scope a
/// `value_ref` that cannot be resolved (unknown namespace or missing field) makes the
/// predicate `false`.
///
/// In policy scope (`scope` is `Some`) an `auth` attribute reads the
/// principal and a `resource.map` / `resource.key` reference reads the
/// resource; a reference that is unknown there (see
/// `evaluate_policy_condition_on`) yields the scope's unknown value before the
/// record side is read.
fn evaluate_leaf(
    predicate: &PredicateNode,
    ctx: &EvalContext,
    scope: Option<PolicyScope>,
    query: QueryScope,
) -> bool {
    if let Some(scope) = scope {
        let unresolved = |path: &str| {
            is_auth_ref(path) && resolve_auth(ctx, path).is_none()
                || resource_field(path)
                    .is_some_and(|field| resolve_resource(scope.resource, field).is_none())
        };
        if predicate.attribute.as_deref().is_some_and(unresolved)
            || predicate
                .value_ref
                .as_deref()
                .is_some_and(|r| unresolved(r) || !is_policy_namespace(r))
        {
            return scope.unknown;
        }
    }

    // The comparison value: value_ref takes precedence over value.
    let expected = if let Some(ref_str) = &predicate.value_ref {
        let resolved = match (scope, resource_field(ref_str)) {
            (Some(scope), Some(field)) => resolve_resource(scope.resource, field),
            _ => resolve_value_ref(ref_str, ctx),
        };
        let Some(resolved) = resolved else {
            return false;
        };
        resolved
    } else {
        match &predicate.value {
            // A null off the wire is no value, as an absent one is. The leaf does
            // not rely on the decoder for it: `!equal` would match every row.
            Some(val) if scope.is_some() || !val.is_nil() => val,
            _ => return false,
        }
    };

    // A policy compiles every pattern, and before the attribute is read.
    let mut policy_pattern = None;
    if let Some(scope) = scope {
        if let Some(source) = pattern_source(&predicate.op, expected) {
            let named = predicate.value_ref.is_some();
            let Some(pattern) = PolicyPattern::compile(&source, named) else {
                return scope.unknown;
            };
            policy_pattern = Some((scope, pattern));
        }
    }

    let Some(attribute) = &predicate.attribute else {
        return false;
    };

    let resolved = if let (Some(scope), Some(field)) = (scope, resource_field(attribute)) {
        resolve_resource(scope.resource, field).map(Cow::Borrowed)
    } else if scope.is_some() && is_auth_ref(attribute) {
        resolve_auth(ctx, attribute).map(Cow::Borrowed)
    } else {
        record_field(ctx.data, query.key, attribute)
    };
    let Some(actual) = resolved.as_deref() else {
        return false;
    };

    // SQL 3-valued logic: a comparison against NULL is UNKNOWN, so the row is
    // excluded. A present-but-null field is therefore treated identically to an
    // absent field (which already returned `false` above) — `field = x`,
    // `field != x`, and every ordered / pattern / membership comparison below
    // excludes both null and missing rows. `IS NULL` / `IS NOT NULL` are the
    // only operators that match null/absent fields; they bypass this path via
    // `evaluate_null_check`.
    if actual.is_nil() {
        return false;
    }

    if let Some((scope, pattern)) = policy_pattern {
        return (actual.as_str())
            .is_some_and(|text| pattern.is_match(text).unwrap_or(scope.unknown));
    }

    // By content in a policy too: a client chooses the order of the names in an
    // object, and the store sorts them. A null keeps the answer it had there.
    let equal: Equal = if scope.is_some() {
        same_content
    } else {
        query_equal
    };

    match predicate.op {
        PredicateOp::Eq => equal(actual, expected),
        PredicateOp::Neq => !equal(actual, expected),
        PredicateOp::Gt => compare_ordered(actual, expected) == Some(std::cmp::Ordering::Greater),
        PredicateOp::Gte => matches!(
            compare_ordered(actual, expected),
            Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
        ),
        PredicateOp::Lt => compare_ordered(actual, expected) == Some(std::cmp::Ordering::Less),
        PredicateOp::Lte => matches!(
            compare_ordered(actual, expected),
            Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
        ),
        PredicateOp::Like | PredicateOp::Regex => {
            let like = predicate.op == PredicateOp::Like;
            evaluate_pattern(actual, expected, like, query)
        }
        PredicateOp::In => evaluate_in(actual, expected, equal),
        PredicateOp::Between => evaluate_between(actual, expected),
        PredicateOp::ContainsAll => evaluate_contains_all(actual, expected, equal),
        PredicateOp::ContainsAny => evaluate_contains_any(actual, expected, equal),
        PredicateOp::StartsWith => evaluate_starts_with(actual, expected),
        PredicateOp::EndsWith => evaluate_ends_with(actual, expected),
        _ => false,
    }
}

/// Evaluates `IsNull` / `IsNotNull` operators (field presence check, no `value` required).
///
/// Attribute lookup uses dot-path traversal to support nested fields (e.g., `"address.city"`).
/// In policy scope the `auth` namespace is resolved against `ctx.auth`: bare `"auth"` checks
/// whether auth context itself is absent; `"auth.X"` checks whether a field in the auth map is
/// absent. In a query both are fields of the record, as in every other leaf.
/// In policy scope `resource.map` / `resource.key` are checked in the resource (an absent
/// key is null), and any other `resource` reference is unknown.
fn evaluate_null_check(
    predicate: &PredicateNode,
    ctx: &EvalContext,
    scope: Option<PolicyScope>,
    key: Option<&str>,
) -> bool {
    let Some(attribute) = &predicate.attribute else {
        return false;
    };

    if let (Some(scope), Some(field)) = (scope, resource_field(attribute)) {
        if field == ResourceField::Other {
            return scope.unknown;
        }
        let value = resolve_resource(scope.resource, field);
        let is_null = value.is_none_or(rmpv::Value::is_nil);
        return match predicate.op {
            PredicateOp::IsNull => is_null,
            PredicateOp::IsNotNull => !is_null,
            _ => false,
        };
    }

    // `resolve_auth` is `None` without a principal, so every field of it is null.
    let field = if scope.is_some() && is_auth_ref(attribute) {
        resolve_auth(ctx, attribute).map(Cow::Borrowed)
    } else {
        record_field(ctx.data, key, attribute)
    };
    let is_null = field.is_none_or(|value| value.is_nil());

    match predicate.op {
        PredicateOp::IsNull => is_null,
        PredicateOp::IsNotNull => !is_null,
        _ => false,
    }
}

/// Evaluates a `like` or `regex` leaf of a client's predicate.
///
/// `like` knows the wildcards `%` (any sequence) and `_` (one character) and no
/// case, as the client does; `regex` is case-sensitive unless it holds `(?i)`. A
/// `regex` that only stands for a text is searched as that text (see
/// [`literal_text`]).
///
/// A match cannot be interrupted, and its time grows with the compiled size times
/// the length of the text. So a leaf that would take the record's sum above
/// [`MAX_RECORD_COST`] is not matched but unknown, and so is one whose pattern has
/// no compiled form (`TG-PRED-001`).
fn evaluate_pattern(
    actual: &rmpv::Value,
    pattern: &rmpv::Value,
    like: bool,
    query: QueryScope,
) -> bool {
    let (Some(text), Some(pattern), Some(matching)) =
        (actual.as_str(), pattern.as_str(), query.matching)
    else {
        return false;
    };
    let affordable = |size: usize| {
        let spent = matching.spent.get().saturating_add(cost(size, text));
        let fits = spent <= MAX_RECORD_COST;
        if fits {
            matching.spent.set(spent);
        }
        fits
    };

    let pattern = Pattern {
        like,
        text: pattern,
    };
    if let Some(literal) = pattern.literal() {
        return if affordable(LITERAL_SIZE) {
            text.contains(&literal)
        } else {
            query.unknown
        };
    }
    match (matching.find)(pattern) {
        Some(compiled) if affordable(compiled.size) => compiled.is_match(text),
        _ => query.unknown,
    }
}

/// What matching a pattern of a compiled `size` against `text` counts as.
fn cost(size: usize, text: &str) -> u64 {
    (size as u64).saturating_mul(text.len() as u64)
}

/// The regular expression of a LIKE pattern.
fn like_source(pattern: &str) -> String {
    // Escape all regex metacharacters in the raw pattern, then convert
    // SQL wildcards: '%' -> '.*', '_' -> '.'
    let escaped = regex::escape(pattern);
    let regex_str = escaped.replace('%', ".*").replace('_', ".");
    format!("^(?i){regex_str}$")
}

/// The signs a pattern gives a meaning to, which the client's `contains`
/// escapes in the text it looks for.
const PATTERN_SIGNS: &str = r"\^$.*+?()[]{}|";

/// The text `pattern` stands for when it is exactly the escaped form of one:
/// every sign of [`PATTERN_SIGNS`] has its own `\`, and every `\` stands before
/// one of them. `None` for any other pattern.
///
/// A client sends the text a user looks for this way. Compiled, a long one is
/// slow for every row, and above the size limit it would match nothing.
fn literal_text(pattern: &str) -> Option<String> {
    let mut text = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(mut c) = chars.next() {
        if c == '\\' {
            c = chars.next().filter(|sign| PATTERN_SIGNS.contains(*sign))?;
        } else if PATTERN_SIGNS.contains(c) {
            return None;
        }
        text.push(c);
    }
    Some(text)
}

/// How long a scan works before it lets other tasks run (`TG-SRCH-003`): it ends
/// its turn at the next record.
pub(crate) const TURN: Duration = Duration::from_millis(10);

/// What the patterns of one predicate of a client may need compiled, in equal
/// shares.
const MAX_PATTERN_BYTES: usize = 2 * 1024 * 1024;

/// How many different patterns of one predicate of a client may need compiling.
/// Each keeps memory for matching beside its compiled size, and the store of the
/// live queries has to hold all of one predicate at the same time.
const MAX_PATTERNS: usize = 32;

/// How long the text of a pattern may be that is compiled. Its size is only known
/// once it is read, and reading takes up to some 15 KiB for each byte of it.
const MAX_PATTERN_TEXT: usize = 8 * 1024;

/// What a match may keep, in each direction, of the automaton it builds as it goes:
/// four times what the pattern needs at the start, between these two, and beside that
/// the [`Shape::room`] of its branches. An ordinary pattern stays below that, so it never builds a
/// part twice.
const MATCH_CACHE_BYTES: std::ops::RangeInclusive<usize> = 32 * 1024..=256 * 1024;

/// The most one cache may take; a pattern that may need more is refused. Every match
/// under way can add one to what the budgets hold.
const MAX_CACHE: usize = 2 * 1024 * 1024;

/// The most one pattern may take compiled, on the heap. The matcher builds an automaton
/// for the words a pattern stands for outside its own limit, and a short pattern can
/// stand for many long words.
const MAX_COMPILED: usize = 4 * 1024 * 1024;

/// The most the patterns of one predicate may take compiled together, so that one scan
/// stays below 32 MiB with its caches ([`MAX_SCAN_CACHES`]).
pub(crate) const MAX_PREDICATE_COMPILED: usize = 8 * 1024 * 1024;

/// What the caches of the patterns of one scan may take.
const MAX_SCAN_CACHES: usize = 20 * 1024 * 1024;

/// Compiled size times length of the text, in bytes, that one record may cost one
/// predicate; about 0.3 s for the costliest pattern.
const MAX_RECORD_COST: u64 = 4 * 1024 * 1024 * 1024;

/// What a literal pattern counts as in that sum: a search reads the whole text
/// too, and one frame can hold tens of thousands.
const LITERAL_SIZE: usize = 16;

/// The sizes a compiled pattern is measured in: its size is the least of them its
/// automaton can be built under. It has the same one whatever limit it was compiled
/// with, so the first answer and the updates of a query agree on it.
const PATTERN_SIZES: [usize; 36] = {
    let mut sizes = [1024; 36];
    let mut at = 1;
    while at < sizes.len() {
        sizes[at] = sizes[at - 1] + sizes[at - 1] / 4;
        at += 1;
    }
    sizes
};
const _: () = assert!(PATTERN_SIZES[35] >= MAX_PATTERN_BYTES);

/// The pattern of a `like` or `regex` leaf of a client's predicate.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Pattern<'a> {
    like: bool,
    text: &'a str,
}

/// The memory the matching of some patterns may take together. A cache does not tell
/// what it holds, because it keeps the room of what it has dropped, so each is counted
/// with the most it can come to.
pub(crate) struct CacheBudget {
    max: usize,
    kept: AtomicUsize,
    /// One had no room, so it is time to drop those that wait.
    full: AtomicBool,
}

impl Default for CacheBudget {
    fn default() -> Self {
        Self::of(MAX_SCAN_CACHES)
    }
}

impl CacheBudget {
    fn of(max: usize) -> Self {
        Self {
            max,
            kept: AtomicUsize::new(0),
            full: AtomicBool::new(false),
        }
    }

    fn take(&self, bytes: usize) -> bool {
        let fits = self.kept.fetch_add(bytes, Ordering::Relaxed) + bytes <= self.max;
        if !fits {
            self.give_back(bytes);
            self.full.store(true, Ordering::Relaxed);
        }
        fits
    }

    fn give_back(&self, bytes: usize) {
        self.kept.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// Whether one had no room since this was asked.
    fn was_full(&self) -> bool {
        self.full.load(Ordering::Relaxed) && self.full.swap(false, Ordering::Relaxed)
    }
}

/// A compiled pattern of a client. Its matching needs a cache, which `regex::Regex`
/// would keep for every thread that ever matched, without telling how many. So these
/// are held here, where they can be counted and dropped.
pub(crate) struct ClientPattern {
    regex: meta::Regex,
    /// What a match of it costs for each byte of a text, in bytes compiled.
    size: usize,
    /// The most one cache takes.
    cache: usize,
    /// The caches no match is using. Boxed, because moving one twice for each match
    /// takes longer than many a match.
    #[allow(clippy::vec_box)]
    spare: Mutex<Vec<Box<meta::Cache>>>,
    budget: Arc<CacheBudget>,
}

impl Pattern<'_> {
    /// The text it is searched as, in place of being compiled.
    fn literal(self) -> Option<String> {
        (!self.like).then(|| literal_text(self.text)).flatten()
    }

    /// `None` when it does not compile or needs more than `limit` bytes.
    pub(crate) fn compile(self, limit: usize, budget: &Arc<CacheBudget>) -> Option<ClientPattern> {
        #[cfg(test)]
        {
            *(CLIENT_COMPILATIONS.entry(self.text.to_string())).or_default() += 1;
        }
        let source = if self.like {
            Cow::Owned(like_source(self.text))
        } else {
            Cow::Borrowed(self.text)
        };
        ClientPattern::compile(&source, limit, budget)
    }
}

impl ClientPattern {
    /// `None` when `source` is too long, does not compile or needs more than `limit`
    /// bytes. It means what it means to `regex::Regex`, which is a cover of the same
    /// matcher with these settings.
    fn compile(source: &str, limit: usize, budget: &Arc<CacheBudget>) -> Option<Self> {
        if source.len() > MAX_PATTERN_TEXT {
            return None;
        }
        #[cfg(test)]
        COMPILATIONS.set(COMPILATIONS.get() + 1);
        let syntax = syntax::Config::new().unicode(true).utf8(true);

        // The matcher does not tell the size and the shape of the automata inside it, so
        // they are built here too. A build ends where it passes its limit.
        let parsed = syntax::parse_with(source, &syntax).ok()?;
        let automaton = |size: usize, reverse: bool| {
            let captures = if reverse {
                WhichCaptures::None
            } else {
                WhichCaptures::Implicit
            };
            let config = thompson::Config::new()
                .nfa_size_limit(Some(size))
                .reverse(reverse)
                .which_captures(captures);
            let mut compiler = thompson::Compiler::new();
            compiler.configure(config).build_from_hir(&parsed).ok()
        };
        let reverse = Shape::of(&automaton(limit, true)?);
        let below = PATTERN_SIZES.partition_point(|size| *size < limit);
        let at = PATTERN_SIZES[..below].partition_point(|size| automaton(*size, false).is_none());
        let size = PATTERN_SIZES[at];
        let shape = Shape::of(&automaton(size, false)?);
        let both = shape.or(reverse);

        let (least, most) = MATCH_CACHE_BYTES.into_inner();
        let lazy = both.stays() <= most;
        // Two directions with their tables, and what the slow matcher keeps for each
        // state and for each branch that waits, in a stack that doubles as it grows
        // (`count_alloc_the_charge_covers_a_cache`).
        let charge = |keeps: usize| {
            let lazily = if lazy { 2 * (keeps + both.room()) } else { 0 };
            lazily + 32 * 1024 + 64 * shape.states + 32 * shape.waiting
        };
        // Judged before the first match, that on "a" below included.
        if charge(most) > MAX_CACHE {
            return None;
        }

        let build = |keeps: usize| {
            let config = meta::Config::new()
                .match_kind(MatchKind::LeftmostFirst)
                .utf8_empty(true)
                .nfa_size_limit(Some(limit))
                // Nobody asks for the groups, and the slowest matcher would keep them
                // for each state. Without the implicit one it finds nothing.
                .which_captures(WhichCaptures::Implicit)
                // Its stack grows with the states times the text, and it does not tell.
                .backtrack(false)
                .hybrid(lazy)
                .hybrid_cache_capacity(keeps + both.room());
            let builder = meta::Builder::new()
                .configure(config)
                .syntax(syntax)
                .build(source);
            builder.ok()
        };
        let mut regex = build(most)?;
        if compiled_bytes(&regex) > MAX_COMPILED {
            return None;
        }
        let mut keeps = most;
        if lazy {
            let mut first = regex.create_cache();
            regex.search_half_with(&mut first, &Input::new("a").earliest(true));
            keeps = (4 * first.memory_usage()).clamp(least, most);
            if keeps < most {
                regex = build(keeps)?;
            }
        }
        let cache = charge(keeps);
        Some(Self {
            regex,
            size,
            cache,
            spare: Mutex::default(),
            budget: Arc::clone(budget),
        })
    }

    /// Holds no lock while it matches. A match that panics loses its cache.
    fn is_match(&self, text: &str) -> bool {
        let spare = self.spare.lock().pop();
        let mut lent = Lent {
            // One more than the budget has room for goes with this match.
            counted: spare.is_some() || self.budget.take(self.cache),
            cache: Some(spare.unwrap_or_else(|| Box::new(self.regex.create_cache()))),
            of: self,
        };
        #[cfg(test)]
        assert!(text != PANICKING_TEXT, "injected");
        let input = Input::new(text).earliest(true);
        let found = (lent.cache.as_mut())
            .and_then(|cache| self.regex.search_half_with(cache, &input))
            .is_some();
        if lent.counted {
            self.spare.lock().extend(lent.cache.take());
        }
        found
    }

    fn drop_caches(&self) {
        let spare = std::mem::take(&mut *self.spare.lock());
        let bytes = spare.len() * self.cache;
        drop(spare);
        self.budget.give_back(bytes);
    }

    /// The most it takes compiled, on the heap: the matcher's own figure leaves out what
    /// it does not fill.
    pub(crate) fn bytes(&self) -> usize {
        compiled_bytes(&self.regex)
    }
}

fn compiled_bytes(regex: &meta::Regex) -> usize {
    regex.memory_usage() * 5 / 4 + 8 * 1024
}

/// What of an automaton decides how much its matching keeps.
#[derive(Clone, Copy)]
struct Shape {
    states: usize,
    /// The most branches that can wait on the stack of a match: all but the first of
    /// each state that has several.
    waiting: usize,
}

impl Shape {
    fn of(automaton: &thompson::NFA) -> Self {
        let waiting = automaton.states().iter().map(|state| match state {
            thompson::State::Union { alternates } => alternates.len().saturating_sub(1),
            thompson::State::BinaryUnion { .. } => 1,
            _ => 0,
        });
        Self {
            states: automaton.states().len(),
            waiting: waiting.sum(),
        }
    }

    /// The larger of each.
    fn or(self, other: Self) -> Self {
        Self {
            states: self.states.max(other.states),
            waiting: self.waiting.max(other.waiting),
        }
    }

    /// What a cache of the lazy automaton must always have room for, but for the
    /// [`room`](Self::room) of the branches: about 24 bytes a state. A pattern for which
    /// that is more than a cache may take is matched without it (`TG-PRED-001`).
    fn stays(self) -> usize {
        24 * self.states + 8 * 1024
    }

    /// What a cache needs beside that for the branches of a pattern.
    fn room(self) -> usize {
        8 * self.waiting
    }
}

impl Drop for ClientPattern {
    fn drop(&mut self) {
        self.drop_caches();
    }
}

/// A cache while one match uses it. Dropped with it, the cache is not counted any
/// more.
struct Lent<'a> {
    counted: bool,
    cache: Option<Box<meta::Cache>>,
    of: &'a ClientPattern,
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        if self.counted && self.cache.is_some() {
            self.of.budget.give_back(self.of.cache);
        }
    }
}

/// The patterns of a client's predicate that need compiling, each once and in no
/// particular order, and the bytes each may take. Compiles none: that is for the
/// caller, one at a time.
///
/// `None` when they are more than [`MAX_PATTERNS`], or when a leaf takes its pattern
/// from the record (`valueRef`), which would be compiled for each record.
pub(crate) fn patterns_of(predicate: &PredicateNode) -> Option<(Vec<Pattern<'_>>, usize)> {
    let mut seen = HashSet::new();
    let mut patterns = Vec::new();
    let mut nodes = vec![predicate];
    while let Some(node) = nodes.pop() {
        if matches!(node.op, PredicateOp::Regex | PredicateOp::Like) {
            if node.value_ref.is_some() {
                return None;
            }
            if let Some(text) = node.value.as_ref().and_then(rmpv::Value::as_str) {
                let like = node.op == PredicateOp::Like;
                let pattern = Pattern { like, text };
                if seen.insert(pattern) && pattern.literal().is_none() {
                    if patterns.len() == MAX_PATTERNS {
                        return None;
                    }
                    patterns.push(pattern);
                }
            }
        }
        nodes.extend(node.children.iter().flatten());
    }
    let share = MAX_PATTERN_BYTES / patterns.len().max(1);
    Some((patterns, share))
}

/// Values by pattern: those of `regex`, then those of `like`.
type ByPattern<T> = [HashMap<String, T>; 2];

/// The compiled patterns of one predicate of a client, for as long as one query,
/// search or pass needs them. A subscription keeps none, because a client may hold
/// any number of those (`TG-PRED-001`).
#[derive(Default)]
pub(crate) struct QueryPatterns {
    compiled: ByPattern<Arc<ClientPattern>>,
    budget: Arc<CacheBudget>,
}

impl QueryPatterns {
    /// Compiles the patterns of `predicate`; `None` when they are refused. Lets other
    /// tasks run after each.
    pub(crate) async fn compile(predicate: &PredicateNode) -> Option<Self> {
        Self::compile_with(predicate, &Arc::default()).await
    }

    /// As [`compile`](Self::compile); their caches share `budget` with those of the
    /// other predicates of one scan.
    pub(crate) async fn compile_with(
        predicate: &PredicateNode,
        budget: &Arc<CacheBudget>,
    ) -> Option<Self> {
        let mut patterns = Self {
            budget: Arc::clone(budget),
            ..Self::default()
        };
        let (sources, share) = patterns_of(predicate)?;
        for source in sources {
            patterns.add(source, share)?;
            tokio::task::yield_now().await;
        }
        Some(patterns)
    }

    /// As [`compile`](Self::compile), where nothing can wait.
    pub(crate) fn compile_now(predicate: &PredicateNode) -> Option<Self> {
        let mut patterns = Self::default();
        let (sources, share) = patterns_of(predicate)?;
        for source in sources {
            patterns.add(source, share)?;
        }
        Some(patterns)
    }

    fn add(&mut self, pattern: Pattern, share: usize) -> Option<()> {
        let compiled = Arc::new(pattern.compile(share, &self.budget)?);
        self.compiled[usize::from(pattern.like)].insert(pattern.text.to_string(), compiled);
        // The automata of the words in a pattern are not held to its share.
        (self.bytes() <= MAX_PREDICATE_COMPILED).then_some(())
    }

    /// What they take compiled, on the heap.
    pub(crate) fn bytes(&self) -> usize {
        let held = self.compiled.iter().flat_map(HashMap::values);
        held.map(|pattern| pattern.bytes()).sum()
    }

    /// Whether a match of the scan had no room for its cache since this was asked.
    pub(crate) fn lack_room(&self) -> bool {
        self.budget.was_full()
    }

    #[cfg(test)]
    pub(crate) fn keep_some(&self) -> bool {
        let mut held = self.compiled.iter().flat_map(HashMap::values);
        held.any(|pattern| !pattern.spare.lock().is_empty())
    }

    pub(crate) fn drop_caches(&self) {
        for pattern in self.compiled.iter().flat_map(HashMap::values) {
            pattern.drop_caches();
        }
    }

    fn get(&self, pattern: Pattern) -> Option<Arc<ClientPattern>> {
        let held = self.compiled[usize::from(pattern.like)].get(pattern.text)?;
        Some(Arc::clone(held))
    }

    /// Whether a record matches `predicate`, whose patterns these are. With the
    /// record's `key` given, `_key` names it.
    pub(crate) fn matches(
        &self,
        predicate: &PredicateNode,
        key: Option<&str>,
        data: &rmpv::Value,
    ) -> bool {
        let ctx = EvalContext::data_only(data);
        evaluate_query(predicate, &ctx, key, &|pattern| self.get(pattern))
    }
}

/// The compiled patterns of the live queries, shared by all of them and bounded by
/// their size. Apart from the store of the policies, which a client must not fill.
struct LivePatterns {
    held: Mutex<HeldPatterns>,
    budget: Arc<CacheBudget>,
}

impl Default for LivePatterns {
    fn default() -> Self {
        Self {
            held: Mutex::default(),
            budget: Arc::new(CacheBudget::of(Self::MAX_CACHES)),
        }
    }
}

static LIVE_PATTERNS: LazyLock<LivePatterns> = LazyLock::new(LivePatterns::default);

#[derive(Default)]
struct HeldPatterns {
    by_pattern: ByPattern<HeldPattern>,
    /// The charges of all of them.
    charged: usize,
    /// Counts the uses.
    clock: u64,
}

struct HeldPattern {
    compiled: Arc<ClientPattern>,
    charge: usize,
    /// The clock at its last use.
    used: u64,
}

impl LivePatterns {
    const MAX_BYTES: usize = 40 * 1024 * 1024;

    /// The least a pattern is charged; a short one takes 6 KiB on the heap.
    const MIN_CHARGE: usize = 16 * 1024;

    /// What all caches that are kept may take. When one has no room, those that wait
    /// are dropped.
    const MAX_CACHES: usize = 56 * 1024 * 1024;

    /// Compiles outside the lock, so two threads may compile one pattern at the
    /// same moment.
    fn get(&self, pattern: Pattern) -> Option<Arc<ClientPattern>> {
        let kind = usize::from(pattern.like);
        {
            let mut store = self.held.lock();
            if self.budget.was_full() {
                for held in store.by_pattern.iter().flat_map(HashMap::values) {
                    held.compiled.drop_caches();
                }
            }
            store.clock += 1;
            let clock = store.clock;
            if let Some(held) = store.by_pattern[kind].get_mut(pattern.text) {
                held.used = clock;
                return Some(Arc::clone(&held.compiled));
            }
        }
        let compiled = Arc::new(pattern.compile(MAX_PATTERN_BYTES, &self.budget)?);
        // The text can be long where little is compiled of it, as with the comments of
        // `(?x)`.
        let charge = (compiled.bytes() + pattern.text.len()).max(Self::MIN_CHARGE);
        let mut store = self.held.lock();
        let store = &mut *store;
        let held = HeldPattern {
            compiled: Arc::clone(&compiled),
            charge,
            used: store.clock,
        };
        store.charged += charge;
        if let Some(other) = store.by_pattern[kind].insert(pattern.text.to_string(), held) {
            store.charged -= other.charge;
        }
        while store.charged > Self::MAX_BYTES {
            let oldest = (store.by_pattern.iter().enumerate())
                .flat_map(|(kind, held)| held.iter().map(move |(text, held)| (held, kind, text)))
                .min_by_key(|(held, ..)| held.used)
                .map(|(_, kind, text)| (kind, text.clone()));
            let Some(gone) = oldest.and_then(|(kind, text)| store.by_pattern[kind].remove(&text))
            else {
                break;
            };
            store.charged -= gone.charge;
        }
        Some(compiled)
    }
}

/// The pattern of a leaf of a policy: written in it by an administrator, or named by a
/// reference, so that a client may have written it.
enum PolicyPattern {
    Own(Compiled),
    Named(ClientPattern),
}

impl PolicyPattern {
    /// `None` when it is refused. One that is `named` is not kept, and it has the
    /// limits of a client's.
    fn compile(source: &str, named: bool) -> Option<Self> {
        if named {
            ClientPattern::compile(source, MAX_PATTERN_BYTES, &Arc::default()).map(Self::Named)
        } else {
            Some(PATTERNS.get(source))
                .filter(|own| own.is_ok())
                .map(Self::Own)
        }
    }

    /// `None` when it is not matched, because the text is too long for a client's. How
    /// long one may be matched that the policy itself holds is the administrator's to
    /// choose.
    fn is_match(&self, text: &str) -> Option<bool> {
        match self {
            Self::Own(own) => Some(own.as_ref().as_ref().is_ok_and(|own| own.is_match(text))),
            Self::Named(named) if cost(named.size, text) > MAX_RECORD_COST => None,
            Self::Named(named) => Some(named.is_match(text)),
        }
    }
}

/// A compiled pattern of a policy, or why it does not compile. Shared, because a
/// cloned `Regex` begins with an empty pool, and its next match is slow.
type Compiled = Arc<Result<Regex, String>>;

/// The regular expression a pattern leaf stands for; `None` for any other
/// operator and for a value that is not a text.
fn pattern_source<'a>(op: &PredicateOp, value: &'a rmpv::Value) -> Option<Cow<'a, str>> {
    match op {
        PredicateOp::Regex => value.as_str().map(Cow::Borrowed),
        PredicateOp::Like => value.as_str().map(|text| Cow::Owned(like_source(text))),
        _ => None,
    }
}

pub(crate) fn compile_pattern(source: &str) -> Compiled {
    #[cfg(test)]
    COMPILATIONS.set(COMPILATIONS.get() + 1);
    // The cache is never smaller than the limit of the compiled size, so it has room for
    // what a match holds (`TG-PRED-001`). These are the crate's own two limits.
    let build = |bytes: usize| {
        RegexBuilder::new(source)
            .size_limit(bytes)
            .dfa_size_limit(bytes)
            .build()
    };
    let compiled = build(2 * 1024 * 1024).or_else(|_| build(10 * 1024 * 1024));
    Arc::new(compiled.map_err(|error| {
        // The lines before the last repeat the pattern.
        let text = error.to_string();
        text.lines().last().unwrap_or_default().to_string()
    }))
}

/// The literal patterns of the policies that were decided, each compiled once:
/// a push asks for the same one per entry, and one can take milliseconds. Only
/// an administrator fills it, at the worst with [`Self::MAX`] times the 10 MiB
/// the `regex` crate allows one pattern.
#[derive(Default)]
struct Patterns(DashMap<String, Compiled>);

static PATTERNS: LazyLock<Patterns> = LazyLock::new(Patterns::default);

impl Patterns {
    const MAX: usize = 256;

    /// Holds no lock while it compiles, so patterns compiled at the same moment
    /// may exceed the bound until the next one is added.
    fn get(&self, source: &str) -> Compiled {
        if let Some(held) = self.0.get(source) {
            return Arc::clone(&held);
        }
        let compiled = compile_pattern(source);
        while self.0.len() >= Self::MAX {
            // A statement of its own: the iterator locks the shard `remove` needs.
            let other = self.0.iter().next().map(|held| held.key().clone());
            let Some(other) = other else { break };
            self.0.remove(&other);
        }
        self.0.insert(source.to_string(), Arc::clone(&compiled));
        compiled
    }
}

/// Why a node of a policy condition is malformed (`TG-AUTHZ-003`), judged from
/// the node alone: it lacks a part, its value has a kind the operator cannot use,
/// or it compares the caller or the resource with a kind they never have
/// ([`wrong_kind`]). `None` for a node that says something, also when nothing can
/// meet it (an empty list, a range upside down). What a `value_ref` finds in the
/// record is not known here, and a `value` beside a `value_ref` is not read.
pub(crate) fn malformed(
    node: &PredicateNode,
    compile: impl Fn(&str) -> Compiled,
) -> Option<String> {
    use PredicateOp as Op;

    let reason = match (&node.op, &node.children, node.attribute.as_deref()) {
        (Op::And | Op::Or, None, _) => "`children` is missing",
        (Op::And | Op::Or, Some(_), _) => return None,
        (Op::Not, Some(children), _) if children.len() == 1 => return None,
        (Op::Not, ..) => "`not` takes exactly one child, in `children`",
        (op, _, None)
            if !matches!(op, Op::IsNull | Op::IsNotNull)
                && node.value.is_none()
                && node.value_ref.is_none() =>
        {
            "a comparison with null; in `conditionExpr` only `== null` and `!= null` exist"
        }
        (_, _, None) => "`attribute` is missing",
        (_, _, Some("")) => "`data` alone names no field; write `data.<field>`",
        (Op::IsNull | Op::IsNotNull, ..) => return None,
        (_, _, Some(attribute)) if node.value_ref.is_some() => return wrong_kind(node, attribute),
        (op, _, Some(attribute)) => match &node.value {
            None => {
                "`value` and `valueRef` are both missing (the names are spelled so); \
                 a test for null is `isNull` or `isNotNull`"
            }
            Some(value) => {
                // Before what the operator needs: `auth.roles > true` is not put
                // right by a number.
                if let Some(reason) = wrong_kind(node, attribute) {
                    return Some(reason);
                }
                if let Some(source) = pattern_source(op, value) {
                    return compile(&source).as_ref().as_ref().err().cloned();
                }
                unusable(op, value)?
            }
        },
    };
    Some(reason.to_string())
}

/// What is known of the kind of a reference before anything is evaluated: the
/// caller and the resource are built by the server, a record is not.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    /// `auth.roles`, always a list of texts.
    Roles,
    /// A field of the caller or the resource, a text wherever it is there.
    Text,
    /// `auth`, the whole caller.
    Caller,
    /// `data`, the whole record.
    Record,
    /// A field of the record.
    RecordField,
    /// Anything else, which is unknown to every caller.
    Other,
}

fn side(reference: &str) -> Side {
    match reference {
        "auth.roles" => Side::Roles,
        "auth.id" | "auth.kind" | "auth.tenant" | "resource.map" | "resource.key" => Side::Text,
        "auth" => Side::Caller,
        // With nothing after the dot it resolves to the whole record too.
        "data" | "data." => Side::Record,
        _ if reference.starts_with("data.") => Side::RecordField,
        _ => Side::Other,
    }
}

/// Why a comparison of the caller or the resource has a kind on its other side
/// that they never meet (`TG-AUTHZ-003`): `auth.roles` never equals a text, nor
/// `auth.id` a number, so the negation would hold for everybody. Only the kind is
/// judged, not whether a value can occur.
fn wrong_kind(node: &PredicateNode, attribute: &str) -> Option<String> {
    use PredicateOp as Op;

    fn is_text(value: &rmpv::Value) -> bool {
        value.as_str().is_some()
    }
    fn are_texts(value: &rmpv::Value) -> bool {
        (value.as_array()).is_some_and(|items| items.iter().all(is_text))
    }

    let op = &node.op;
    let left = side(attribute);
    let reference = node.value_ref.as_deref().map(side);
    if left == Side::Caller || reference == Some(Side::Caller) {
        return Some("`auth` alone is the whole caller; write `auth.<field>`".to_string());
    }
    match (reference, op) {
        (Some(Side::Record), _) => {
            return Some("`data` alone is the whole record; write `data.<field>`".to_string());
        }
        (Some(Side::Roles), Op::In | Op::ContainsAll | Op::ContainsAny) => {}
        (Some(Side::Roles), _) => {
            return Some(
                "`auth.roles` is a list of texts; write `data.<field> in auth.roles`".to_string(),
            );
        }
        (Some(Side::Text), Op::Between) => {
            let name = node.value_ref.as_deref().unwrap_or_default();
            return Some(format!("`{name}` is a text"));
        }
        _ => {}
    }

    // A `value` beside a reference is not read.
    let literal = node.value.as_ref().filter(|_| reference.is_none());
    let text = literal.is_some_and(is_text);
    let items = literal.and_then(rmpv::Value::as_array);
    let texts = literal.is_some_and(are_texts);
    // Of a list to choose from, one item of the right kind is enough.
    let any = |fits: fn(&rmpv::Value) -> bool| {
        items.is_some_and(|items| items.is_empty() || items.iter().any(fits))
    };
    match left {
        // A record can hold a list there: the whole list of roles is then looked
        // for in it, and `[[]]` would admit a caller without any role.
        Side::Roles if *op == Op::In && reference == Some(Side::RecordField) => Some(
            "a record can hold a list there, and the question would be another; \
             write attribute `<field>` with `\"valueRef\":\"auth.roles\"`"
                .to_string(),
        ),
        Side::Roles => {
            let fits = match op {
                Op::Eq | Op::Neq => texts,
                // One role, or whole lists of roles.
                Op::In => {
                    text || any(are_texts)
                        || reference.is_some_and(|reference| reference != Side::Roles)
                }
                Op::ContainsAll => text || texts || reference.is_some(),
                Op::ContainsAny => text || any(is_text) || reference.is_some(),
                _ => false,
            };
            (!fits).then(|| {
                "`auth.roles` is a list of texts; for one role write \
                 `auth.roles contains '…'` or \
                 `{\"op\":\"in\",\"attribute\":\"auth.roles\",\"value\":\"…\"}`, \
                 for one of several, in JSON, `containsAny`"
                    .to_string()
            })
        }
        Side::Text => {
            let from_record = reference == Some(Side::RecordField);
            let fits = match op {
                Op::In => any(is_text) || from_record || reference == Some(Side::Roles),
                Op::Between => from_record || texts && items.is_some_and(|items| items.len() == 2),
                Op::ContainsAll | Op::ContainsAny => false,
                _ => text || reference.is_some(),
            };
            let needs = match op {
                Op::In => "; `in` needs a list of texts",
                _ => "",
            };
            (!fits).then(|| format!("`{attribute}` is a text{needs}"))
        }
        _ => None,
    }
}

/// What `op` needs where `value` has another kind.
fn unusable(op: &PredicateOp, value: &rmpv::Value) -> Option<&'static str> {
    use PredicateOp as Op;

    let number = |value: &rmpv::Value| as_f64(value).is_some();
    let text = |value: &rmpv::Value| value.as_str().is_some();
    let items = value.as_array().map(Vec::as_slice);
    match op {
        Op::Gt | Op::Gte | Op::Lt | Op::Lte if !number(value) && !text(value) => {
            Some("the operator needs a number or a text")
        }
        Op::In if items.is_some_and(|i| !i.is_empty() && i.iter().all(rmpv::Value::is_nil)) => {
            Some("a list of nulls only finds nothing")
        }
        Op::Between => match items {
            Some([low, high]) if number(low) && number(high) || text(low) && text(high) => None,
            _ => Some("the operator needs a list of two numbers or of two texts"),
        },
        Op::StartsWith | Op::EndsWith | Op::Regex | Op::Like if !text(value) => {
            Some("the operator needs a text")
        }
        _ => None,
    }
}

/// Evaluates IN operator with bidirectional array membership.
///
/// - If `allowed_val` is an array: checks whether `actual` appears in `allowed_val` (scalar-in-array).
/// - If `actual` is an array and `allowed_val` is not: checks whether `allowed_val` appears in `actual` (array-contains-scalar).
/// - Otherwise: returns `false`.
///
/// The second case supports the `contains` parser keyword, which emits a `PredicateOp::In` node
/// with swapped attribute/value positions so `data.tags contains 'vip'` works without a new op variant.
fn evaluate_in(actual: &rmpv::Value, allowed_val: &rmpv::Value, equal: Equal) -> bool {
    match (allowed_val, actual) {
        (rmpv::Value::Array(arr), _) => arr.iter().any(|item| equal(actual, item)),
        (_, rmpv::Value::Array(arr)) => arr.iter().any(|item| equal(item, allowed_val)),
        _ => false,
    }
}

/// Evaluates BETWEEN operator: field value must be within [low, high] inclusive.
fn evaluate_between(actual: &rmpv::Value, range_val: &rmpv::Value) -> bool {
    let rmpv::Value::Array(range) = range_val else {
        return false;
    };

    if range.len() != 2 {
        return false;
    }

    let low = &range[0];
    let high = &range[1];

    let gte_low = matches!(
        compare_ordered(actual, low),
        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
    );
    let lte_high = matches!(
        compare_ordered(actual, high),
        Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
    );

    gte_low && lte_high
}

/// Evaluates `containsAll`: checks that `actual` array contains every element of `expected`.
///
/// `actual` must be an array; returns `false` if not. `expected` may be an array or scalar;
/// a scalar is treated as a single-element array (vacuous truth: empty expected returns `true`).
fn evaluate_contains_all(actual: &rmpv::Value, expected: &rmpv::Value, equal: Equal) -> bool {
    let rmpv::Value::Array(actual_arr) = actual else {
        return false;
    };

    let expected_items: Vec<&rmpv::Value> = match expected {
        rmpv::Value::Array(arr) => arr.iter().collect(),
        scalar => vec![scalar],
    };

    // Vacuous truth: every element of an empty set is trivially contained.
    expected_items
        .iter()
        .all(|item| actual_arr.iter().any(|a| equal(a, item)))
}

/// Evaluates `containsAny`: checks that `actual` array contains at least one element of `expected`.
///
/// `actual` must be an array; returns `false` if not. `expected` may be an array or scalar;
/// a scalar is treated as a single-element array (empty expected returns `false`).
fn evaluate_contains_any(actual: &rmpv::Value, expected: &rmpv::Value, equal: Equal) -> bool {
    let rmpv::Value::Array(actual_arr) = actual else {
        return false;
    };

    let expected_items: Vec<&rmpv::Value> = match expected {
        rmpv::Value::Array(arr) => arr.iter().collect(),
        scalar => vec![scalar],
    };

    expected_items
        .iter()
        .any(|item| actual_arr.iter().any(|a| equal(a, item)))
}

/// Evaluates `startsWith`: checks that `actual` string starts with `prefix` string.
///
/// Both arguments must be strings; returns `false` if either is not. Case-sensitive.
fn evaluate_starts_with(actual: &rmpv::Value, prefix: &rmpv::Value) -> bool {
    let (Some(actual_str), Some(prefix_str)) = (actual.as_str(), prefix.as_str()) else {
        return false;
    };
    actual_str.starts_with(prefix_str)
}

/// Evaluates `endsWith`: checks that `actual` string ends with `suffix` string.
///
/// Both arguments must be strings; returns `false` if either is not. Case-sensitive.
fn evaluate_ends_with(actual: &rmpv::Value, suffix: &rmpv::Value) -> bool {
    let (Some(actual_str), Some(suffix_str)) = (actual.as_str(), suffix.as_str()) else {
        return false;
    };
    actual_str.ends_with(suffix_str)
}

/// Traverses a nested `rmpv::Value::Map` along a dot path.
///
/// Descends into a Map entry at each segment. Returns `None` if any segment is
/// missing or if an intermediate value is not a Map.
pub(crate) fn resolve_dot_path<'a>(root: &'a rmpv::Value, path: &str) -> Option<&'a rmpv::Value> {
    path.split('.').try_fold(root, |current, segment| {
        find_field_in_map(current.as_map()?, segment)
    })
}

/// The field of a record a filter names. Where the record's key is given, `_key`
/// is that key, and there is nothing below it.
fn record_field<'a>(
    data: &'a rmpv::Value,
    key: Option<&str>,
    path: &str,
) -> Option<Cow<'a, rmpv::Value>> {
    match key {
        Some(key) if path == "_key" => Some(Cow::Owned(key.into())),
        Some(_) if path.starts_with("_key.") => None,
        _ => resolve_dot_path(data, path).map(Cow::Borrowed),
    }
}

/// Whether a reference names the principal: `auth`, the whole of it, or
/// `auth.a.b`, a path inside it.
fn is_auth_ref(path: &str) -> bool {
    path == "auth" || path.starts_with("auth.")
}

/// Whether a leaf or a null check of a policy condition asks about a field of the
/// record, on either side. A field `author` or `resourceId` is one; only the names
/// `auth` and `resource` themselves, and paths in them, are not (`TG-AUTHZ-003`).
pub(crate) fn names_record_field(node: &PredicateNode) -> bool {
    if matches!(
        node.op,
        PredicateOp::And | PredicateOp::Or | PredicateOp::Not
    ) {
        return false;
    }
    let of_record =
        |name: &str| !name.is_empty() && !is_auth_ref(name) && resource_field(name).is_none();
    node.attribute.as_deref().is_some_and(of_record)
        || (node.value_ref.as_deref())
            .is_some_and(|reference| reference == "data" || reference.starts_with("data."))
}

/// Resolves an `auth` reference; `None` without a principal.
fn resolve_auth<'a>(ctx: &EvalContext<'a>, reference: &str) -> Option<&'a rmpv::Value> {
    match reference.strip_prefix("auth.") {
        Some(path) => resolve_dot_path(ctx.auth?, path),
        None => ctx.auth,
    }
}

/// A field of the evaluated resource a policy condition can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResourceField {
    Map,
    Key,
    /// Bare `resource` or any other field: reserved (`resource.to`) or not
    /// defined, so unknown in policy scope and refused at upsert.
    Other,
}

/// The resource field a reference names, or `None` when it is not a
/// `resource` reference.
pub(crate) fn resource_field(path: &str) -> Option<ResourceField> {
    if path == "resource" {
        return Some(ResourceField::Other);
    }
    path.strip_prefix("resource.").map(|field| match field {
        "map" => ResourceField::Map,
        "key" => ResourceField::Key,
        _ => ResourceField::Other,
    })
}

/// Whether a `value_ref` names a namespace a policy condition knows.
pub(crate) fn is_policy_namespace(value_ref: &str) -> bool {
    let namespace = value_ref.split('.').next().unwrap_or(value_ref);
    matches!(namespace, "auth" | "data" | "resource")
}

/// Reads a field of the resource; `None` when it is absent or not defined.
fn resolve_resource(resource: Option<&rmpv::Value>, field: ResourceField) -> Option<&rmpv::Value> {
    let name = match field {
        ResourceField::Map => "map",
        ResourceField::Key => "key",
        ResourceField::Other => return None,
    };
    resolve_dot_path(resource?, name)
}

/// Resolves a variable reference string against an `EvalContext`.
///
/// The `ref_str` format is `"namespace.path"` where:
/// - `"auth"` namespace maps to `ctx.auth` (returns `None` if auth is `None`)
/// - `"data"` namespace maps to `ctx.data`
/// - Any other namespace returns `None`: in query scope the leaf is then
///   `false`; in policy scope the leaf is unknown before this is reached
///
/// After the namespace is resolved, the remaining path segments are traversed
/// via `resolve_dot_path`. An empty path after the namespace returns the root value.
fn resolve_value_ref<'a>(ref_str: &str, ctx: &EvalContext<'a>) -> Option<&'a rmpv::Value> {
    // Split on first '.' to separate namespace from rest
    let (namespace, rest_path) = match ref_str.find('.') {
        Some(idx) => (&ref_str[..idx], &ref_str[idx + 1..]),
        None => (ref_str, ""),
    };

    let root = match namespace {
        "auth" => ctx.auth?,
        "data" => ctx.data,
        _ => return None,
    };

    if rest_path.is_empty() {
        return Some(root);
    }

    resolve_dot_path(root, rest_path)
}

/// Finds a field by name in an `rmpv::Value::Map`.
pub(crate) fn find_field_in_map<'a>(
    map: &'a [(rmpv::Value, rmpv::Value)],
    field: &str,
) -> Option<&'a rmpv::Value> {
    map.iter()
        .find(|(k, _)| k.as_str() == Some(field))
        .map(|(_, v)| v)
}

/// Extracts an f64 from an `rmpv::Value` for numeric comparison.
///
/// Precision loss is acceptable here: this is for predicate evaluation,
/// not exact arithmetic. JavaScript also uses f64 for all numbers.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn as_f64(v: &rmpv::Value) -> Option<f64> {
    match v {
        rmpv::Value::Integer(i) => {
            if let Some(n) = i.as_i64() {
                Some(n as f64)
            } else {
                i.as_u64().map(|n| n as f64)
            }
        }
        rmpv::Value::F64(f) => Some(*f),
        rmpv::Value::F32(f) => Some(f64::from(*f)),
        _ => None,
    }
}

/// How a leaf compares a value of the record with a given one, in this order.
type Equal = fn(&rmpv::Value, &rmpv::Value) -> bool;

/// Equality in a query: by content, and a given null equals nothing.
fn query_equal(actual: &rmpv::Value, given: &rmpv::Value) -> bool {
    !given.is_nil() && same_content(actual, given)
}

/// Whether two values hold the same data, whatever the order of the names in
/// their objects: the store sorts them, and a filter has the ones its caller
/// wrote.
fn same_content(a: &rmpv::Value, b: &rmpv::Value) -> bool {
    match (a, b) {
        (rmpv::Value::Array(x), rmpv::Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same_content(a, b))
        }
        // Sorted, not searched name by name: each of two objects of 100 000
        // names fits in one frame.
        (rmpv::Value::Map(x), rmpv::Value::Map(y)) => {
            x.len() == y.len()
                && sorted_by_name(x)
                    .into_iter()
                    .zip(sorted_by_name(y))
                    .all(|((a, x), (b, y))| a == b && same_content(x, y))
        }
        _ => values_equal(a, b),
    }
}

/// The fields of an object, sorted by name.
fn sorted_by_name(fields: &[(rmpv::Value, rmpv::Value)]) -> Vec<&(rmpv::Value, rmpv::Value)> {
    let mut sorted: Vec<_> = fields.iter().collect();
    sorted.sort_by(|(a, _), (b, _)| compare_names(a, b));
    sorted
}

fn compare_names(a: &rmpv::Value, b: &rmpv::Value) -> std::cmp::Ordering {
    #[cfg(test)]
    agreement_tests::NAME_COMPARISONS.with(|n| n.set(n.get() + 1));
    a.as_str().cmp(&b.as_str())
}

/// Checks equality between two `rmpv::Value` instances with numeric coercion.
///
/// Exact float comparison is intentional here: matching TS/JS semantics where
/// `42 === 42.0` is true. Epsilon comparison would produce different results.
#[allow(clippy::float_cmp)]
fn values_equal(a: &rmpv::Value, b: &rmpv::Value) -> bool {
    // Try numeric comparison first (cross-type int/float)
    if let (Some(fa), Some(fb)) = (as_f64(a), as_f64(b)) {
        return fa == fb;
    }

    // String comparison
    if let (Some(sa), Some(sb)) = (a.as_str(), b.as_str()) {
        return sa == sb;
    }

    // Boolean comparison
    if let (rmpv::Value::Boolean(ba), rmpv::Value::Boolean(bb)) = (a, b) {
        return ba == bb;
    }

    // Nil comparison
    if a.is_nil() && b.is_nil() {
        return true;
    }

    // Fallback: structural equality
    a == b
}

/// Compares two `rmpv::Value` instances for ordering (Gt/Gte/Lt/Lte).
///
/// Returns `None` for incompatible types.
fn compare_ordered(a: &rmpv::Value, b: &rmpv::Value) -> Option<std::cmp::Ordering> {
    // Numeric comparison (cross-type: int-to-f64)
    if let (Some(fa), Some(fb)) = (as_f64(a), as_f64(b)) {
        return fa.partial_cmp(&fb);
    }

    // String comparison (lexicographic)
    if let (Some(sa), Some(sb)) = (a.as_str(), b.as_str()) {
        return Some(sa.cmp(sb));
    }

    // Incompatible types
    None
}

/// Compares two optional `rmpv::Value` references for sorting.
///
/// Missing field values sort last.
fn compare_rmpv_values(a: Option<&rmpv::Value>, b: Option<&rmpv::Value>) -> std::cmp::Ordering {
    match (a, b) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater, // missing sorts last
        (Some(_), None) => std::cmp::Ordering::Less,    // missing sorts last
        (Some(va), Some(vb)) => compare_ordered(va, vb).unwrap_or(std::cmp::Ordering::Equal),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
thread_local! {
    /// How many patterns were compiled on this thread.
    pub(crate) static COMPILATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A match against this text panics.
#[cfg(test)]
const PANICKING_TEXT: &str = "a match that panics";

/// How often each pattern of a client's predicate was compiled, on any thread. Tests
/// run side by side, so each counts patterns of its own.
#[cfg(test)]
pub(crate) static CLIENT_COMPILATIONS: LazyLock<DashMap<String, u64>> = LazyLock::new(DashMap::new);

/// A predicate on `t` and a text it matches, which takes longer than [`TURN`].
#[cfg(test)]
pub(crate) fn costly_match() -> (PredicateNode, String) {
    let costly = PredicateNode {
        op: PredicateOp::Regex,
        attribute: Some("t".to_string()),
        value: Some("[01]*1[01]{400}x".into()),
        ..PredicateNode::default()
    };
    // Not found, so that `not` of it shows the record.
    let not = PredicateNode {
        op: PredicateOp::Not,
        children: Some(vec![costly]),
        ..PredicateNode::default()
    };
    let mut state = 1_u32;
    let text = std::iter::repeat_with(|| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        char::from(b'0' + u8::from(state >> 31 == 1))
    });
    (not, text.take(16 * 1024).collect())
}

/// Some hundred bytes that stand for `words` long words: the classes at the start are
/// multiplied out, and the matcher builds an automaton for all of them, outside the
/// limit it is given.
#[cfg(test)]
pub(crate) fn standing_for_words(words: usize) -> String {
    let letters = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ012345";
    assert_eq!(words % 25, 0);
    format!(
        "[a-{}][0-4][0-4]{letters}",
        char::from(b'a' + u8::try_from(words / 25).unwrap() - 1)
    )
}

/// How often another task of the thread runs while `work` does.
#[cfg(test)]
pub(crate) async fn turns_of_others<T>(work: impl std::future::Future<Output = T>) -> (T, usize) {
    let mut turns = 0;
    let others = async {
        loop {
            turns += 1;
            tokio::task::yield_now().await;
        }
    };
    let done = tokio::select! {
        biased;
        done = work => done,
        () = others => unreachable!(),
    };
    (done, turns)
}

#[cfg(test)]
pub(crate) mod agreement_tests;

#[cfg(test)]
#[allow(clippy::doc_markdown)]
mod tests {
    use super::*;

    /// Helper: build an rmpv Map from key-value pairs.
    fn make_map(pairs: Vec<(&str, rmpv::Value)>) -> rmpv::Value {
        rmpv::Value::Map(
            pairs
                .into_iter()
                .map(|(k, v)| (rmpv::Value::String(k.into()), v))
                .collect(),
        )
    }

    /// Helper: build a leaf predicate node.
    fn leaf(op: PredicateOp, attr: &str, value: rmpv::Value) -> PredicateNode {
        PredicateNode {
            op,
            attribute: Some(attr.to_string()),
            value: Some(value),
            ..Default::default()
        }
    }

    /// Helper: build a combinator predicate node.
    fn combinator(op: PredicateOp, children: Vec<PredicateNode>) -> PredicateNode {
        PredicateNode {
            op,
            children: Some(children),
            ..Default::default()
        }
    }

    /// As a query asks for it.
    fn evaluate_contains_all(actual: &rmpv::Value, expected: &rmpv::Value) -> bool {
        super::evaluate_contains_all(actual, expected, query_equal)
    }

    /// As a query asks for it.
    fn evaluate_contains_any(actual: &rmpv::Value, expected: &rmpv::Value) -> bool {
        super::evaluate_contains_any(actual, expected, query_equal)
    }

    // ---- value_to_rmpv tests ----

    #[test]
    fn value_to_rmpv_null() {
        assert_eq!(value_to_rmpv(&Value::Null), rmpv::Value::Nil);
    }

    #[test]
    fn value_to_rmpv_bool() {
        assert_eq!(
            value_to_rmpv(&Value::Bool(true)),
            rmpv::Value::Boolean(true)
        );
    }

    #[test]
    fn value_to_rmpv_int() {
        let result = value_to_rmpv(&Value::Int(42));
        assert_eq!(result, rmpv::Value::Integer(42.into()));
    }

    #[test]
    fn value_to_rmpv_float() {
        assert_eq!(value_to_rmpv(&Value::Float(2.72)), rmpv::Value::F64(2.72));
    }

    #[test]
    fn value_to_rmpv_string() {
        let result = value_to_rmpv(&Value::String("hello".to_string()));
        assert_eq!(result, rmpv::Value::String("hello".into()));
    }

    #[test]
    fn value_to_rmpv_bytes() {
        let result = value_to_rmpv(&Value::Bytes(vec![1, 2, 3]));
        assert_eq!(result, rmpv::Value::Binary(vec![1, 2, 3]));
    }

    #[test]
    fn value_to_rmpv_array() {
        let val = Value::Array(vec![Value::Int(1), Value::String("two".to_string())]);
        let result = value_to_rmpv(&val);
        assert_eq!(
            result,
            rmpv::Value::Array(vec![
                rmpv::Value::Integer(1.into()),
                rmpv::Value::String("two".into()),
            ])
        );
    }

    #[test]
    fn value_to_rmpv_map() {
        use std::collections::BTreeMap;
        let mut m = BTreeMap::new();
        m.insert("age".to_string(), Value::Int(30));
        let result = value_to_rmpv(&Value::Map(m));
        assert_eq!(
            result,
            rmpv::Value::Map(vec![(
                rmpv::Value::String("age".into()),
                rmpv::Value::Integer(30.into()),
            )])
        );
    }

    // ---- evaluate_predicate L1 leaf tests (AC4) ----

    #[test]
    fn predicate_eq_integer() {
        let data = make_map(vec![("age", rmpv::Value::Integer(25.into()))]);
        let pred = leaf(PredicateOp::Eq, "age", rmpv::Value::Integer(25.into()));
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let pred_ne = leaf(PredicateOp::Eq, "age", rmpv::Value::Integer(30.into()));
        assert!(!evaluate_predicate(
            &pred_ne,
            &EvalContext::data_only(&data)
        ));
    }

    #[test]
    fn predicate_neq_string() {
        let data = make_map(vec![("status", rmpv::Value::String("active".into()))]);
        let pred = leaf(
            PredicateOp::Neq,
            "status",
            rmpv::Value::String("inactive".into()),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let pred_eq = leaf(
            PredicateOp::Neq,
            "status",
            rmpv::Value::String("active".into()),
        );
        assert!(!evaluate_predicate(
            &pred_eq,
            &EvalContext::data_only(&data)
        ));
    }

    #[test]
    fn predicate_gt_numeric() {
        let data = make_map(vec![("score", rmpv::Value::Integer(85.into()))]);
        let pred = leaf(PredicateOp::Gt, "score", rmpv::Value::Integer(80.into()));
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let pred_eq = leaf(PredicateOp::Gt, "score", rmpv::Value::Integer(85.into()));
        assert!(!evaluate_predicate(
            &pred_eq,
            &EvalContext::data_only(&data)
        ));
    }

    #[test]
    fn predicate_lte_numeric() {
        let data = make_map(vec![("score", rmpv::Value::Integer(80.into()))]);
        let pred = leaf(PredicateOp::Lte, "score", rmpv::Value::Integer(80.into()));
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let pred_gt = leaf(PredicateOp::Lte, "score", rmpv::Value::Integer(79.into()));
        assert!(!evaluate_predicate(
            &pred_gt,
            &EvalContext::data_only(&data)
        ));
    }

    #[test]
    fn predicate_missing_attribute_returns_false() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = leaf(PredicateOp::Eq, "age", rmpv::Value::Integer(25.into()));
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_cross_type_numeric_comparison() {
        let data = make_map(vec![("score", rmpv::Value::Integer(100.into()))]);
        let pred = leaf(PredicateOp::Gte, "score", rmpv::Value::F64(99.5));
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_non_map_data_returns_false() {
        let data = rmpv::Value::String("not a map".into());
        let pred = leaf(PredicateOp::Eq, "key", rmpv::Value::Integer(1.into()));
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_string_ordering() {
        let data = make_map(vec![("name", rmpv::Value::String("banana".into()))]);
        let pred = leaf(PredicateOp::Gt, "name", rmpv::Value::String("apple".into()));
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let pred_lt = leaf(
            PredicateOp::Lt,
            "name",
            rmpv::Value::String("cherry".into()),
        );
        assert!(evaluate_predicate(&pred_lt, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_incompatible_types_return_false() {
        let data = make_map(vec![("field", rmpv::Value::String("text".into()))]);
        let pred = leaf(PredicateOp::Gt, "field", rmpv::Value::Integer(5.into()));
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- evaluate_predicate L2 combinator tests (AC5) ----

    #[test]
    fn predicate_and_all_match() {
        let data = make_map(vec![
            ("age", rmpv::Value::Integer(25.into())),
            ("active", rmpv::Value::Boolean(true)),
        ]);
        let pred = combinator(
            PredicateOp::And,
            vec![
                leaf(PredicateOp::Gte, "age", rmpv::Value::Integer(18.into())),
                leaf(PredicateOp::Eq, "active", rmpv::Value::Boolean(true)),
            ],
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_and_one_fails() {
        let data = make_map(vec![
            ("age", rmpv::Value::Integer(15.into())),
            ("active", rmpv::Value::Boolean(true)),
        ]);
        let pred = combinator(
            PredicateOp::And,
            vec![
                leaf(PredicateOp::Gte, "age", rmpv::Value::Integer(18.into())),
                leaf(PredicateOp::Eq, "active", rmpv::Value::Boolean(true)),
            ],
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_or_one_matches() {
        let data = make_map(vec![("role", rmpv::Value::String("admin".into()))]);
        let pred = combinator(
            PredicateOp::Or,
            vec![
                leaf(PredicateOp::Eq, "role", rmpv::Value::String("admin".into())),
                leaf(
                    PredicateOp::Eq,
                    "role",
                    rmpv::Value::String("editor".into()),
                ),
            ],
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_or_none_match() {
        let data = make_map(vec![("role", rmpv::Value::String("viewer".into()))]);
        let pred = combinator(
            PredicateOp::Or,
            vec![
                leaf(PredicateOp::Eq, "role", rmpv::Value::String("admin".into())),
                leaf(
                    PredicateOp::Eq,
                    "role",
                    rmpv::Value::String("editor".into()),
                ),
            ],
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_not_negates_child() {
        let data = make_map(vec![("banned", rmpv::Value::Boolean(true))]);
        let pred = combinator(
            PredicateOp::Not,
            vec![leaf(PredicateOp::Eq, "banned", rmpv::Value::Boolean(true))],
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_not_vacuously_true_no_children() {
        let data = make_map(vec![]);
        let pred = combinator(PredicateOp::Not, vec![]);
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_and_empty_children_is_true() {
        let data = make_map(vec![]);
        let pred = combinator(PredicateOp::And, vec![]);
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_or_empty_children_is_false() {
        let data = make_map(vec![]);
        let pred = combinator(PredicateOp::Or, vec![]);
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- Like tests (AC1) ----

    #[test]
    fn predicate_like_percent_at_end() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = leaf(
            PredicateOp::Like,
            "name",
            rmpv::Value::String("Ali%".into()),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let data2 = make_map(vec![("name", rmpv::Value::String("Bob".into()))]);
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data2)));
    }

    #[test]
    fn predicate_like_percent_at_start() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = leaf(
            PredicateOp::Like,
            "name",
            rmpv::Value::String("%ice".into()),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let data2 = make_map(vec![("name", rmpv::Value::String("Bob".into()))]);
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data2)));
    }

    #[test]
    fn predicate_like_percent_both_sides() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = leaf(
            PredicateOp::Like,
            "name",
            rmpv::Value::String("%li%".into()),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let data2 = make_map(vec![("name", rmpv::Value::String("Bob".into()))]);
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data2)));
    }

    #[test]
    fn predicate_like_underscore_single_char() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = leaf(
            PredicateOp::Like,
            "name",
            rmpv::Value::String("A_ice".into()),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let data2 = make_map(vec![("name", rmpv::Value::String("Aice".into()))]);
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data2)));
    }

    #[test]
    fn predicate_like_empty_pattern_matches_empty_string() {
        let data = make_map(vec![("name", rmpv::Value::String("".into()))]);
        let pred = leaf(PredicateOp::Like, "name", rmpv::Value::String("".into()));
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let data2 = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data2)));
    }

    #[test]
    fn predicate_like_case_insensitive() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = leaf(
            PredicateOp::Like,
            "name",
            rmpv::Value::String("ali%".into()),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_like_non_string_field_returns_false() {
        let data = make_map(vec![("age", rmpv::Value::Integer(42.into()))]);
        let pred = leaf(PredicateOp::Like, "age", rmpv::Value::String("%".into()));
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- Regex tests (AC2) ----

    #[test]
    fn predicate_regex_simple_match() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = leaf(
            PredicateOp::Regex,
            "name",
            rmpv::Value::String("^Ali".into()),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));

        let data2 = make_map(vec![("name", rmpv::Value::String("Bob".into()))]);
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data2)));
    }

    #[test]
    fn predicate_regex_invalid_pattern_returns_false() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        // `[invalid` is an unclosed character class -- invalid regex
        let pred = leaf(
            PredicateOp::Regex,
            "name",
            rmpv::Value::String("[invalid".into()),
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_regex_non_string_field_returns_false() {
        let data = make_map(vec![("age", rmpv::Value::Integer(42.into()))]);
        let pred = leaf(
            PredicateOp::Regex,
            "age",
            rmpv::Value::String("\\d+".into()),
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_regex_case_sensitive_by_default() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = leaf(
            PredicateOp::Regex,
            "name",
            rmpv::Value::String("^ali".into()),
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_regex_inline_case_insensitive_flag() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = leaf(
            PredicateOp::Regex,
            "name",
            rmpv::Value::String("(?i)^ali".into()),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- In tests (AC3) ----

    #[test]
    fn predicate_in_value_present() {
        let data = make_map(vec![("age", rmpv::Value::Integer(2.into()))]);
        let pred = leaf(
            PredicateOp::In,
            "age",
            rmpv::Value::Array(vec![
                rmpv::Value::Integer(1.into()),
                rmpv::Value::Integer(2.into()),
                rmpv::Value::Integer(3.into()),
            ]),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_in_value_absent() {
        let data = make_map(vec![("age", rmpv::Value::Integer(5.into()))]);
        let pred = leaf(
            PredicateOp::In,
            "age",
            rmpv::Value::Array(vec![
                rmpv::Value::Integer(1.into()),
                rmpv::Value::Integer(2.into()),
                rmpv::Value::Integer(3.into()),
            ]),
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_in_empty_list_returns_false() {
        let data = make_map(vec![("age", rmpv::Value::Integer(1.into()))]);
        let pred = leaf(PredicateOp::In, "age", rmpv::Value::Array(vec![]));
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_in_cross_type_numeric() {
        // Integer field matched against float in list
        let data = make_map(vec![("age", rmpv::Value::Integer(2.into()))]);
        let pred = leaf(
            PredicateOp::In,
            "age",
            rmpv::Value::Array(vec![rmpv::Value::F64(2.0)]),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_in_non_array_value_returns_false() {
        let data = make_map(vec![("age", rmpv::Value::Integer(2.into()))]);
        let pred = leaf(PredicateOp::In, "age", rmpv::Value::Integer(2.into()));
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- Between tests (AC4) ----

    #[test]
    fn predicate_between_value_in_range() {
        let data = make_map(vec![("age", rmpv::Value::Integer(25.into()))]);
        let pred = leaf(
            PredicateOp::Between,
            "age",
            rmpv::Value::Array(vec![
                rmpv::Value::Integer(18.into()),
                rmpv::Value::Integer(65.into()),
            ]),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_between_value_below_range() {
        let data = make_map(vec![("age", rmpv::Value::Integer(10.into()))]);
        let pred = leaf(
            PredicateOp::Between,
            "age",
            rmpv::Value::Array(vec![
                rmpv::Value::Integer(18.into()),
                rmpv::Value::Integer(65.into()),
            ]),
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_between_value_above_range() {
        let data = make_map(vec![("age", rmpv::Value::Integer(70.into()))]);
        let pred = leaf(
            PredicateOp::Between,
            "age",
            rmpv::Value::Array(vec![
                rmpv::Value::Integer(18.into()),
                rmpv::Value::Integer(65.into()),
            ]),
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_between_boundary_inclusive() {
        let data_low = make_map(vec![("age", rmpv::Value::Integer(18.into()))]);
        let data_high = make_map(vec![("age", rmpv::Value::Integer(65.into()))]);
        let range = rmpv::Value::Array(vec![
            rmpv::Value::Integer(18.into()),
            rmpv::Value::Integer(65.into()),
        ]);
        let pred_low = leaf(PredicateOp::Between, "age", range.clone());
        let pred_high = leaf(PredicateOp::Between, "age", range);
        assert!(evaluate_predicate(
            &pred_low,
            &EvalContext::data_only(&data_low)
        ));
        assert!(evaluate_predicate(
            &pred_high,
            &EvalContext::data_only(&data_high)
        ));
    }

    #[test]
    fn predicate_between_string_range() {
        let data = make_map(vec![("name", rmpv::Value::String("mango".into()))]);
        let pred = leaf(
            PredicateOp::Between,
            "name",
            rmpv::Value::Array(vec![
                rmpv::Value::String("apple".into()),
                rmpv::Value::String("orange".into()),
            ]),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_between_non_2_element_array_returns_false() {
        let data = make_map(vec![("age", rmpv::Value::Integer(25.into()))]);
        let pred = leaf(
            PredicateOp::Between,
            "age",
            rmpv::Value::Array(vec![rmpv::Value::Integer(18.into())]),
        );
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- IsNull tests (AC5) ----

    #[test]
    fn predicate_is_null_nil_field() {
        let data = make_map(vec![("name", rmpv::Value::Nil)]);
        let pred = PredicateNode {
            op: PredicateOp::IsNull,
            attribute: Some("name".to_string()),
            ..Default::default()
        };
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_is_null_missing_field() {
        let data = make_map(vec![]);
        let pred = PredicateNode {
            op: PredicateOp::IsNull,
            attribute: Some("name".to_string()),
            ..Default::default()
        };
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_is_null_non_nil_field_returns_false() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = PredicateNode {
            op: PredicateOp::IsNull,
            attribute: Some("name".to_string()),
            ..Default::default()
        };
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- IsNotNull tests (AC6) ----

    #[test]
    fn predicate_is_not_null_non_nil_field() {
        let data = make_map(vec![("name", rmpv::Value::String("Alice".into()))]);
        let pred = PredicateNode {
            op: PredicateOp::IsNotNull,
            attribute: Some("name".to_string()),
            ..Default::default()
        };
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_is_not_null_nil_field_returns_false() {
        let data = make_map(vec![("name", rmpv::Value::Nil)]);
        let pred = PredicateNode {
            op: PredicateOp::IsNotNull,
            attribute: Some("name".to_string()),
            ..Default::default()
        };
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn predicate_is_not_null_missing_field_returns_false() {
        let data = make_map(vec![]);
        let pred = PredicateNode {
            op: PredicateOp::IsNotNull,
            attribute: Some("name".to_string()),
            ..Default::default()
        };
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- evaluate_where tests (AC6) ----

    #[test]
    fn where_all_match() {
        let data = make_map(vec![
            ("status", rmpv::Value::String("active".into())),
            ("role", rmpv::Value::String("admin".into())),
        ]);
        let mut wh = HashMap::new();
        wh.insert("status".to_string(), rmpv::Value::String("active".into()));
        wh.insert("role".to_string(), rmpv::Value::String("admin".into()));
        assert!(evaluate_where(&wh, &data));
    }

    #[test]
    fn where_one_mismatch() {
        let data = make_map(vec![
            ("status", rmpv::Value::String("active".into())),
            ("role", rmpv::Value::String("viewer".into())),
        ]);
        let mut wh = HashMap::new();
        wh.insert("status".to_string(), rmpv::Value::String("active".into()));
        wh.insert("role".to_string(), rmpv::Value::String("admin".into()));
        assert!(!evaluate_where(&wh, &data));
    }

    #[test]
    fn where_missing_field() {
        let data = make_map(vec![("status", rmpv::Value::String("active".into()))]);
        let mut wh = HashMap::new();
        wh.insert("status".to_string(), rmpv::Value::String("active".into()));
        wh.insert("role".to_string(), rmpv::Value::String("admin".into()));
        assert!(!evaluate_where(&wh, &data));
    }

    #[test]
    fn where_empty_clause_matches_everything() {
        let data = make_map(vec![("any", rmpv::Value::Integer(1.into()))]);
        let wh: HashMap<String, rmpv::Value> = HashMap::new();
        assert!(evaluate_where(&wh, &data));
    }

    #[test]
    fn where_non_map_data_returns_false() {
        let data = rmpv::Value::Integer(42.into());
        let mut wh = HashMap::new();
        wh.insert("key".to_string(), rmpv::Value::Integer(42.into()));
        assert!(!evaluate_where(&wh, &data));
    }

    // ---- execute_query tests (AC7) ----

    #[test]
    fn execute_query_filter_sort_limit() {
        let entries = vec![
            (
                "user-1".to_string(),
                make_map(vec![
                    ("name", rmpv::Value::String("Charlie".into())),
                    ("age", rmpv::Value::Integer(30.into())),
                ]),
            ),
            (
                "user-2".to_string(),
                make_map(vec![
                    ("name", rmpv::Value::String("Alice".into())),
                    ("age", rmpv::Value::Integer(25.into())),
                ]),
            ),
            (
                "user-3".to_string(),
                make_map(vec![
                    ("name", rmpv::Value::String("Bob".into())),
                    ("age", rmpv::Value::Integer(10.into())),
                ]),
            ),
            (
                "user-4".to_string(),
                make_map(vec![
                    ("name", rmpv::Value::String("Diana".into())),
                    ("age", rmpv::Value::Integer(35.into())),
                ]),
            ),
        ];

        let query = Query {
            predicate: Some(leaf(
                PredicateOp::Gte,
                "age",
                rmpv::Value::Integer(20.into()),
            )),
            r#where: None,
            sort: Some(vec![SortField {
                field: "name".to_string(),
                direction: SortDirection::Asc,
            }]),
            limit: Some(2),
            cursor: None,
            group_by: None,
            aggregations: None,
        };

        let results = execute_query(entries, &query);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].key, "user-2"); // Alice (age 25, sorted first by name)
        assert_eq!(results[1].key, "user-1"); // Charlie (age 30, sorted second)
    }

    #[test]
    fn execute_query_no_filter_returns_all() {
        let entries = vec![
            (
                "a".to_string(),
                make_map(vec![("x", rmpv::Value::Integer(1.into()))]),
            ),
            (
                "b".to_string(),
                make_map(vec![("x", rmpv::Value::Integer(2.into()))]),
            ),
        ];
        let query = Query::default();
        let results = execute_query(entries, &query);
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn execute_query_where_filter() {
        let entries = vec![
            (
                "a".to_string(),
                make_map(vec![("status", rmpv::Value::String("active".into()))]),
            ),
            (
                "b".to_string(),
                make_map(vec![("status", rmpv::Value::String("inactive".into()))]),
            ),
        ];
        let mut wh = HashMap::new();
        wh.insert("status".to_string(), rmpv::Value::String("active".into()));
        let query = Query {
            r#where: Some(wh),
            predicate: None,
            sort: None,
            limit: None,
            cursor: None,
            group_by: None,
            aggregations: None,
        };
        let results = execute_query(entries, &query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "a");
    }

    #[test]
    fn execute_query_sort_desc() {
        let entries = vec![
            (
                "a".to_string(),
                make_map(vec![("score", rmpv::Value::Integer(10.into()))]),
            ),
            (
                "b".to_string(),
                make_map(vec![("score", rmpv::Value::Integer(30.into()))]),
            ),
            (
                "c".to_string(),
                make_map(vec![("score", rmpv::Value::Integer(20.into()))]),
            ),
        ];
        let query = Query {
            predicate: None,
            r#where: None,
            sort: Some(vec![SortField {
                field: "score".to_string(),
                direction: SortDirection::Desc,
            }]),
            limit: None,
            cursor: None,
            group_by: None,
            aggregations: None,
        };
        let results = execute_query(entries, &query);
        assert_eq!(results[0].key, "b"); // 30
        assert_eq!(results[1].key, "c"); // 20
        assert_eq!(results[2].key, "a"); // 10
    }

    #[test]
    fn execute_query_limit_only() {
        let entries = vec![
            ("a".to_string(), make_map(vec![])),
            ("b".to_string(), make_map(vec![])),
            ("c".to_string(), make_map(vec![])),
        ];
        let query = Query {
            predicate: None,
            r#where: None,
            sort: None,
            limit: Some(1),
            cursor: None,
            group_by: None,
            aggregations: None,
        };
        let results = execute_query(entries, &query);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn execute_query_where_and_predicate_must_both_hold() {
        let entries = vec![
            (
                "a".to_string(),
                make_map(vec![
                    ("age", rmpv::Value::Integer(30.into())),
                    ("status", rmpv::Value::String("inactive".into())),
                ]),
            ),
            (
                "b".to_string(),
                make_map(vec![
                    ("age", rmpv::Value::Integer(10.into())),
                    ("status", rmpv::Value::String("active".into())),
                ]),
            ),
            (
                "c".to_string(),
                make_map(vec![
                    ("age", rmpv::Value::Integer(30.into())),
                    ("status", rmpv::Value::String("active".into())),
                ]),
            ),
        ];
        let mut wh = HashMap::new();
        wh.insert("status".to_string(), rmpv::Value::String("active".into()));

        let query = Query {
            predicate: Some(leaf(
                PredicateOp::Gte,
                "age",
                rmpv::Value::Integer(20.into()),
            )),
            r#where: Some(wh),
            sort: None,
            limit: None,
            cursor: None,
            group_by: None,
            aggregations: None,
        };
        let results = execute_query(entries, &query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "c");
    }

    #[test]
    fn execute_query_missing_sort_field_sorts_last() {
        let entries = vec![
            (
                "a".to_string(),
                make_map(vec![("score", rmpv::Value::Integer(10.into()))]),
            ),
            ("b".to_string(), make_map(vec![])), // no score field
            (
                "c".to_string(),
                make_map(vec![("score", rmpv::Value::Integer(5.into()))]),
            ),
        ];
        let query = Query {
            predicate: None,
            r#where: None,
            sort: Some(vec![SortField {
                field: "score".to_string(),
                direction: SortDirection::Asc,
            }]),
            limit: None,
            cursor: None,
            group_by: None,
            aggregations: None,
        };
        let results = execute_query(entries, &query);
        assert_eq!(results[0].key, "c"); // score 5
        assert_eq!(results[1].key, "a"); // score 10
        assert_eq!(results[2].key, "b"); // missing score sorts last
    }

    // ---- values_equal cross-type tests ----

    #[test]
    fn values_equal_int_and_float() {
        let a = rmpv::Value::Integer(42.into());
        let b = rmpv::Value::F64(42.0);
        assert!(values_equal(&a, &b));
    }

    #[test]
    fn values_equal_nil() {
        assert!(values_equal(&rmpv::Value::Nil, &rmpv::Value::Nil));
    }

    #[test]
    fn values_equal_bool() {
        assert!(values_equal(
            &rmpv::Value::Boolean(true),
            &rmpv::Value::Boolean(true)
        ));
        assert!(!values_equal(
            &rmpv::Value::Boolean(true),
            &rmpv::Value::Boolean(false)
        ));
    }

    // ---- Variable reference tests (AC4, AC5, AC6, AC7, AC8) ----

    /// Build an auth rmpv::Value map for testing.
    fn make_auth(pairs: Vec<(&str, rmpv::Value)>) -> rmpv::Value {
        make_map(pairs)
    }

    /// AC4: auth.id resolves to the id field of ctx.auth when auth is Some.
    #[test]
    fn value_ref_auth_id_matches_owner() {
        let auth = make_auth(vec![("id", rmpv::Value::String("user-42".into()))]);
        let data = make_map(vec![("ownerId", rmpv::Value::String("user-42".into()))]);
        let pred = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("ownerId".to_string()),
            value_ref: Some("auth.id".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: Some(&auth),
            data: &data,
        };
        assert!(evaluate_predicate(&pred, &ctx));
    }

    /// AC4: auth.id does NOT match when IDs differ.
    #[test]
    fn value_ref_auth_id_no_match_different_values() {
        let auth = make_auth(vec![("id", rmpv::Value::String("user-99".into()))]);
        let data = make_map(vec![("ownerId", rmpv::Value::String("user-42".into()))]);
        let pred = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("ownerId".to_string()),
            value_ref: Some("auth.id".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: Some(&auth),
            data: &data,
        };
        assert!(!evaluate_predicate(&pred, &ctx));
    }

    /// AC5: auth.roles resolves to the roles array of ctx.auth.
    #[test]
    fn value_ref_auth_roles_resolves_to_array() {
        let roles_array = rmpv::Value::Array(vec![
            rmpv::Value::String("admin".into()),
            rmpv::Value::String("editor".into()),
        ]);
        let auth = make_auth(vec![("roles", roles_array.clone())]);
        let data = make_map(vec![("assignedRoles", roles_array.clone())]);
        let pred = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("assignedRoles".to_string()),
            value_ref: Some("auth.roles".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: Some(&auth),
            data: &data,
        };
        assert!(evaluate_predicate(&pred, &ctx));
    }

    /// AC6: data.address.city resolves to a nested field in ctx.data.
    #[test]
    fn value_ref_data_nested_field_resolves() {
        let address = rmpv::Value::Map(vec![(
            rmpv::Value::String("city".into()),
            rmpv::Value::String("Berlin".into()),
        )]);
        let data = make_map(vec![
            ("address", address),
            ("city", rmpv::Value::String("Berlin".into())),
        ]);
        let pred = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("city".to_string()),
            value_ref: Some("data.address.city".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(evaluate_predicate(&pred, &ctx));
    }

    /// AC7: unknown namespace (e.g., "env.DEBUG") causes predicate to return false.
    #[test]
    fn value_ref_unknown_namespace_returns_false() {
        let data = make_map(vec![("status", rmpv::Value::String("active".into()))]);
        let pred = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("status".to_string()),
            value_ref: Some("env.DEBUG".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(!evaluate_predicate(&pred, &ctx));
    }

    /// AC8: auth.id with ctx.auth = None causes predicate to return false.
    #[test]
    fn value_ref_auth_with_none_auth_returns_false() {
        let data = make_map(vec![("ownerId", rmpv::Value::String("user-42".into()))]);
        let pred = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("ownerId".to_string()),
            value_ref: Some("auth.id".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(!evaluate_predicate(&pred, &ctx));
    }

    // ---- Nested attribute dot-path tests (AC9) ----

    /// AC9: nested attribute "address.city" resolves for leaf comparison.
    #[test]
    fn nested_attribute_dot_path_leaf_comparison() {
        let address = rmpv::Value::Map(vec![(
            rmpv::Value::String("city".into()),
            rmpv::Value::String("Berlin".into()),
        )]);
        let data = make_map(vec![("address", address)]);
        let pred = leaf(
            PredicateOp::Eq,
            "address.city",
            rmpv::Value::String("Berlin".into()),
        );
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(evaluate_predicate(&pred, &ctx));
    }

    /// AC9: nested attribute "address.city" does not match for different value.
    #[test]
    fn nested_attribute_dot_path_leaf_no_match() {
        let address = rmpv::Value::Map(vec![(
            rmpv::Value::String("city".into()),
            rmpv::Value::String("Paris".into()),
        )]);
        let data = make_map(vec![("address", address)]);
        let pred = leaf(
            PredicateOp::Eq,
            "address.city",
            rmpv::Value::String("Berlin".into()),
        );
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(!evaluate_predicate(&pred, &ctx));
    }

    /// AC9: IsNull with nested attribute "address.city" returns true when field is nil.
    #[test]
    fn nested_attribute_is_null_nil_value() {
        let address =
            rmpv::Value::Map(vec![(rmpv::Value::String("city".into()), rmpv::Value::Nil)]);
        let data = make_map(vec![("address", address)]);
        let pred = PredicateNode {
            op: PredicateOp::IsNull,
            attribute: Some("address.city".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(evaluate_predicate(&pred, &ctx));
    }

    /// AC9: IsNull with nested attribute "address.city" returns false when field has a value.
    #[test]
    fn nested_attribute_is_null_with_value_returns_false() {
        let address = rmpv::Value::Map(vec![(
            rmpv::Value::String("city".into()),
            rmpv::Value::String("Berlin".into()),
        )]);
        let data = make_map(vec![("address", address)]);
        let pred = PredicateNode {
            op: PredicateOp::IsNull,
            attribute: Some("address.city".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(!evaluate_predicate(&pred, &ctx));
    }

    /// AC9: IsNotNull with nested attribute "address.city" returns true when field has a value.
    #[test]
    fn nested_attribute_is_not_null_with_value() {
        let address = rmpv::Value::Map(vec![(
            rmpv::Value::String("city".into()),
            rmpv::Value::String("Berlin".into()),
        )]);
        let data = make_map(vec![("address", address)]);
        let pred = PredicateNode {
            op: PredicateOp::IsNotNull,
            attribute: Some("address.city".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(evaluate_predicate(&pred, &ctx));
    }

    /// AC9: IsNull returns true when nested attribute path is absent.
    #[test]
    fn nested_attribute_is_null_missing_path_returns_true() {
        let address = rmpv::Value::Map(vec![(
            rmpv::Value::String("zip".into()),
            rmpv::Value::String("10115".into()),
        )]);
        let data = make_map(vec![("address", address)]);
        let pred = PredicateNode {
            op: PredicateOp::IsNull,
            attribute: Some("address.city".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(evaluate_predicate(&pred, &ctx));
    }

    /// value_ref takes precedence over value when both are set.
    #[test]
    fn value_ref_takes_precedence_over_value() {
        let auth = make_auth(vec![("id", rmpv::Value::String("user-42".into()))]);
        let data = make_map(vec![("ownerId", rmpv::Value::String("user-42".into()))]);
        // value is wrong, but value_ref is correct — value_ref should win
        let pred = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("ownerId".to_string()),
            value: Some(rmpv::Value::String("wrong-value".into())),
            value_ref: Some("auth.id".to_string()),
            ..Default::default()
        };
        let ctx = EvalContext {
            auth: Some(&auth),
            data: &data,
        };
        assert!(evaluate_predicate(&pred, &ctx));
    }

    /// EvalContext::data_only is backward-compatible (auth = None).
    #[test]
    fn eval_context_data_only_is_backward_compatible() {
        let data = make_map(vec![("score", rmpv::Value::Integer(100.into()))]);
        let pred = leaf(PredicateOp::Gte, "score", rmpv::Value::Integer(50.into()));
        // Passing via data_only — same behavior as legacy 2-arg call
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- contains semantics tests (bidirectional evaluate_in) ----

    #[test]
    fn contains_array_field_has_matching_string() {
        // data.tags is ["vip", "premium"]; checking if it contains "vip" -> true
        let tags = rmpv::Value::Array(vec![
            rmpv::Value::String("vip".into()),
            rmpv::Value::String("premium".into()),
        ]);
        let data = make_map(vec![("tags", tags)]);
        // contains uses PredicateOp::In with the scalar as value and the array field as attribute
        let pred = leaf(PredicateOp::In, "tags", rmpv::Value::String("vip".into()));
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn contains_array_field_does_not_have_scalar() {
        // data.tags is ["basic"]; checking if it contains "vip" -> false
        let tags = rmpv::Value::Array(vec![rmpv::Value::String("basic".into())]);
        let data = make_map(vec![("tags", tags)]);
        let pred = leaf(PredicateOp::In, "tags", rmpv::Value::String("vip".into()));
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn contains_array_field_has_matching_integer() {
        // data.scores is [1, 2, 3]; checking if it contains 2 -> true
        let scores = rmpv::Value::Array(vec![
            rmpv::Value::Integer(1.into()),
            rmpv::Value::Integer(2.into()),
            rmpv::Value::Integer(3.into()),
        ]);
        let data = make_map(vec![("scores", scores)]);
        let pred = leaf(PredicateOp::In, "scores", rmpv::Value::Integer(2.into()));
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn contains_empty_array_returns_false() {
        // data.tags is []; any scalar -> false
        let data = make_map(vec![("tags", rmpv::Value::Array(vec![]))]);
        let pred = leaf(PredicateOp::In, "tags", rmpv::Value::String("vip".into()));
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn contains_non_array_field_with_scalar_returns_false() {
        // data.role is "admin" (not an array); neither side is array -> false
        let data = make_map(vec![("role", rmpv::Value::String("admin".into()))]);
        let pred = leaf(PredicateOp::In, "role", rmpv::Value::String("admin".into()));
        // Neither actual (String) nor allowed_val (String) is an array, so false
        assert!(!evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    #[test]
    fn in_scalar_checked_against_array_unchanged() {
        // Existing scalar-in-array semantics still work: data.role in [admin, editor]
        let data = make_map(vec![("role", rmpv::Value::String("admin".into()))]);
        let pred = leaf(
            PredicateOp::In,
            "role",
            rmpv::Value::Array(vec![
                rmpv::Value::String("admin".into()),
                rmpv::Value::String("editor".into()),
            ]),
        );
        assert!(evaluate_predicate(&pred, &EvalContext::data_only(&data)));
    }

    // ---- auth-namespace null check tests (AC11, AC12) ----

    fn is_null_pred(attribute: &str) -> PredicateNode {
        PredicateNode {
            op: PredicateOp::IsNull,
            attribute: Some(attribute.to_string()),
            ..Default::default()
        }
    }

    fn is_not_null_pred(attribute: &str) -> PredicateNode {
        PredicateNode {
            op: PredicateOp::IsNotNull,
            attribute: Some(attribute.to_string()),
            ..Default::default()
        }
    }

    /// AC11: IsNull on bare "auth" returns true when ctx.auth is None.
    #[test]
    fn is_null_auth_returns_true_when_auth_none() {
        let data = make_map(vec![]);
        let pred = is_null_pred("auth");
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(evaluate_policy_condition(&pred, &ctx, false));
    }

    /// AC12: IsNull on bare "auth" returns false when ctx.auth is Some.
    #[test]
    fn is_null_auth_returns_false_when_auth_some() {
        let data = make_map(vec![]);
        let auth = make_auth(vec![("id", rmpv::Value::String("user1".into()))]);
        let pred = is_null_pred("auth");
        let ctx = EvalContext {
            auth: Some(&auth),
            data: &data,
        };
        assert!(!evaluate_policy_condition(&pred, &ctx, false));
    }

    /// IsNotNull on bare "auth" returns false when ctx.auth is None.
    #[test]
    fn is_not_null_auth_returns_false_when_auth_none() {
        let data = make_map(vec![]);
        let pred = is_not_null_pred("auth");
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(!evaluate_policy_condition(&pred, &ctx, false));
    }

    /// IsNotNull on bare "auth" returns true when ctx.auth is Some.
    #[test]
    fn is_not_null_auth_returns_true_when_auth_some() {
        let data = make_map(vec![]);
        let auth = make_auth(vec![("id", rmpv::Value::String("user1".into()))]);
        let pred = is_not_null_pred("auth");
        let ctx = EvalContext {
            auth: Some(&auth),
            data: &data,
        };
        assert!(evaluate_policy_condition(&pred, &ctx, false));
    }

    /// IsNull on "auth.id" returns false when auth has a non-nil "id" field.
    #[test]
    fn is_null_auth_field_returns_false_when_field_present() {
        let data = make_map(vec![]);
        let auth = make_auth(vec![("id", rmpv::Value::String("user1".into()))]);
        let pred = is_null_pred("auth.id");
        let ctx = EvalContext {
            auth: Some(&auth),
            data: &data,
        };
        assert!(!evaluate_policy_condition(&pred, &ctx, false));
    }

    /// IsNull on "auth.id" returns true when auth is missing the "id" field.
    #[test]
    fn is_null_auth_field_returns_true_when_field_absent() {
        let data = make_map(vec![]);
        let auth = make_auth(vec![]); // no id field
        let pred = is_null_pred("auth.id");
        let ctx = EvalContext {
            auth: Some(&auth),
            data: &data,
        };
        assert!(evaluate_policy_condition(&pred, &ctx, false));
    }

    /// IsNull on "auth.X" returns true when ctx.auth is None (no auth context at all).
    #[test]
    fn is_null_auth_field_returns_true_when_auth_none() {
        let data = make_map(vec![]);
        let pred = is_null_pred("auth.id");
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(evaluate_policy_condition(&pred, &ctx, false));
    }

    /// Round-trip: parse "data.public == true && auth == null" and evaluate with no auth.
    #[test]
    fn round_trip_public_and_auth_null() {
        use crate::service::policy::expr_parser::parse_permission_expr;
        let node = parse_permission_expr("data.public == true && auth == null")
            .expect("expression should parse");
        let data = make_map(vec![("public", rmpv::Value::Boolean(true))]);
        // No auth context — should be true (public == true AND auth == null).
        let ctx = EvalContext {
            auth: None,
            data: &data,
        };
        assert!(evaluate_policy_condition(&node, &ctx, false));
        // With auth context — should be false (auth is not null).
        let auth = make_auth(vec![("id", rmpv::Value::String("u1".into()))]);
        let ctx_with_auth = EvalContext {
            auth: Some(&auth),
            data: &data,
        };
        assert!(!evaluate_policy_condition(&node, &ctx_with_auth, false));
    }

    // ---- evaluate_contains_all tests ----

    fn arr(items: &[&str]) -> rmpv::Value {
        rmpv::Value::Array(
            items
                .iter()
                .map(|s| rmpv::Value::String((*s).into()))
                .collect(),
        )
    }

    /// AC5: containsAll true when data array has all expected elements.
    #[test]
    fn contains_all_true_subset() {
        let actual = arr(&["a", "b", "c"]);
        let expected = arr(&["a", "c"]);
        assert!(evaluate_contains_all(&actual, &expected));
    }

    /// AC5: containsAll false when expected has a missing element.
    #[test]
    fn contains_all_false_missing_element() {
        let actual = arr(&["a", "b", "c"]);
        let expected = arr(&["a", "d"]);
        assert!(!evaluate_contains_all(&actual, &expected));
    }

    /// Empty expected array returns true (vacuous truth).
    #[test]
    fn contains_all_empty_expected_returns_true() {
        let actual = arr(&["a", "b"]);
        let expected = rmpv::Value::Array(vec![]);
        assert!(evaluate_contains_all(&actual, &expected));
    }

    /// Non-array actual returns false (safe deny).
    #[test]
    fn contains_all_non_array_actual_returns_false() {
        let actual = rmpv::Value::String("not-an-array".into());
        let expected = arr(&["a"]);
        // AC9
        assert!(!evaluate_contains_all(&actual, &expected));
    }

    /// AC14: scalar RHS is treated as single-element array.
    #[test]
    fn contains_all_scalar_rhs_treated_as_array() {
        let actual = arr(&["admin", "editor"]);
        let expected = rmpv::Value::String("admin".into());
        assert!(evaluate_contains_all(&actual, &expected));

        let expected_miss = rmpv::Value::String("superuser".into());
        assert!(!evaluate_contains_all(&actual, &expected_miss));
    }

    // ---- evaluate_contains_any tests ----

    /// AC6: containsAny true when at least one element overlaps.
    #[test]
    fn contains_any_true_overlap() {
        let actual = arr(&["a", "b"]);
        let expected = arr(&["b", "x"]);
        assert!(evaluate_contains_any(&actual, &expected));
    }

    /// AC6: containsAny false when no overlap.
    #[test]
    fn contains_any_false_no_overlap() {
        let actual = arr(&["a", "b"]);
        let expected = arr(&["x", "y"]);
        assert!(!evaluate_contains_any(&actual, &expected));
    }

    /// Empty expected array returns false (no overlap possible).
    #[test]
    fn contains_any_empty_expected_returns_false() {
        let actual = arr(&["a", "b"]);
        let expected = rmpv::Value::Array(vec![]);
        assert!(!evaluate_contains_any(&actual, &expected));
    }

    /// Non-array actual returns false (safe deny).
    #[test]
    fn contains_any_non_array_actual_returns_false() {
        let actual = rmpv::Value::Integer(42.into());
        let expected = arr(&["a"]);
        assert!(!evaluate_contains_any(&actual, &expected));
    }

    /// Scalar RHS treated as single-element array.
    #[test]
    fn contains_any_scalar_rhs() {
        let actual = arr(&["editor", "viewer"]);
        let expected = rmpv::Value::String("editor".into());
        assert!(evaluate_contains_any(&actual, &expected));
    }

    // ---- evaluate_starts_with tests ----

    /// AC7: startsWith true for matching prefix.
    #[test]
    fn starts_with_true() {
        let actual = rmpv::Value::String("/public/docs".into());
        let prefix = rmpv::Value::String("/public".into());
        assert!(evaluate_starts_with(&actual, &prefix));
    }

    /// AC7: startsWith false for non-matching prefix.
    #[test]
    fn starts_with_false() {
        let actual = rmpv::Value::String("/private/docs".into());
        let prefix = rmpv::Value::String("/public".into());
        assert!(!evaluate_starts_with(&actual, &prefix));
    }

    /// AC10: non-string actual returns false (safe deny).
    #[test]
    fn starts_with_non_string_actual_returns_false() {
        let actual = rmpv::Value::Integer(42.into());
        let prefix = rmpv::Value::String("/public".into());
        assert!(!evaluate_starts_with(&actual, &prefix));
    }

    /// AC10: non-string prefix returns false (safe deny).
    #[test]
    fn starts_with_non_string_prefix_returns_false() {
        let actual = rmpv::Value::String("/public/docs".into());
        let prefix = rmpv::Value::Integer(42.into());
        assert!(!evaluate_starts_with(&actual, &prefix));
    }

    /// Case-sensitive: uppercase prefix does not match lowercase actual.
    #[test]
    fn starts_with_case_sensitive() {
        let actual = rmpv::Value::String("/public".into());
        let prefix = rmpv::Value::String("/PUBLIC".into());
        assert!(!evaluate_starts_with(&actual, &prefix));
    }

    // ---- evaluate_ends_with tests ----

    /// AC8: endsWith true for matching suffix.
    #[test]
    fn ends_with_true() {
        let actual = rmpv::Value::String("user@company.com".into());
        let suffix = rmpv::Value::String("@company.com".into());
        assert!(evaluate_ends_with(&actual, &suffix));
    }

    /// AC8: endsWith false for non-matching suffix.
    #[test]
    fn ends_with_false() {
        let actual = rmpv::Value::String("user@other.com".into());
        let suffix = rmpv::Value::String("@company.com".into());
        assert!(!evaluate_ends_with(&actual, &suffix));
    }

    /// AC10: non-string actual returns false (safe deny).
    #[test]
    fn ends_with_non_string_actual_returns_false() {
        let actual = rmpv::Value::Boolean(true);
        let suffix = rmpv::Value::String("@company.com".into());
        assert!(!evaluate_ends_with(&actual, &suffix));
    }

    /// Case-sensitive: uppercase suffix does not match lowercase actual.
    #[test]
    fn ends_with_case_sensitive() {
        let actual = rmpv::Value::String("user@company.com".into());
        let suffix = rmpv::Value::String("@COMPANY.COM".into());
        assert!(!evaluate_ends_with(&actual, &suffix));
    }

    // ---- NULL 3-valued logic (SQL semantics) ----

    /// `field != x` must exclude BOTH a present-null field and a missing field,
    /// while still including real, non-matching values. This is the core F4 fix:
    /// a comparison against NULL is UNKNOWN, so the row is excluded — and null is
    /// treated identically to missing. The pre-fix behavior (`null` passing `!= x`)
    /// would fail the `null` assertion below, making this a negative control.
    #[test]
    fn neq_against_null_and_missing_both_excluded() {
        let pred = leaf(
            PredicateOp::Neq,
            "status",
            rmpv::Value::String("archived".into()),
        );

        let data_null = make_map(vec![("status", rmpv::Value::Nil)]);
        let data_missing = make_map(vec![("other", rmpv::Value::Integer(1.into()))]);
        let data_active = make_map(vec![("status", rmpv::Value::String("active".into()))]);
        let data_archived = make_map(vec![("status", rmpv::Value::String("archived".into()))]);

        // NEW semantics: null excluded (was the leak), missing excluded (unchanged),
        // and both behave the same.
        assert!(
            !evaluate_predicate(&pred, &EvalContext::data_only(&data_null)),
            "present-null must be excluded by `!= archived` (3-VL); pre-fix leaked it"
        );
        assert!(
            !evaluate_predicate(&pred, &EvalContext::data_only(&data_missing)),
            "missing field must be excluded by `!= archived`"
        );
        // Negative controls on real values are unchanged.
        assert!(
            evaluate_predicate(&pred, &EvalContext::data_only(&data_active)),
            "control: a real non-matching value still passes `!= archived`"
        );
        assert!(
            !evaluate_predicate(&pred, &EvalContext::data_only(&data_archived)),
            "control: the matching value is still excluded by `!= archived`"
        );
    }

    /// `field = x` against null/missing is UNKNOWN → excluded (was already false
    /// for both, asserted here to lock the symmetry with Neq).
    #[test]
    fn eq_against_null_and_missing_both_excluded() {
        let pred = leaf(
            PredicateOp::Eq,
            "status",
            rmpv::Value::String("active".into()),
        );
        let data_null = make_map(vec![("status", rmpv::Value::Nil)]);
        let data_missing = make_map(vec![("other", rmpv::Value::Integer(1.into()))]);
        assert!(!evaluate_predicate(
            &pred,
            &EvalContext::data_only(&data_null)
        ));
        assert!(!evaluate_predicate(
            &pred,
            &EvalContext::data_only(&data_missing)
        ));
    }

    /// Ordered comparisons (Gt/Gte/Lt/Lte) against a null field are UNKNOWN →
    /// excluded, matching SQL 3-VL.
    #[test]
    fn ordered_comparisons_against_null_excluded() {
        let data_null = make_map(vec![("age", rmpv::Value::Nil)]);
        for op in [
            PredicateOp::Gt,
            PredicateOp::Gte,
            PredicateOp::Lt,
            PredicateOp::Lte,
        ] {
            let label = format!("{op:?}");
            let pred = leaf(op, "age", rmpv::Value::Integer(18.into()));
            assert!(
                !evaluate_predicate(&pred, &EvalContext::data_only(&data_null)),
                "{label} against a null field must be excluded (3-VL)"
            );
        }
    }

    /// `IS NULL` / `IS NOT NULL` are unaffected by the 3-VL guard: they remain the
    /// only operators that match null/absent fields.
    #[test]
    fn is_null_still_matches_null_and_missing() {
        let data_null = make_map(vec![("status", rmpv::Value::Nil)]);
        let data_missing = make_map(vec![("other", rmpv::Value::Integer(1.into()))]);
        let data_present = make_map(vec![("status", rmpv::Value::String("x".into()))]);

        let is_null = PredicateNode {
            op: PredicateOp::IsNull,
            attribute: Some("status".to_string()),
            ..Default::default()
        };
        assert!(evaluate_predicate(
            &is_null,
            &EvalContext::data_only(&data_null)
        ));
        assert!(evaluate_predicate(
            &is_null,
            &EvalContext::data_only(&data_missing)
        ));
        assert!(!evaluate_predicate(
            &is_null,
            &EvalContext::data_only(&data_present)
        ));
    }

    fn s(v: &str) -> rmpv::Value {
        rmpv::Value::String(v.into())
    }

    /// The `id` and `roles` of the principal as `PolicyEvaluator::evaluate`
    /// builds it; these tests read neither its `kind` nor its `tenant`.
    fn principal(id: &str, roles: &[&str]) -> rmpv::Value {
        make_map(vec![
            ("id", s(id)),
            (
                "roles",
                rmpv::Value::Array(roles.iter().map(|r| s(r)).collect()),
            ),
        ])
    }

    fn forged(inner: Vec<(&str, rmpv::Value)>) -> rmpv::Value {
        make_map(vec![("auth", make_map(inner))])
    }

    fn policy(
        node: &PredicateNode,
        auth: Option<&rmpv::Value>,
        data: &rmpv::Value,
        unknown: bool,
    ) -> bool {
        evaluate_policy_condition(node, &EvalContext { auth, data }, unknown)
    }

    #[test]
    fn policy_auth_attributes_read_the_principal_not_the_record() {
        let alice = principal("alice", &["user"]);
        let bob = principal("bob", &["user"]);
        let empty = make_map(vec![]);
        let forged_bob = forged(vec![("id", s("bob"))]);

        // Eq: a forged record does not make alice bob; bob needs no record field.
        let eq = leaf(PredicateOp::Eq, "auth.id", s("bob"));
        assert!(!policy(&eq, Some(&alice), &forged_bob, false));
        assert!(policy(&eq, Some(&bob), &empty, false));

        // Neq: inverted.
        let neq = leaf(PredicateOp::Neq, "auth.id", s("bob"));
        assert!(policy(&neq, Some(&alice), &forged_bob, false));
        assert!(!policy(&neq, Some(&bob), &empty, false));

        // Gt on an integer the principal does not carry is unknown; the record
        // value is never consulted, whatever it says.
        let gt = leaf(
            PredicateOp::Gt,
            "auth.level",
            rmpv::Value::Integer(1.into()),
        );
        let forged_level = forged(vec![("level", rmpv::Value::Integer(5.into()))]);
        assert!(!policy(&gt, Some(&alice), &forged_level, false));
        // Gt on a field the principal carries (string ordering).
        let gt_id = leaf(PredicateOp::Gt, "auth.id", s("aaa"));
        assert!(policy(
            &gt_id,
            Some(&bob),
            &forged(vec![("id", s("a"))]),
            false
        ));
        let a_principal = principal("a", &[]);
        assert!(!policy(
            &gt_id,
            Some(&a_principal),
            &forged(vec![("id", s("zzz"))]),
            false
        ));

        // Like.
        let like = leaf(PredicateOp::Like, "auth.id", s("bo%"));
        assert!(!policy(&like, Some(&alice), &forged_bob, false));
        assert!(policy(&like, Some(&bob), &empty, false));

        // JSON-shaped In on the principal's roles.
        let in_roles = leaf(PredicateOp::In, "auth.roles", s("admin"));
        let admin_roles = principal("carol", &["admin"]);
        assert!(policy(&in_roles, Some(&admin_roles), &empty, false));
        let forged_roles = forged(vec![("roles", rmpv::Value::Array(vec![s("admin")]))]);
        assert!(!policy(&in_roles, Some(&alice), &forged_roles, false));

        // Bare `auth` compares the principal map, never the record field `auth`.
        let bare = leaf(PredicateOp::Eq, "auth", s("x"));
        assert!(!policy(
            &bare,
            Some(&alice),
            &make_map(vec![("auth", s("x"))]),
            false
        ));

        // auth.X == auth.Y: both sides from the principal, the record is ignored.
        let both = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("auth.id".to_string()),
            value_ref: Some("auth.id".to_string()),
            ..Default::default()
        };
        assert!(policy(
            &both,
            Some(&alice),
            &forged(vec![("id", s("zzz"))]),
            false
        ));

        // A field the principal does not carry is unknown, in both polarities.
        let tenant = leaf(PredicateOp::Eq, "auth.tenant", s("x"));
        let forged_tenant = forged(vec![("tenant", s("x"))]);
        assert!(!policy(&tenant, Some(&alice), &forged_tenant, false));
        assert!(policy(&tenant, Some(&alice), &forged_tenant, true));
        let nested = leaf(PredicateOp::Eq, "auth.a.b", rmpv::Value::Integer(1.into()));
        let forged_nested = forged(vec![(
            "a",
            make_map(vec![("b", rmpv::Value::Integer(1.into()))]),
        )]);
        assert!(!policy(&nested, Some(&alice), &forged_nested, false));
        assert!(policy(&nested, Some(&alice), &forged_nested, true));

        // A leaf with no attribute and an unresolved auth value_ref is unknown.
        let ref_only = PredicateNode {
            op: PredicateOp::Eq,
            value_ref: Some("auth.id".to_string()),
            ..Default::default()
        };
        assert!(!policy(&ref_only, None, &empty, false));
        assert!(policy(&ref_only, None, &empty, true));

        // Not flips the unknown value for its child, so Not(unknown) is unknown.
        let not_tenant = combinator(PredicateOp::Not, vec![tenant.clone()]);
        assert!(!policy(&not_tenant, Some(&alice), &empty, false));
        assert!(policy(&not_tenant, Some(&alice), &empty, true));
    }

    #[test]
    fn query_predicates_still_read_auth_paths_from_the_record() {
        let node = leaf(PredicateOp::Eq, "auth.id", s("bob"));
        let forged_bob = forged(vec![("id", s("bob"))]);
        assert!(evaluate_predicate(
            &node,
            &EvalContext::data_only(&forged_bob)
        ));
        assert!(!evaluate_predicate(
            &node,
            &EvalContext::data_only(&make_map(vec![]))
        ));

        // A principal present in the context does not change a query's reading.
        let bob = principal("bob", &[]);
        let empty = make_map(vec![]);
        assert!(!evaluate_predicate(
            &node,
            &EvalContext {
                auth: Some(&bob),
                data: &empty
            }
        ));

        let by_ref = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("ownerId".to_string()),
            value_ref: Some("auth.id".to_string()),
            ..Default::default()
        };
        let owned = make_map(vec![("ownerId", s("bob"))]);
        assert!(!evaluate_predicate(
            &by_ref,
            &EvalContext::data_only(&owned)
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn policy_resource_fields_read_the_resource_not_the_record() {
        let on = |node: &PredicateNode,
                  auth: Option<&rmpv::Value>,
                  data: &rmpv::Value,
                  resource: &rmpv::Value,
                  unknown: bool| {
            evaluate_policy_condition_on(node, &EvalContext { auth, data }, unknown, resource)
        };
        let resource = |map: &str, key: Option<&str>| {
            let mut fields = vec![("map", s(map))];
            if let Some(key) = key {
                fields.push(("key", s(key)));
            }
            make_map(fields)
        };
        let empty = make_map(vec![]);
        let alice = principal("alice", &[]);
        let bob = principal("bob", &[]);

        // resource.key == auth.id: the key, not a record field, decides.
        let own_key = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("resource.key".to_string()),
            value_ref: Some("auth.id".to_string()),
            ..Default::default()
        };
        let forged_key = make_map(vec![("resource", make_map(vec![("key", s("bob"))]))]);
        assert!(on(
            &own_key,
            Some(&alice),
            &empty,
            &resource("m", Some("alice")),
            false
        ));
        assert!(!on(
            &own_key,
            Some(&bob),
            &forged_key,
            &resource("m", Some("alice")),
            false
        ));
        // The same as a value_ref.
        let own_key_ref = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("auth.id".to_string()),
            value_ref: Some("resource.key".to_string()),
            ..Default::default()
        };
        assert!(on(
            &own_key_ref,
            Some(&alice),
            &empty,
            &resource("m", Some("alice")),
            false
        ));
        assert!(!on(
            &own_key_ref,
            Some(&bob),
            &forged_key,
            &resource("m", Some("alice")),
            false
        ));

        // resource.map is the evaluated map, whatever the record says.
        let map_m = leaf(PredicateOp::Eq, "resource.map", s("m"));
        let forged_map = make_map(vec![("resource", make_map(vec![("map", s("m"))]))]);
        assert!(!on(
            &map_m,
            Some(&alice),
            &forged_map,
            &resource("n", None),
            false
        ));
        assert!(on(
            &map_m,
            Some(&alice),
            &empty,
            &resource("m", None),
            false
        ));

        // Keyless: resource.key is unknown in both polarities, forged or not.
        let key_k = leaf(PredicateOp::Eq, "resource.key", s("k"));
        let key_not_k = leaf(PredicateOp::Neq, "resource.key", s("k"));
        let forged_k = make_map(vec![("resource", make_map(vec![("key", s("k"))]))]);
        assert!(!on(
            &key_k,
            Some(&alice),
            &forged_k,
            &resource("m", None),
            false
        ));
        assert!(on(
            &key_not_k,
            Some(&alice),
            &empty,
            &resource("m", None),
            true
        ));

        // Null checks read the resource: a keyless op has a null key.
        let null = |op: PredicateOp, attribute: &str| PredicateNode {
            op,
            attribute: Some(attribute.to_string()),
            ..Default::default()
        };
        let key_set = null(PredicateOp::IsNotNull, "resource.key");
        let key_unset = null(PredicateOp::IsNull, "resource.key");
        assert!(!on(
            &key_set,
            Some(&alice),
            &forged_k,
            &resource("m", None),
            false
        ));
        assert!(on(
            &key_unset,
            Some(&alice),
            &forged_k,
            &resource("m", None),
            false
        ));
        assert!(on(
            &key_set,
            Some(&alice),
            &empty,
            &resource("m", Some("k")),
            false
        ));
        assert!(!on(
            &key_unset,
            Some(&alice),
            &empty,
            &resource("m", Some("k")),
            true
        ));
        // Any other resource field is unknown, also in a null check.
        let to_set = null(PredicateOp::IsNotNull, "resource.to");
        let forged_to = make_map(vec![("resource", make_map(vec![("to", s("x"))]))]);
        assert!(!on(
            &to_set,
            Some(&alice),
            &forged_to,
            &resource("m", None),
            false
        ));
        assert!(on(
            &to_set,
            Some(&alice),
            &empty,
            &resource("m", None),
            true
        ));

        // Query scope: resource.map is a record path.
        assert!(evaluate_predicate(
            &map_m,
            &EvalContext::data_only(&forged_map)
        ));
        assert!(!evaluate_predicate(&map_m, &EvalContext::data_only(&empty)));
        assert!(evaluate_predicate(
            &key_set,
            &EvalContext::data_only(&forged_k)
        ));
    }

    // ---- Generated: policy verdicts never read record fields named `auth` ----

    use proptest::strategy::{Just, Strategy};

    /// The `auth` value `PolicyEvaluator::evaluate_key` builds from a
    /// principal: `id`, `roles`, `kind`, then `tenant` only when present.
    fn auth_value(principal: &topgun_core::Principal) -> rmpv::Value {
        let mut fields = vec![
            ("id", s(&principal.id)),
            (
                "roles",
                rmpv::Value::Array(principal.roles.iter().map(|r| s(r)).collect()),
            ),
            ("kind", s(principal.kind.as_str())),
        ];
        if let Some(tenant) = &principal.tenant {
            fields.push(("tenant", s(tenant)));
        }
        make_map(fields)
    }

    /// The resource `evaluate_key` builds: `map`, then `key` when present.
    fn resource_value(map: &str, key: Option<&str>) -> rmpv::Value {
        let mut fields = vec![("map", s(map))];
        if let Some(key) = key {
            fields.push(("key", s(key)));
        }
        make_map(fields)
    }

    /// Strings shared by principals, records and literals, so comparisons
    /// meet equal values on both sides.
    const STRING_POOL: [&str; 9] = [
        "alice", "bob", "x", "admin", "user", "guest", "acme", "m", "k",
    ];

    fn gen_pool_string() -> impl Strategy<Value = String> {
        proptest::sample::select(STRING_POOL.to_vec()).prop_map(str::to_string)
    }

    fn gen_scalar() -> impl Strategy<Value = rmpv::Value> {
        proptest::prop_oneof![
            3 => gen_pool_string().prop_map(|v| s(&v)),
            2 => (0..=5_i64).prop_map(|n| rmpv::Value::Integer(n.into())),
            1 => proptest::bool::ANY.prop_map(rmpv::Value::Boolean),
            1 => Just(rmpv::Value::Nil),
        ]
    }

    fn gen_literal_value() -> impl Strategy<Value = rmpv::Value> {
        proptest::prop_oneof![
            4 => gen_scalar(),
            1 => proptest::collection::vec(gen_scalar(), 0..=2).prop_map(rmpv::Value::Array),
        ]
    }

    const ATTRIBUTES: [&str; 14] = [
        "auth",
        "auth.id",
        "auth.roles",
        "auth.kind",
        "auth.tenant",
        "auth.level",
        "auth.id.x",
        "ownerId",
        "role",
        "level",
        "public",
        "resource.map",
        "resource.key",
        "resource.to",
    ];

    /// `data` names the whole record by definition, and so the generated
    /// `auth` field with it; it is not an `auth` reference, so the invariant
    /// says nothing about it.
    fn names_the_whole_record(value_ref: &str) -> bool {
        value_ref == "data"
    }

    /// The `value_ref` `data.auth…` of a JSON condition is accepted and reads
    /// the record: the stated limit of TG-AUTHZ-002.
    fn is_the_stated_data_auth_limit(value_ref: &str) -> bool {
        value_ref == "data.auth" || value_ref.starts_with("data.auth.")
    }

    /// The `value_ref` pool, with the excluded forms listed and filtered out
    /// so their exclusion is explicit.
    fn value_refs() -> Vec<&'static str> {
        [
            "auth",
            "auth.id",
            "auth.roles",
            "auth.tenant",
            "auth.level",
            "data.ownerId",
            "data.role",
            "resource.map",
            "resource.key",
            "foo.bar",
            "data",
            "data.auth",
            "data.auth.id",
        ]
        .into_iter()
        .filter(|r| !names_the_whole_record(r) && !is_the_stated_data_auth_limit(r))
        .collect()
    }

    fn gen_leaf() -> impl Strategy<Value = PredicateNode> {
        // Eq and Neq weighted up: they decide on most value pairs, where an
        // ordered or pattern comparison of unrelated values is just false.
        let op = proptest::prop_oneof![
            5 => proptest::sample::select(vec![PredicateOp::Eq, PredicateOp::Neq]),
            3 => proptest::sample::select(vec![
                PredicateOp::Gt,
                PredicateOp::Gte,
                PredicateOp::Lt,
                PredicateOp::Lte,
                PredicateOp::Like,
                PredicateOp::In,
                PredicateOp::Between,
                PredicateOp::ContainsAll,
                PredicateOp::ContainsAny,
                PredicateOp::StartsWith,
                PredicateOp::EndsWith,
            ]),
            2 => proptest::sample::select(vec![PredicateOp::IsNull, PredicateOp::IsNotNull]),
        ];
        // Weighted toward the `auth` attributes, the half of the pool the
        // invariant is about.
        let attribute = proptest::prop_oneof![
            12 => proptest::sample::select(ATTRIBUTES[..7].to_vec()).prop_map(|a| Some(a.to_string())),
            4 => proptest::sample::select(ATTRIBUTES[7..].to_vec()).prop_map(|a| Some(a.to_string())),
            1 => Just(None),
        ];
        let side = proptest::prop_oneof![
            4 => gen_literal_value().prop_map(|v| (Some(v), None)),
            1 => proptest::sample::select(value_refs()).prop_map(|r| (None, Some(r.to_string()))),
        ];
        (op, attribute, side).prop_map(|(op, attribute, (value, value_ref))| PredicateNode {
            op,
            attribute,
            value,
            value_ref,
            children: None,
        })
    }

    /// Mostly a lone leaf, whose verdict no sibling masks; else a tree.
    fn gen_condition() -> impl Strategy<Value = PredicateNode> {
        let tree = gen_leaf().prop_recursive(3, 8, 2, |inner| {
            proptest::prop_oneof![
                proptest::collection::vec(inner.clone(), 0..=3)
                    .prop_map(|children| combinator(PredicateOp::And, children)),
                proptest::collection::vec(inner.clone(), 0..=3)
                    .prop_map(|children| combinator(PredicateOp::Or, children)),
                proptest::collection::vec(inner, 0..=1)
                    .prop_map(|children| combinator(PredicateOp::Not, children)),
            ]
        });
        proptest::prop_oneof![8 => gen_leaf(), 1 => tree]
    }

    fn gen_auth_principal() -> impl Strategy<Value = Option<topgun_core::Principal>> {
        let principal = (
            proptest::sample::select(vec!["alice", "bob", "x"]),
            proptest::sample::subsequence(vec!["user", "admin", "editor"], 0..=2),
            proptest::bool::ANY,
            proptest::option::of(proptest::sample::select(vec!["acme", "x"])),
        )
            .prop_map(|(id, roles, guest, tenant)| topgun_core::Principal {
                id: id.to_string(),
                roles: roles.into_iter().map(str::to_string).collect(),
                tenant: tenant.map(str::to_string),
                kind: if guest {
                    topgun_core::types::PrincipalKind::Guest
                } else {
                    topgun_core::types::PrincipalKind::User
                },
            });
        proptest::prop_oneof![1 => Just(None), 5 => principal.prop_map(Some)]
    }

    /// The part of a record a forger controls under the name `auth`: the
    /// top-level `auth` field and the flat keys `auth.id` / `auth.tenant`.
    fn gen_forged_auth() -> impl Strategy<Value = Vec<(String, rmpv::Value)>> {
        let id_value = proptest::prop_oneof![
            3 => gen_literal_value(),
            1 => gen_literal_value().prop_map(|x| make_map(vec![("x", x)])),
        ];
        // Mostly three or four fields, so a leaf's field is usually there.
        let names = proptest::prop_oneof![
            1 => proptest::sample::subsequence(vec!["id", "roles", "kind", "tenant", "level"], 0..=4),
            2 => proptest::sample::subsequence(vec!["id", "roles", "kind", "tenant", "level"], 3..=4),
        ];
        let auth_map = (
            names,
            id_value,
            proptest::collection::vec(gen_literal_value(), 4),
        )
            .prop_map(|(names, id, mut values)| {
                make_map(
                    names
                        .into_iter()
                        .map(|name| {
                            let value = if name == "id" {
                                id.clone()
                            } else {
                                values.pop().unwrap_or(rmpv::Value::Nil)
                            };
                            (name, value)
                        })
                        .collect(),
                )
            });
        let auth = proptest::prop_oneof![
            1 => Just(None),
            1 => Just(Some(rmpv::Value::Nil)),
            1 => gen_pool_string().prop_map(|v| Some(s(&v))),
            1 => (0..=5_i64).prop_map(|n| Some(rmpv::Value::Integer(n.into()))),
            8 => auth_map.prop_map(Some),
        ];
        (
            auth,
            proptest::option::of(gen_pool_string()),
            proptest::option::of(gen_pool_string()),
        )
            .prop_map(|(auth, flat_id, flat_tenant)| {
                let mut fields = Vec::new();
                if let Some(auth) = auth {
                    fields.push(("auth".to_string(), auth));
                }
                if let Some(id) = flat_id {
                    fields.push(("auth.id".to_string(), s(&id)));
                }
                if let Some(tenant) = flat_tenant {
                    fields.push(("auth.tenant".to_string(), s(&tenant)));
                }
                fields
            })
    }

    fn gen_base_record() -> impl Strategy<Value = Vec<(String, rmpv::Value)>> {
        (
            proptest::sample::subsequence(vec!["ownerId", "role", "level", "public"], 0..=4),
            proptest::collection::vec(gen_literal_value(), 4),
        )
            .prop_map(|(names, values)| {
                names
                    .into_iter()
                    .zip(values)
                    .map(|(name, value)| (name.to_string(), value))
                    .collect()
            })
    }

    fn record(base: &[(String, rmpv::Value)], forged: &[(String, rmpv::Value)]) -> rmpv::Value {
        rmpv::Value::Map(
            base.iter()
                .chain(forged)
                .map(|(k, v)| (s(k), v.clone()))
                .collect(),
        )
    }

    fn has_auth_null_check(node: &PredicateNode) -> bool {
        let here = matches!(node.op, PredicateOp::IsNull | PredicateOp::IsNotNull)
            && node.attribute.as_deref().is_some_and(is_auth_ref);
        here || node.children.iter().flatten().any(has_auth_null_check)
    }

    /// TG-AUTHZ-002 over generated condition trees: two records that differ
    /// only in what they hold under the name `auth` get the same policy
    /// verdict, for either `unknown` polarity and either resource shape, on
    /// the entry `evaluate_key` uses.
    #[test]
    fn policy_verdict_is_invariant_under_record_fields_named_auth() {
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
        use std::cell::Cell;

        let verdicts_true = Cell::new(0_u32);
        let verdicts_false = Cell::new(0_u32);
        let query_scope_differs = Cell::new(0_u32);
        let auth_null_checks = Cell::new(0_u32);
        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 4096,
                failure_persistence: None,
                ..Config::default()
            },
            TestRng::deterministic_rng(RngAlgorithm::ChaCha),
        );
        let case = (
            gen_condition(),
            gen_auth_principal(),
            gen_base_record(),
            gen_forged_auth(),
            gen_forged_auth(),
        );
        runner
            .run(&case, |(condition, principal, base, forged_1, forged_2)| {
                let auth = principal.as_ref().map(auth_value);
                let r1 = record(&base, &forged_1);
                let r2 = record(&base, &forged_2);
                let ctx_1 = EvalContext {
                    auth: auth.as_ref(),
                    data: &r1,
                };
                let ctx_2 = EvalContext {
                    auth: auth.as_ref(),
                    data: &r2,
                };
                for resource in [resource_value("m", None), resource_value("m", Some("k"))] {
                    for unknown in [false, true] {
                        let v1 = evaluate_policy_condition_on(&condition, &ctx_1, unknown, &resource);
                        let v2 = evaluate_policy_condition_on(&condition, &ctx_2, unknown, &resource);
                        proptest::prop_assert_eq!(
                            v1,
                            v2,
                            "condition {:?}, principal {:?}, R1 {:?}, R2 {:?}, unknown {}, resource {:?}",
                            condition,
                            principal,
                            r1,
                            r2,
                            unknown,
                            resource
                        );
                    }
                }

                let verdict = evaluate_policy_condition_on(
                    &condition,
                    &ctx_1,
                    false,
                    &resource_value("m", Some("k")),
                );
                let counter = if verdict { &verdicts_true } else { &verdicts_false };
                counter.set(counter.get() + 1);
                if evaluate_predicate(&condition, &ctx_1) != evaluate_predicate(&condition, &ctx_2) {
                    query_scope_differs.set(query_scope_differs.get() + 1);
                }
                if has_auth_null_check(&condition) {
                    auth_null_checks.set(auth_null_checks.get() + 1);
                }
                Ok(())
            })
            .unwrap_or_else(|failure| panic!("{failure}"));

        // Read only after a green run, in which nothing was shrunk, so each
        // counts generated cases.
        let counts = (
            verdicts_true.get(),
            verdicts_false.get(),
            query_scope_differs.get(),
            auth_null_checks.get(),
        );
        eprintln!("true, false, query scope differs, auth null checks: {counts:?}");
        assert!(counts.0 >= 400, "true verdicts: {counts:?}");
        assert!(counts.1 >= 400, "false verdicts: {counts:?}");
        assert!(
            counts.2 >= 200,
            "record fields named auth a query sees: {counts:?}"
        );
        assert!(counts.3 >= 100, "null checks on auth: {counts:?}");
    }

    // ---- Generated: a malformed node opens nothing ----

    /// Stands for a node a test puts in later.
    const HOLE: &str = "a hole";

    /// `tree` with its hole number `at` filled by `one`, and every other by `rest`.
    fn filled(
        tree: &PredicateNode,
        at: usize,
        one: &PredicateNode,
        rest: &PredicateNode,
        met: &mut usize,
    ) -> PredicateNode {
        if tree.attribute.as_deref() == Some(HOLE) {
            *met += 1;
            return if *met == at + 1 { one } else { rest }.clone();
        }
        PredicateNode {
            children: tree.children.as_ref().map(|children| {
                (children.iter())
                    .map(|child| filled(child, at, one, rest, met))
                    .collect()
            }),
            ..tree.clone()
        }
    }

    /// TG-AUTHZ-003 over generated condition trees: whichever of the two a
    /// malformed node was meant to be, an allow that matches also matches with a
    /// true and with a false in its place, and a deny that does not apply does
    /// not apply with either.
    #[test]
    fn a_malformed_node_never_decides_for_access() {
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
        use std::cell::Cell;

        let allows_matched = Cell::new(0_u32);
        let denies_spared = Cell::new(0_u32);
        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 4096,
                failure_persistence: None,
                ..Config::default()
            },
            TestRng::deterministic_rng(RngAlgorithm::ChaCha),
        );
        let tree = proptest::prop_oneof![
            2 => gen_leaf(),
            1 => Just(leaf(PredicateOp::Eq, HOLE, rmpv::Value::Nil)),
        ]
        .prop_recursive(4, 12, 3, |inner| {
            proptest::prop_oneof![
                proptest::collection::vec(inner.clone(), 1..=3)
                    .prop_map(|children| combinator(PredicateOp::And, children)),
                proptest::collection::vec(inner.clone(), 1..=3)
                    .prop_map(|children| combinator(PredicateOp::Or, children)),
                inner.prop_map(|child| combinator(PredicateOp::Not, vec![child])),
            ]
        });
        let malformed: Vec<PredicateNode> = agreement_tests::malformed_examples()
            .into_iter()
            .map(|(_, node)| node)
            .collect();
        let case = (
            tree,
            proptest::sample::select(malformed),
            gen_auth_principal(),
            gen_base_record(),
        );
        let constants = [PredicateOp::And, PredicateOp::Or].map(|op| combinator(op, vec![]));
        runner
            .run(&case, |(tree, malformed, principal, base)| {
                let auth = principal.as_ref().map(auth_value);
                let data = record(&base, &[]);
                let ctx = EvalContext {
                    auth: auth.as_ref(),
                    data: &data,
                };
                let resource = resource_value("m", Some("k"));
                let verdict = |condition: &PredicateNode, unknown| {
                    evaluate_policy_condition_on(condition, &ctx, unknown, &resource)
                };
                let mut holes = 0;
                let condition = filled(&tree, 0, &malformed, &malformed, &mut holes);
                if holes == 0 {
                    return Ok(());
                }
                for (unknown, count) in [(false, &allows_matched), (true, &denies_spared)] {
                    // An allow that does not match and a deny that applies open nothing.
                    if verdict(&condition, unknown) == unknown {
                        continue;
                    }
                    count.set(count.get() + 1);
                    for (hole, constant) in
                        (0..holes).flat_map(|hole| constants.iter().map(move |c| (hole, c)))
                    {
                        let meant = filled(&tree, hole, constant, &malformed, &mut 0);
                        proptest::prop_assert_eq!(
                            verdict(&meant, unknown),
                            !unknown,
                            "unknown {}, {:?} for hole {} of {:?}",
                            unknown,
                            constant.op,
                            hole,
                            condition
                        );
                    }
                }
                Ok(())
            })
            .unwrap_or_else(|failure| panic!("{failure}"));
        let counts = (allows_matched.get(), denies_spared.get());
        eprintln!("allows matched, denies spared: {counts:?}");
        assert!(counts.0 >= 100 && counts.1 >= 100, "{counts:?}");
    }

    // ---- Generated: no record shown opens nothing ----

    fn asks_a_record(node: &PredicateNode) -> bool {
        let of_record = |name: &str| ["ownerId", "role", "level", "public"].contains(&name);
        node.attribute.as_deref().is_some_and(of_record)
            || (node.value_ref.as_deref())
                .and_then(|reference| reference.strip_prefix("data."))
                .is_some_and(of_record)
            || node.children.iter().flatten().any(asks_a_record)
    }

    /// TG-AUTHZ-003 over generated condition trees: an allow that matches where no
    /// record is shown matches whatever the record is, and a deny that does not
    /// apply there applies to none.
    #[test]
    fn a_record_that_is_not_shown_never_decides_for_access() {
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
        use std::cell::Cell;

        let allows_matched = Cell::new(0_u32);
        let denies_spared = Cell::new(0_u32);
        let on_a_record = Cell::new(0_u32);
        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 4096,
                failure_persistence: None,
                ..Config::default()
            },
            TestRng::deterministic_rng(RngAlgorithm::ChaCha),
        );
        let case = (
            gen_condition(),
            gen_auth_principal(),
            proptest::collection::vec(gen_base_record(), 6),
        );
        runner
            .run(&case, |(condition, principal, records)| {
                let auth = principal.as_ref().map(auth_value);
                let resource = resource_value("m", Some("k"));
                let verdict = |data: &rmpv::Value, unknown| {
                    let ctx = EvalContext {
                        auth: auth.as_ref(),
                        data,
                    };
                    evaluate_policy_condition_on(&condition, &ctx, unknown, &resource)
                };
                if asks_a_record(&condition) {
                    on_a_record.set(on_a_record.get() + 1);
                }
                for (unknown, count) in [(false, &allows_matched), (true, &denies_spared)] {
                    // An allow that does not match and a deny that applies open nothing.
                    if verdict(&rmpv::Value::Nil, unknown) == unknown {
                        continue;
                    }
                    count.set(count.get() + 1);
                    for data in &records {
                        let data = record(data, &[]);
                        proptest::prop_assert_eq!(
                            verdict(&data, unknown),
                            !unknown,
                            "unknown {}, {:?} on {:?}",
                            unknown,
                            condition,
                            data
                        );
                    }
                }
                Ok(())
            })
            .unwrap_or_else(|failure| panic!("{failure}"));
        let counts = (allows_matched.get(), denies_spared.get(), on_a_record.get());
        eprintln!("allows matched, denies spared, on a record field: {counts:?}");
        assert!(
            counts.0 >= 100 && counts.1 >= 100 && counts.2 >= 100,
            "{counts:?}"
        );
    }

    #[test]
    fn the_store_of_patterns_displaces_one_for_one() {
        let patterns = Patterns::default();
        for i in 0..1_000 {
            patterns.get(&format!("p{i}"));
        }
        let held: Vec<String> = patterns.0.iter().map(|p| p.key().clone()).collect();
        assert_eq!(held.len(), 256);
        patterns.get("another");
        assert!(patterns.0.contains_key("another"));
        let left = held.iter().filter(|p| patterns.0.contains_key(*p));
        assert_eq!(left.count(), 255);
    }

    // ---- Pinned inputs of the generated `auth` property ----

    fn policy_verdict(
        condition: &PredicateNode,
        auth: Option<&rmpv::Value>,
        data: &rmpv::Value,
    ) -> bool {
        evaluate_policy_condition_on(
            condition,
            &EvalContext { auth, data },
            false,
            &resource_value("m", None),
        )
    }

    #[test]
    fn a_field_the_principal_lacks_is_null_whatever_the_record_holds_under_auth() {
        // TG-AUTHZ-002: `auth.level` is decided from the principal alone; a
        // record's own `auth.level` never stands in for the missing field.
        let condition = leaf(PredicateOp::IsNull, "auth.level", s("alice"));
        let alice = auth_value(&topgun_core::Principal {
            id: "alice".to_string(),
            roles: Vec::new(),
            tenant: None,
            kind: topgun_core::types::PrincipalKind::User,
        });
        let forged = make_map(vec![("auth", make_map(vec![("level", s("alice"))]))]);
        assert!(policy_verdict(&condition, Some(&alice), &forged));
    }

    #[test]
    fn no_principal_is_null_auth_whatever_the_record_holds_under_auth() {
        // TG-AUTHZ-002: bare `auth == null` asks whether there is a
        // principal; a record field `auth` does not answer it.
        let condition = leaf(PredicateOp::IsNull, "auth", s("alice"));
        let forged = make_map(vec![("auth", rmpv::Value::Nil)]);
        assert!(policy_verdict(&condition, None, &forged));
    }

    #[test]
    fn no_principal_makes_every_auth_field_null_whatever_the_record_holds() {
        // TG-AUTHZ-002: without a principal `auth.roles` is null; the
        // record's `auth.roles` is never read in its place.
        let condition = leaf(PredicateOp::IsNull, "auth.roles", s("alice"));
        let forged = make_map(vec![("auth", make_map(vec![("roles", s("alice"))]))]);
        assert!(policy_verdict(&condition, None, &forged));
    }

    // ---- The patterns of a client's predicate (TG-PRED-001) ----

    fn regex(pattern: &str) -> PredicateNode {
        leaf(PredicateOp::Regex, "t", s(pattern))
    }

    fn like(pattern: &str) -> PredicateNode {
        leaf(PredicateOp::Like, "t", s(pattern))
    }

    fn accepted(predicate: &PredicateNode) -> bool {
        QueryPatterns::compile_now(predicate).is_some()
    }

    #[test]
    fn a_predicate_has_two_mebibytes_for_its_patterns_in_equal_shares() {
        let or = |children| combinator(PredicateOp::Or, children);
        let many = |n: usize| (0..n).map(|n| regex(&format!("^{n}"))).collect::<Vec<_>>();
        let free = [many(32), vec![regex("^7"), regex("text"), regex("more")]].concat();
        let emails: Vec<_> = (0..10)
            .map(|n| regex(&format!(r"\w+@\w+\.\w+{n}")))
            .collect();
        // As long as `len` says, but little is compiled of it.
        let commented = |len: usize| regex(&format!("{:c<len$}", "(?x)a.#"));
        for good in [
            regex(r"\w{40}"),
            // The same pattern again takes no share of its own.
            or(vec![regex(r"\w{40}"), regex(r"\w{40}")]),
            // Nor does one that is searched as text.
            or(vec![regex(r"\w{40}"), regex(&r"a\.".repeat(500_000))]),
            or(emails.clone()),
            like("%machine learning%"),
            or(many(32)),
            or(free),
            commented(8 * 1024),
        ] {
            assert!(accepted(&good));
        }
        for bad in [
            or(vec![regex(r"\w{40}"), regex("^a")]),
            or([emails, vec![regex(r"\w{10}")]].concat()),
            regex(r"\w{400}"),
            regex("("),
            like(&"_".repeat(4_000)),
            commented(8 * 1024 + 1),
            or(many(33)),
            or([many(32), vec![like("7%")]].concat()),
        ] {
            assert!(!accepted(&bad));
            assert!(!accepted(&combinator(PredicateOp::Not, vec![bad.clone()])));
            // Evaluated all the same, it shows no record.
            let data = make_map(vec![("t", s(&"a".repeat(4_000)))]);
            let not = combinator(PredicateOp::Not, vec![bad]);
            assert!(!evaluate_predicate(&not, &EvalContext::data_only(&data)));
        }
    }

    /// A pattern that each record names would be compiled for each record.
    #[test]
    fn a_pattern_named_by_a_reference_is_refused_in_a_query() {
        for (op, refused) in [
            (PredicateOp::Regex, true),
            (PredicateOp::Like, true),
            (PredicateOp::Eq, false),
        ] {
            let mut node = leaf(op, "t", s("a"));
            node.value_ref = Some("data.p".to_string());
            assert_eq!(!accepted(&node), refused, "{node:?}");
            let nested = combinator(PredicateOp::Not, vec![node.clone()]);
            assert_eq!(!accepted(&nested), refused, "{node:?}");
        }
    }

    /// The first answer and the updates of a query compile with other limits.
    #[test]
    fn a_pattern_has_one_size_whatever_its_limit() {
        for text in ["abc", r"\w+", "%machine learning%", r"\w{40}"] {
            let like = text.starts_with('%');
            let pattern = Pattern { like, text };
            let size = |limit| Some(pattern.compile(limit, &Arc::default())?.size);
            let whole = size(MAX_PATTERN_BYTES).expect("compiles");
            println!(
                "{text}: {whole}, up to {} bytes of text",
                MAX_RECORD_COST / whole as u64
            );
            assert_eq!(size(MAX_PATTERN_BYTES - 90_000), Some(whole), "{text}");
            assert_eq!(size(MAX_PATTERN_BYTES * 2), Some(whole), "{text}");
            assert_eq!(size(60_000).unwrap_or(whole), whole, "{text}");
        }
    }

    /// Patterns whose matching takes much memory, `n` of them, and a text.
    fn hoarders(n: usize) -> (Vec<String>, String) {
        let patterns = (0..n).map(|n| format!(r"\w+@\w+[a-f]\w+{n}"));
        (patterns.collect(), "ab@cd ".repeat(100))
    }

    /// Runs `work` on eight threads at the same moment.
    fn together(work: impl Fn() + Sync) {
        let gate = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    gate.wait();
                    work();
                });
            }
        });
    }

    fn kept(budget: &CacheBudget) -> usize {
        budget.kept.load(Ordering::Relaxed)
    }

    fn counted(pattern: &ClientPattern) -> usize {
        pattern.spare.lock().len() * pattern.cache
    }

    /// A one-shot scan matches a record at a time, on whatever thread.
    #[test]
    fn the_patterns_of_a_scan_and_their_caches_stay_below_32_mebibytes() {
        // No more of these fit into the size of one predicate.
        let (large, text) = hoarders(13);
        let states = (0..MAX_PATTERNS).map(|n| format!("[01]*1[01]{{850}}[a-f]{n}"));
        let bits = "0110100110010110".repeat(100);
        for (sources, text) in [(large, text), (states.collect(), bits)] {
            let leaves = sources.iter().map(|pattern| regex(pattern)).collect();
            let predicate = combinator(PredicateOp::Or, leaves);
            let patterns = QueryPatterns::compile_now(&predicate).expect("accepted");
            let data = make_map(vec![("t", s(&text))]);
            for _ in 0..12 {
                std::thread::scope(|scope| {
                    scope.spawn(|| assert!(!patterns.matches(&predicate, None, &data)));
                });
            }
            let held: Vec<_> = patterns.compiled[0].values().collect();
            assert!(
                held.iter().all(|held| held.spare.lock().len() == 1),
                "one for each"
            );
            let caches = held.iter().map(|held| counted(held)).sum::<usize>();
            assert_eq!(kept(&patterns.budget), caches);
            let all = patterns.bytes() + caches;
            assert!(all < 32 * 1024 * 1024, "{all}");
            assert!(
                !patterns.budget.was_full(),
                "a predicate has room for all of its own"
            );
            patterns.drop_caches();
            assert_eq!(kept(&patterns.budget), 0);
        }
    }

    /// Two matches never share a cache. One without room in the budget goes with its
    /// match, and so does one whose match panicked, with its bytes.
    #[test]
    fn a_cache_is_used_by_one_match_and_dropped_without_room_or_when_broken() {
        let budget = Arc::default();
        let small = ClientPattern::compile(r"\d+-\w+$", MAX_PATTERN_BYTES, &budget).unwrap();
        together(|| {
            for _ in 0..200 {
                assert!(small.is_match("no 12-word"));
                assert!(!small.is_match("no 12 word"));
            }
        });
        assert!((1..=8).contains(&small.spare.lock().len()));
        assert_eq!(kept(&budget), counted(&small));

        small.drop_caches();
        assert!(small.is_match("12-word"));
        assert_eq!(kept(&budget), small.cache);
        let broken = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            small.is_match(PANICKING_TEXT)
        }));
        assert!(broken.is_err());
        assert_eq!((small.spare.lock().len(), kept(&budget)), (0, 0));
        assert!(small.is_match("12-word"));
        assert_eq!(kept(&budget), small.cache);
        drop(small);
        assert_eq!(kept(&budget), 0);

        let none = Arc::new(CacheBudget::of(1_000));
        let small = ClientPattern::compile("ab.d", MAX_PATTERN_BYTES, &none).unwrap();
        assert!(!none.was_full());
        assert!(small.is_match("abcd"));
        assert_eq!((small.spare.lock().len(), kept(&none)), (0, 0));
        assert!(none.was_full());
        assert!(!none.was_full(), "told once");
    }

    /// A pattern with many groups that needs one of the slow matchers: the automaton
    /// gives up at a `\b` beside a letter that is not ASCII.
    fn with_groups(times: usize) -> String {
        format!(r"\b\w{}[0-9]", "()".repeat(times))
    }

    /// The groups of a pattern are not asked for, so a cache holds nothing for them. The
    /// matcher does not tell the stack of the backtracker, so only its setting is asked
    /// for; what it would take is seen by `count_alloc_the_charge_covers_a_cache` alone,
    /// which is run by hand.
    #[test]
    fn a_cache_keeps_nothing_for_the_groups_of_a_pattern() {
        let budget = Arc::default();
        let pattern = with_groups(1_000);
        let pattern = ClientPattern::compile(&pattern, MAX_PATTERN_BYTES, &budget).unwrap();
        assert!(!pattern.regex.get_config().get_backtrack());
        // Of up to 128 bytes, and longer: with the backtracker each would have a slow
        // matcher of its own.
        for times in [30, 600] {
            assert!(!pattern.is_match(&"é ".repeat(times)));
            assert!(pattern.is_match(&format!("{}é7", "é ".repeat(times))));
            let told = pattern.spare.lock()[0].memory_usage();
            assert!(told <= pattern.cache, "{told} of {}", pattern.cache);
        }
    }

    /// A pattern whose states alone would fill the cache is matched without the lazy
    /// automaton; a small one keeps it. The reverse automaton counts too: a pattern
    /// bounded by anchors has far more states backwards (`TG-PRED-001`).
    #[test]
    fn a_pattern_whose_states_fill_the_cache_has_no_lazy_automaton() {
        for (source, text, lazy) in [
            (r"\w{4}", "aaaa".to_string(), true),
            (r"^\w{10}$", "a".repeat(10), false),
            (r"\w{40}", "a".repeat(40), false),
        ] {
            let pattern =
                ClientPattern::compile(source, MAX_PATTERN_BYTES, &Arc::default()).unwrap();
            assert_eq!(pattern.regex.get_config().get_hybrid(), lazy, "{source}");
            assert!(pattern.is_match(&text), "{source}");
        }
        // The branches have their room beside the most a cache is given otherwise.
        let words = r"^\w+ \w+ \w+ \w+ \w+ \w+$";
        let pattern = ClientPattern::compile(words, MAX_PATTERN_BYTES, &Arc::default()).unwrap();
        let config = pattern.regex.get_config();
        assert!(config.get_hybrid());
        assert!(config.get_hybrid_cache_capacity() > *MATCH_CACHE_BYTES.end());
    }

    /// The automata of the words a pattern stands for are not held to its share, so one
    /// pattern or a predicate of them is bounded by what is compiled.
    #[test]
    fn the_words_of_patterns_are_limited_with_what_is_compiled() {
        let compile = |text: &str| ClientPattern::compile(text, MAX_PATTERN_BYTES, &Arc::default());
        assert!(compile(&standing_for_words(250)).is_none());
        let each = |n: usize| format!("{}{n}", standing_for_words(75));
        let one = compile(&each(1)).expect("accepted").bytes();
        assert!((2 * 1024 * 1024..MAX_COMPILED).contains(&one), "{one}");
        let or = |n| combinator(PredicateOp::Or, (0..n).map(|n| regex(&each(n))).collect());
        let fit = MAX_PREDICATE_COMPILED / one;
        assert!(accepted(&or(fit)));
        assert!(!accepted(&or(fit + 1)));
    }

    /// Lets eight threads ask `store` for `sources` in turn, each on `text` with four
    /// matches at the same moment, and gives the most it held by its own count.
    fn ask_for_all(store: &LivePatterns, sources: &[String], text: &str) -> usize {
        let (most, next) = (AtomicUsize::new(0), AtomicUsize::new(0));
        together(|| {
            while let Some(text_of) = sources.get(next.fetch_add(1, Ordering::Relaxed)) {
                let pattern = Pattern {
                    like: false,
                    text: text_of,
                };
                let held = store.get(pattern).expect("compiles");
                let mut caches = Vec::new();
                for _ in 0..4 {
                    caches.push(std::mem::take(&mut *held.spare.lock()));
                    held.is_match(text);
                }
                held.spare.lock().extend(caches.into_iter().flatten());
                let charged = store.held.lock().charged;
                most.fetch_max(charged + kept(&store.budget), Ordering::Relaxed);
            }
        });
        most.into_inner()
    }

    /// The live queries have 40 MiB for their compiled patterns and 56 for the caches
    /// that are kept; a thread that matches meanwhile adds one at the most.
    #[test]
    fn the_live_queries_and_their_caches_stay_below_128_mebibytes() {
        let store = LivePatterns::default();
        let (patterns, text) = hoarders(300);
        let most = ask_for_all(&store, &patterns, &text);
        assert!(
            most > 56 * 1024 * 1024,
            "the caches never filled up: {most}"
        );
        assert!(most <= 96 * 1024 * 1024, "{most}");
        let held = store.held.lock();
        let caches = held.by_pattern[0]
            .values()
            .map(|held| counted(&held.compiled))
            .sum::<usize>();
        assert_eq!(kept(&store.budget), caches);
        assert!(caches > 0, "dropped once, not each time");
        // The most one cache takes, of the largest pattern there is.
        let largest = Pattern {
            like: false,
            text: "[01]{29000}",
        };
        let one = largest
            .compile(MAX_PATTERN_BYTES, &Arc::default())
            .unwrap()
            .cache;
        assert!(16 * one <= 32 * 1024 * 1024, "{one} for each of 16 lanes");
        // One that may need more for a match is refused, though little is compiled of it.
        let compile = |text| ClientPattern::compile(text, MAX_PATTERN_BYTES, &Arc::default());
        assert!(compile("a{30000}").is_some());
        assert!(compile("a{40000}").is_none());
    }

    #[cfg(feature = "count-alloc")]
    fn live_bytes() -> usize {
        let stats = stats_alloc::INSTRUMENTED_SYSTEM.stats();
        stats
            .bytes_allocated
            .saturating_sub(stats.bytes_deallocated)
    }

    #[cfg(feature = "count-alloc")]
    #[allow(clippy::cast_precision_loss)]
    fn mib(bytes: usize) -> f64 {
        bytes as f64 / 1_048_576.0
    }

    #[cfg(feature = "count-alloc")]
    fn random_texts() -> [String; 3] {
        let mut state = 1_u32;
        ["01", "aéя1文 x_٣", "abcdefgh"].map(|letters| {
            let letters: Vec<char> = letters.chars().collect();
            let mut letter = || {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                letters[state as usize / 65_536 % letters.len()]
            };
            (0..20_000).map(|_| letter()).collect()
        })
    }

    /// The first `len` bytes of `text`, or a few less.
    #[cfg(feature = "count-alloc")]
    fn start(text: &str, len: usize) -> &str {
        let mut ends = (0..=len.min(text.len())).rev();
        &text[..ends.find(|at| text.is_char_boundary(*at)).unwrap_or(0)]
    }

    /// The most that was live while `work` ran, above what was before.
    #[cfg(feature = "count-alloc")]
    fn most(work: &dyn Fn()) -> usize {
        let (before, most, done) = (live_bytes(), AtomicUsize::new(0), AtomicBool::new(false));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    most.fetch_max(live_bytes().saturating_sub(before), Ordering::Relaxed);
                    std::thread::sleep(Duration::from_micros(50));
                }
            });
            // Also when it fails, or the scope would wait for ever.
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
            done.store(true, Ordering::Relaxed);
            ended.unwrap_or_else(|failure| std::panic::resume_unwind(failure));
        });
        most.into_inner()
    }

    /// What is counted is not less than what the allocator gives: the matcher's own
    /// figures do not say it.
    ///
    /// A local allocation proof, not a CI guard: CI never enables `count-alloc`, and
    /// the counters are process-global, so it is meaningful only when run alone and
    /// single-threaded:
    /// `cargo test --release -p topgun-server --lib --features count-alloc -- --ignored --test-threads=1 count_alloc_`
    #[cfg(feature = "count-alloc")]
    #[test]
    #[ignore = "local allocation proof: run single-threaded under count-alloc"]
    fn count_alloc_the_charge_covers_a_cache() {
        let texts = random_texts();
        let families = [
            "[01]*1[01]{N}[a-f]7",
            "(?:[01]*1[01]{N}a|0[01]{N}b)",
            "(?i)[a-h]*b[a-h]{N}$",
            r"\w{N}$",
            r"\w*\d\w{N}[!-~]$",
            r"(?:\pL\d?|\s){N}$",
            r"^(?i).*[a0].{N}$",
            r"(?:\w+ ){N}zz",
            r"\w+N",
            "x1.*N",
            "^(?i).*machine learningN.*$",
            r"\d{4}-\d{2}-N",
        ];
        let sizes = [1, 4, 12, 20, 40, 100, 400, 904, 2_000, 7_000, 20_000];
        let mut sources: Vec<String> = (families.iter())
            .flat_map(|family| sizes.map(|n| family.replace('N', &n.to_string())))
            .collect();
        sources.extend([20, 100, 1_000, 4_000].map(with_groups));
        sources.push(format!(r"\b{}z", r"(\w)".repeat(20)));
        sources.extend(
            [100, 1_000, 3_000, 7_000].map(|n| format!(r"\b\w(?:(?:b??){{{n}}}[^~\s])*[!-9]")),
        );
        // An inner literal builds a third automaton (the core backwards): a `\w` with a
        // much larger form backwards, beside a `\b`.
        sources.push(r"\b\w{40} machine \w{40}\b".to_string());
        sources.push(r"(?i)\b\w{30} learning \w{30}\b".to_string());
        sources.extend([25, 50, 75].map(standing_for_words));
        let slow = ["é ".repeat(10_000), format!("é{}", "c".repeat(20_000))];
        let (mut worst, mut worst_compiled) = (0.0_f64, 0.0_f64);
        for source in sources {
            let budget = Arc::new(CacheBudget::of(usize::MAX));
            drop(ClientPattern::compile(&source, MAX_PATTERN_BYTES, &budget));
            let before = live_bytes();
            let Some(pattern) = ClientPattern::compile(&source, MAX_PATTERN_BYTES, &budget) else {
                continue;
            };
            let compiled = live_bytes() - before;
            #[allow(clippy::cast_precision_loss)]
            let part = |given: usize, counted: usize| given as f64 / counted as f64;
            worst_compiled = worst_compiled.max(part(compiled, pattern.bytes()));
            assert!(compiled <= pattern.bytes(), "{source}: {compiled} compiled");
            for len in [72, 100, 600, 1_800, 9_000, 20_000, 300] {
                for text in texts.iter().chain(&slow) {
                    pattern.is_match(start(text, len));
                    let given = live_bytes() - before - compiled;
                    worst = worst.max(part(given, pattern.cache));
                    assert!(
                        given <= pattern.cache,
                        "{} … on {len}: {given} of {}",
                        start(&source, 40),
                        pattern.cache
                    );
                }
            }
        }
        println!("count_alloc: the fullest cache takes {worst:.2} of its charge, the fullest pattern {worst_compiled:.2}");
    }

    /// What reading a pattern takes for a moment, most for one that is then refused. Run
    /// it as the one above.
    #[cfg(feature = "count-alloc")]
    #[test]
    #[ignore = "local allocation proof: run single-threaded under count-alloc"]
    fn count_alloc_reading_a_pattern_has_a_bound() {
        // Without case the classes are folded, before a limit of the size is looked at.
        let parts = [
            r"\w", r"\W", r"\d", r"\D", r"\s", r"\S", r"\b", r"\pL", r"\PL", r"[\w]", r"[^\w]",
            r"[\W\d]", "[^a]", "[!-~]", "()", "(a)", "a|", "a?", "k", "é", ".",
        ];
        for (case, part) in ["", "(?i)"]
            .iter()
            .flat_map(|case| parts.map(|part| (case, part)))
        {
            let source = format!("{case}{}", part.repeat((MAX_PATTERN_TEXT - 4) / part.len()));
            let peak = (0..5).map(|_| {
                most(&|| {
                    drop(ClientPattern::compile(
                        &source,
                        MAX_PATTERN_BYTES,
                        &Arc::default(),
                    ));
                })
            });
            let peak = peak.max().unwrap_or_default();
            println!(
                "count_alloc: reading 8 KiB of {case}{part} takes {:.1} MiB",
                mib(peak)
            );
            assert!(peak <= 256 * 1024 * 1024, "{case}{part}: {peak}");
        }
    }

    /// The bounds of `TG-PRED-001` (e) in what the allocator gave, asked again and again
    /// while the matches run, for the patterns whose caches grow most. Run it as the
    /// one above.
    #[cfg(feature = "count-alloc")]
    #[test]
    #[ignore = "local allocation proof: run single-threaded under count-alloc"]
    fn count_alloc_a_scan_and_the_live_queries_keep_their_bounds() {
        const MIB: usize = 1024 * 1024;
        let texts = random_texts();
        let families = [
            "[01]*1[01]{100}[a-f]N",
            "[01]*1[01]{40}[a-f]N",
            "[01]*1[01]{850}[a-f]N",
            r"\w+@\w+[a-f]\w+N",
            r"\w{4}N$",
            r"\w*\d\w[!-~]N$",
            r"(?:\pL\d?|\s){3}N$",
            "x1.*N",
            "N[a-h]{850}",
            "N[01]*1[01]{28000}",
            r"N\w{39}",
        ];
        let (mut scan, mut shared, mut store) = (0, 0, 0);
        for family in families {
            let sources: Vec<String> = (0..2_048)
                .map(|n| family.replace('N', &format!("{n:04}")))
                .collect();
            let or = |some: &[String]| {
                combinator(PredicateOp::Or, some.iter().map(|one| regex(one)).collect())
            };
            // As many in one predicate as its size allows.
            let each = (1..=MAX_PATTERNS)
                .rev()
                .find(|each| QueryPatterns::compile_now(&or(&sources[..*each])).is_some())
                .expect("one fits");
            let rows: Vec<_> = (texts.iter())
                .flat_map(|text| {
                    [72, 1_960, 4_000].map(|len| make_map(vec![("t", s(start(text, len)))]))
                })
                .collect();
            let predicates: Vec<_> = sources.chunks(each).take(64).map(or).collect();

            let one = most(&|| {
                let patterns = QueryPatterns::compile_now(&predicates[0]).expect("accepted");
                for row in rows.iter().chain(&rows) {
                    patterns.matches(&predicates[0], None, row);
                }
            });
            // As the notifier fills and runs a scan that live hybrid searches share.
            let many = most(&|| {
                let (budget, mut taken, mut bytes) = (Arc::default(), Vec::new(), 0);
                for predicate in &predicates {
                    let mut patterns = QueryPatterns {
                        budget: Arc::clone(&budget),
                        ..QueryPatterns::default()
                    };
                    let (sources, share) = patterns_of(predicate).expect("accepted");
                    for source in sources {
                        patterns.add(source, share).expect("compiles");
                    }
                    bytes += patterns.bytes();
                    taken.push((predicate, patterns));
                    if bytes >= crate::service::domain::search::MAX_SCAN_PATTERN_BYTES {
                        break;
                    }
                }
                for row in &rows {
                    for (predicate, patterns) in &taken {
                        if patterns.lack_room() {
                            for (_, patterns) in &taken {
                                patterns.drop_caches();
                            }
                        }
                        patterns.matches(predicate, None, row);
                    }
                }
            });
            // 64 live queries of 32 patterns each, whose writes 16 threads judge.
            let live = most(&|| {
                let (store, next) = (LivePatterns::default(), AtomicUsize::new(0));
                std::thread::scope(|scope| {
                    for _ in 0..16 {
                        scope.spawn(|| loop {
                            let at = next.fetch_add(1, Ordering::Relaxed);
                            if at >= 3 * predicates.len() {
                                break;
                            }
                            let ctx = EvalContext::data_only(&rows[at % rows.len()]);
                            let predicate = &predicates[at % predicates.len()];
                            evaluate_query(predicate, &ctx, None, &|pattern| store.get(pattern));
                        });
                    }
                });
            });
            println!(
                "count_alloc: {family}, {each} in each: a scan {:.1} MiB, a shared one {:.1}, 64 live queries {:.1}",
                mib(one), mib(many), mib(live)
            );
            (scan, shared, store) = (scan.max(one), shared.max(many), store.max(live));
        }
        assert!(scan <= 32 * MIB, "{scan}");
        assert!(shared <= 32 * MIB, "{shared}");
        assert!(store <= 128 * MIB, "{store}");
    }

    #[test]
    fn a_text_too_long_for_its_pattern_leaves_the_record_out() {
        let not = |child| combinator(PredicateOp::Not, vec![child]);
        let or = |children| combinator(PredicateOp::Or, children);
        let and = |children| combinator(PredicateOp::And, children);
        let word = regex(r"\w+");
        let there = leaf(PredicateOp::Eq, "k", s("v"));
        let row = |len: usize| {
            let text = s(&format!("{} word", "-".repeat(len)));
            make_map(vec![("t", text), ("k", s("v"))])
        };
        let shows = |predicate: &PredicateNode, len| {
            let query = Query {
                predicate: Some(predicate.clone()),
                ..Query::default()
            };
            let first = evaluate_predicate(predicate, &EvalContext::data_only(&row(len)));
            assert_eq!(
                matches_query(&query, None, &row(len)),
                first,
                "{predicate:?}"
            );
            first
        };
        assert!(shows(&word, 50_000));
        for hidden in [
            word.clone(),
            not(word.clone()),
            not(not(word.clone())),
            and(vec![word.clone(), there.clone()]),
            not(or(vec![word.clone(), not(there.clone())])),
        ] {
            assert!(!shows(&hidden, 200_000), "{hidden:?}");
        }
        // What is known decides.
        assert!(shows(&or(vec![word.clone(), there.clone()]), 200_000));
        assert!(shows(&not(and(vec![word.clone(), not(there)])), 200_000));
        // Written out, the class is some hundred times smaller.
        assert!(shows(&regex("[A-Za-z]+"), 200_000));
        assert!(shows(&regex("word"), 2_000_000));
    }

    /// The limit is a sum over the leaves that are matched: with one for each, a
    /// predicate of a thousand leaves would hold its thread for minutes.
    #[test]
    fn the_leaves_of_a_predicate_share_the_limit_of_a_record() {
        let or = |leaves: &[&PredicateNode]| {
            let children = leaves.iter().copied().cloned().collect();
            combinator(PredicateOp::Or, children)
        };
        let matches = |predicate: &PredicateNode, data: &rmpv::Value| {
            evaluate_predicate(predicate, &EvalContext::data_only(data))
        };
        let data = make_map(vec![("t", s(&format!("{} word", "-".repeat(120_000))))]);
        let (absent, there) = (regex(r"\w+@"), regex(r"\w+"));
        assert!(matches(
            &or(&[&absent, &there]),
            &make_map(vec![("t", s("- word"))])
        ));
        assert!(matches(&there, &data));
        assert!(!matches(&or(&[&absent, &there]), &data));

        // A text that is searched counts too: 128 times for one of 2 MiB.
        let data = make_map(vec![("t", s(&"a".repeat(2 * 1024 * 1024)))]);
        let (absent, there) = (regex("b"), regex("a"));
        for (searched, expected) in [(127, true), (128, false)] {
            let mut leaves = vec![&absent; searched];
            leaves.push(&there);
            assert_eq!(matches(&or(&leaves), &data), expected, "after {searched}");
        }
    }

    #[test]
    fn the_store_of_the_live_queries_is_bounded_by_size() {
        fn hold(store: &LivePatterns, text: &str) {
            assert!(store.get(Pattern { like: false, text }).is_some());
        }
        let has =
            |store: &LivePatterns, text: &str| store.held.lock().by_pattern[0].contains_key(text);
        let store = LivePatterns::default();
        hold(&store, "^used$");
        let names: Vec<String> = (0..10_000).map(|n| format!("^{n:04}")).collect();
        for name in &names {
            hold(&store, name);
            hold(&store, "^used$");
        }
        let held = store.held.lock().by_pattern[0].len();
        assert_eq!(held, 2_560, "one at 16 KiB each");
        assert!(has(&store, "^used$"));
        assert!(names[10_000 - 2_559..].iter().all(|name| has(&store, name)));

        // One of 2 MiB takes the place of some 170 of these, those used longest ago.
        hold(&store, r"\w{40}");
        assert!(!has(&store, &names[10_000 - 2_559]));
        assert!(has(&store, &names[9_999]) && has(&store, "^used$"));
        assert!(store.held.lock().charged <= LivePatterns::MAX_BYTES);

        // A long text of which little is compiled is charged for its length.
        for n in 0..3_000 {
            hold(&store, &format!("(?x)^{n}#{}", "c".repeat(8_000)));
        }
        let held = store.held.lock().by_pattern[0].len();
        assert!((1..=2_300).contains(&held), "{held}");
    }

    #[test]
    fn the_store_of_the_policies_holds_no_pattern_of_a_client() {
        let predicate = regex("^only of a client$");
        let data = make_map(vec![("t", s("only of a client"))]);
        assert!(evaluate_predicate(
            &predicate,
            &EvalContext::data_only(&data)
        ));
        let query = Query {
            predicate: Some(predicate),
            ..Query::default()
        };
        assert!(matches_query(&query, None, &data));
        assert!(!PATTERNS.0.contains_key("^only of a client$"));
    }

    /// TG-AUTHZ-003: a pattern that a policy takes from the record is a client's. Too
    /// large, or on a text too long for it, it is unknown, as one that does not
    /// compile: an allow does not apply and a deny does, also under `not`. One of the
    /// policy itself is matched.
    #[test]
    fn a_pattern_a_policy_takes_from_the_record_has_the_limits_of_a_client() {
        let word = format!("{} word", "-".repeat(200_000));
        let short = "a word".to_string();
        let large = "_".repeat(4_000);
        for (op, pattern, text, verdict) in [
            (PredicateOp::Regex, r"\w+$", &short, Some(true)),
            (PredicateOp::Regex, r"\d+$", &short, Some(false)),
            (PredicateOp::Regex, r"[a-z]+$", &word, Some(true)),
            (PredicateOp::Regex, r"\w+$", &word, None),
            (PredicateOp::Regex, r"\w{400}", &short, None),
            (PredicateOp::Regex, "(", &short, None),
            (PredicateOp::Like, "%WORD", &short, Some(true)),
            (PredicateOp::Like, &large, &short, None),
        ] {
            let mut named = leaf(op.clone(), "t", rmpv::Value::Nil);
            (named.value, named.value_ref) = (None, Some("data.p".to_string()));
            let not = combinator(PredicateOp::Not, vec![named.clone()]);
            let data = make_map(vec![("t", s(text)), ("p", s(pattern))]);
            let case = format!("{op:?} of {} on {}", pattern.len(), text.len());
            for denies in [false, true] {
                let applies = |condition| policy(condition, None, &data, denies);
                assert_eq!(
                    applies(&named),
                    verdict.unwrap_or(denies),
                    "{case}, {denies}"
                );
                let negated = verdict.map_or(denies, |found| !found);
                assert_eq!(applies(&not), negated, "not {case}, {denies}");
            }
        }
        let own = regex(r"\w+$");
        let data = make_map(vec![("t", s(&word))]);
        for denies in [false, true] {
            assert!(policy(&own, None, &data, denies));
        }
    }

    /// Its limit holds in a release build only, so the gate runs it by name.
    #[test]
    #[ignore = "a release build, by name"]
    fn the_costliest_patterns_take_less_than_a_second_for_a_record() {
        // Random bits, so that the states of the matcher do not repeat.
        let mut state = 1_u32;
        let bits: String = (0..2_000_000)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                if state >> 31 == 1 {
                    '1'
                } else {
                    '0'
                }
            })
            .collect();
        let costly = |n: usize| format!("[01]*1[01]{{{n}}}x");
        // The same with classes of many ranges, on a text of all of them.
        let wide = |n: usize| format!(r"\w*\d\w{{{n}}}!");
        let mixed: String = (bits.chars().take(100_000))
            .map(|bit| if bit == '1' { '\u{0661}' } else { '\u{0451}' })
            .collect();
        for (costly, text_of, len, times) in [
            (&costly as &dyn Fn(usize) -> String, &bits, 16 * 1024, 1),
            (&costly as &dyn Fn(usize) -> String, &bits, 256 * 1024, 1),
            (&costly as &dyn Fn(usize) -> String, &bits, 2_000_000, 1),
            (
                &costly as &dyn Fn(usize) -> String,
                &bits,
                256 * 1024,
                1_000,
            ),
            (&wide, &mixed, 3 * 1024, 1),
            (&wide, &mixed, 16 * 1024, 1),
            (&wide, &mixed, 64 * 1024, 1),
        ] {
            let fits = |n: &usize| {
                let text = &costly(*n);
                let compiled =
                    Pattern { like: false, text }.compile(MAX_PATTERN_BYTES, &Arc::default());
                compiled.is_some_and(|c| cost(c.size, &text_of[..len]) <= MAX_RECORD_COST)
            };
            let sizes: Vec<usize> = (1..30_000).collect();
            let n = sizes.partition_point(fits);
            // Matched, and not found, so that `not` of it shows the record.
            let once = combinator(PredicateOp::Not, vec![regex(&costly(n))]);
            let all = combinator(PredicateOp::Or, vec![regex(&costly(n)); times]);
            let predicate = if times == 1 { &once } else { &all };
            let data = make_map(vec![("t", s(&text_of[..len]))]);
            let patterns = QueryPatterns::compile_now(predicate).expect("accepted");
            let started = std::time::Instant::now();
            assert_eq!(patterns.matches(predicate, None, &data), times == 1);
            let took = started.elapsed();
            println!("{times} times n = {n} on {len} bytes: {took:?}");
            assert!(took.as_secs() < 1, "{took:?}");
        }
    }

    /// Prints what a record costs a predicate with one ordinary pattern: in a scan, and
    /// for 1 to 500 live queries with patterns of their own on ten threads.
    #[test]
    #[ignore = "a measurement in a release build, by name"]
    #[allow(clippy::cast_precision_loss, clippy::cast_lossless)]
    fn the_time_to_match_ordinary_patterns() {
        let base = "The quick brown fox jumps over 13 lazy dogs near the Größe of Київ. ";
        let texts = [
            "a machine learning course for the 2026-12-28, mail ann.smith@example.org".to_string(),
            base.repeat(15),
        ];
        let line = |what: &str, mut ns: Vec<f64>| {
            ns.sort_by(f64::total_cmp);
            println!(
                "{what} | mean {:.0} median {:.0} longest {:.0}",
                ns.iter().sum::<f64>() / ns.len() as f64,
                ns[ns.len() / 2],
                ns[ns.len() - 1]
            );
        };
        let words: Vec<String> = (0..300).map(|n| format!("w{}x", n * 7_919)).collect();
        let leaves = [
            like("%machine learning%"),
            like("john%"),
            regex("x1.*"),
            regex("[0-9]+"),
            regex(r"^.*@gmail\.com$"),
            regex(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}"),
            regex(r"\d{4}-\d{2}-\d{2}"),
            regex(r"\w+@\w+\.\w+"),
            regex(r"\p{L}+ \p{L}+$"),
            regex("^(draft|review|done)$"),
            regex(r"\w+\s+\w+\s+\w+ zz"),
            regex(r"^\w+ \w+ \w+ \w+ \w+ \w+"),
            regex(r"^\w{40}$"),
            like(&"_".repeat(72)),
            like(&"_".repeat(500)),
            regex(&words.join("|")),
            regex(&format!("(?i)^({})$", words.join("|"))),
        ];
        for leaf in &leaves {
            let patterns = QueryPatterns::compile_now(leaf).expect("accepted");
            for text in &texts {
                let data = make_map(vec![("t", s(text))]);
                let rounds = (0..25).map(|_| {
                    let started = std::time::Instant::now();
                    for _ in 0..400 {
                        std::hint::black_box(patterns.matches(leaf, None, &data));
                    }
                    started.elapsed().as_nanos() as f64 / 400.0
                });
                let name = leaf.value.as_ref().and_then(rmpv::Value::as_str).unwrap();
                line(
                    &format!("scan, ns a record | {name:.60} | {} bytes", text.len()),
                    rounds.collect(),
                );
            }
        }
        for count in [1, 10, 100, 500] {
            for (kind, part) in [("like", ""), ("words", r"\w+ ")] {
                let queries: Vec<Query> = (0..count)
                    .map(|n| Query {
                        predicate: Some(if part.is_empty() {
                            like(&format!("%lazy {kind}{count}x{n}%"))
                        } else {
                            regex(&format!(r"{part}{kind}{count}x{n}$"))
                        }),
                        ..Query::default()
                    })
                    .collect();
                let data = make_map(vec![("t", s(&texts[0]))]);
                for state in ["first", "then"] {
                    let times = std::sync::Mutex::new(Vec::new());
                    std::thread::scope(|scope| {
                        for _ in 0..10 {
                            scope.spawn(|| {
                                for _ in 0..if state == "first" { 1 } else { 20 } {
                                    let started = std::time::Instant::now();
                                    for query in &queries {
                                        std::hint::black_box(matches_query(query, None, &data));
                                    }
                                    let ns = started.elapsed().as_nanos() as f64 / count as f64;
                                    times.lock().unwrap().push(ns);
                                }
                            });
                        }
                    });
                    line(
                        &format!(
                            "live, ns a record and query, {count} of {kind}, 10 threads, {state}"
                        ),
                        times.into_inner().unwrap(),
                    );
                }
            }
        }
    }

    /// Prints what compiling costs at the limits.
    #[test]
    #[ignore = "a measurement in a release build, by name"]
    fn the_time_to_compile_patterns() {
        let time = |what: &str, predicate: &PredicateNode| {
            let mut ms: Vec<f64> = (0..15)
                .map(|_| {
                    let started = std::time::Instant::now();
                    let compiled = QueryPatterns::compile_now(predicate);
                    let ms = started.elapsed().as_secs_f64() * 1e3;
                    drop(compiled);
                    ms
                })
                .collect();
            ms.sort_by(f64::total_cmp);
            println!(
                "{what}: accepted {}, mean {:.2} ms, median {:.2}, longest {:.2}",
                accepted(predicate),
                ms.iter().sum::<f64>() / 15.0,
                ms[7],
                ms[14]
            );
        };
        let many = |n: usize| {
            let leaves = (0..n).map(|i| regex(&format!("^{i}"))).collect();
            combinator(PredicateOp::Or, leaves)
        };
        let commented = |pattern: &str| format!("(?x){pattern}#{}", "c".repeat(8_000));
        for (what, predicate) in [
            ("abc.", regex("abc.")),
            ("like %machine learning%", like("%machine learning%")),
            (r"\w+", regex(r"\w+")),
            (r"\w{40}", regex(r"\w{40}")),
            (r"\w{41}", regex(r"\w{41}")),
            (r"\w{400}", regex(r"\w{400}")),
            (r"(?i)\w{20}", regex(r"(?i)\w{20}")),
            (r"\p{L}{45}", regex(r"\p{L}{45}")),
            (r"(\w{2}|\d{3}){12}", regex(r"(\w{2}|\d{3}){12}")),
            ("[01]*1[01]{29000}x", regex("[01]*1[01]{29000}x")),
            ("nested, 1,000,000 times", regex("((a{100}){100}){100}")),
            ("like, 8 KB", like(&"a".repeat(8_000))),
            ("like, 2,000 signs", like(&"_".repeat(2_000))),
            ("8 KB of comment", regex(&commented("abc."))),
            (r"\w{40} and 8 KB of comment", regex(&commented(r"\w{40}"))),
            ("32 patterns", many(32)),
            (
                "32 large patterns",
                combinator(
                    PredicateOp::Or,
                    (0..32).map(|i| regex(&format!(r"\w+{i}"))).collect(),
                ),
            ),
            ("33 patterns", many(33)),
        ] {
            time(what, &predicate);
        }
    }
}
