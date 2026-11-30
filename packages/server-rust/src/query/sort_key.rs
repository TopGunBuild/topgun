//! The one order of query rows (TG-SORT-001).
//!
//! [`SortFieldValue`] is the value of one sort field and [`SortKey`] the position of
//! one record: its sort-field values plus the record's own primary key (`_key`) as the
//! FINAL mandatory tie-break. The bounded scan, the DAG sort, the page cursor and the
//! live window all compare through these two types, so they cannot order the same rows
//! differently, and the comparison is total whatever value a client wrote: `sort_by`
//! may panic on an order that is not.

use std::borrow::Cow;

use ordered_float::OrderedFloat;
use topgun_core::messages::base::SortDirection;

// ---------------------------------------------------------------------------
// SortFieldValue
// ---------------------------------------------------------------------------

/// The reserved sort field: the record's key, whatever the record holds under that name.
const KEY_FIELD: &str = "_key";

/// The JSON object entry that carries a number in a cursor, as its `f64` bits: a JSON
/// number cannot hold `NaN` or an infinity and does not parse back exactly.
const F64_TAG: &str = "f64";

/// The value of one sort field, ascending in declaration order (TG-SORT-001).
///
/// The order is derived, so it is total by construction: variants compare in declaration
/// order, numbers as [`OrderedFloat`] (`-0.0` equals `0.0`; every `NaN` is equal to every
/// other and above `+Inf`), text by its UTF-8 bytes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SortFieldValue<'a> {
    /// Boolean value; `false` < `true`.
    Bool(bool),
    /// Any number, compared as `f64`; integers are rounded to nearest.
    Number(OrderedFloat<f64>),
    /// UTF-8 string value.
    Text(Cow<'a, str>),
    /// Absent, null, or a kind that has no order (array, map, binary, ext).
    Missing,
}

impl<'a> SortFieldValue<'a> {
    /// The sort value of `field` in the record `record_key` → `record`.
    ///
    /// A field is a top-level entry of a map record, by its literal name; the first
    /// matching entry counts.
    #[must_use]
    pub fn extract(field: &str, record: &'a rmpv::Value, record_key: &'a str) -> Self {
        if field == KEY_FIELD {
            return Self::Text(Cow::Borrowed(record_key));
        }
        let rmpv::Value::Map(pairs) = record else {
            return Self::Missing;
        };
        pairs
            .iter()
            .find(|(k, _)| k.as_str() == Some(field))
            .map_or(Self::Missing, |(_, v)| Self::from_value(v))
    }

    /// The sort value of one `MsgPack` value.
    #[must_use]
    pub fn from_value(value: &'a rmpv::Value) -> Self {
        match value {
            rmpv::Value::Boolean(b) => Self::Bool(*b),
            rmpv::Value::Integer(i) => i.as_f64().map_or(Self::Missing, Self::number),
            rmpv::Value::F32(f) => Self::number(f64::from(*f)),
            rmpv::Value::F64(f) => Self::number(*f),
            rmpv::Value::String(s) => s
                .as_str()
                .map_or(Self::Missing, |s| Self::Text(Cow::Borrowed(s))),
            _ => Self::Missing,
        }
    }

    /// The sort value a cursor carries as `json`; a value no cursor encodes is missing.
    /// A plain number is read too: that is how earlier servers encoded one.
    #[must_use]
    pub fn from_cursor_json(json: &'a serde_json::Value) -> Self {
        match json {
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => n.as_f64().map_or(Self::Missing, Self::number),
            serde_json::Value::String(s) => Self::Text(Cow::Borrowed(s)),
            serde_json::Value::Object(entries) if entries.len() == 1 => entries
                .get(F64_TAG)
                .and_then(serde_json::Value::as_u64)
                .map_or(Self::Missing, |bits| Self::number(f64::from_bits(bits))),
            _ => Self::Missing,
        }
    }

    /// The JSON form a cursor carries this value in; [`from_cursor_json`](Self::from_cursor_json)
    /// reads it back exactly.
    #[must_use]
    pub fn to_cursor_json(&self) -> serde_json::Value {
        match self {
            Self::Bool(b) => serde_json::Value::Bool(*b),
            Self::Number(n) => serde_json::json!({ F64_TAG: n.to_bits() }),
            Self::Text(s) => serde_json::Value::String(s.to_string()),
            Self::Missing => serde_json::Value::Null,
        }
    }

    /// This value with its text owned.
    #[must_use]
    pub fn into_owned(self) -> SortFieldValue<'static> {
        match self {
            Self::Bool(b) => SortFieldValue::Bool(b),
            Self::Number(n) => SortFieldValue::Number(n),
            Self::Text(s) => SortFieldValue::Text(Cow::Owned(s.into_owned())),
            Self::Missing => SortFieldValue::Missing,
        }
    }

    fn number(n: f64) -> Self {
        Self::Number(OrderedFloat(n))
    }
}

// ---------------------------------------------------------------------------
// SortKey
// ---------------------------------------------------------------------------

/// Comparison key for one record in a sorted full-scan page.
///
/// Holds a parallel list of `(value, direction)` pairs — one per user-supplied sort
/// field — followed by a mandatory `_key` tie-break. The `_key` field is the record's
/// primary key string and is always compared ascending regardless of the query's sort
/// direction. Because primary keys are unique, two `SortKey` values are equal only when
/// they represent the exact same record, which cannot happen in practice.
///
/// ### `BinaryHeap` polarity
///
/// Rust's `BinaryHeap` is a max-heap. Full-scan pagination needs the `limit` BEST rows,
/// defined as those that sort FIRST in the natural page order (ascending by user-supplied
/// sort fields). To achieve this, `Ord` does NOT invert the natural order: the WORST row
/// (the one that would appear last on the page) is "Greater" in `Ord` and therefore sits
/// at the heap root, where it is the first to be evicted when the heap exceeds `limit + 1`.
/// The `_key` tie-break follows the same convention: among equal-valued rows the key with
/// the lexicographically LARGEST value is the "worst" (furthest from the front of the
/// page), so it is Greater and evicted first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortKey {
    /// Sort-field values aligned with the query's `sort` spec.
    ///
    /// Each entry is `(extracted_value, direction)`. The direction is stored here so
    /// `Ord` can apply ASC / DESC semantics without needing the original `Query.sort`
    /// list at comparison time.
    pub fields: Vec<(SortFieldValue<'static>, SortDirection)>,

    /// Primary key of the record; mandatory final tie-break dimension.
    ///
    /// Always compared ascending (a record with a lexicographically smaller key sorts
    /// before a record with a larger key when all sort-field values are equal).
    #[allow(clippy::pub_underscore_fields)]
    pub _key: String,
}

impl SortKey {
    /// Builds a [`SortKey`] for one record.
    ///
    /// `sort_spec` must be aligned to `Query.sort`. `record_key` is the record's
    /// primary key.
    #[must_use]
    pub fn new(
        sort_spec: &[(String, SortDirection)],
        record: &rmpv::Value,
        record_key: &str,
    ) -> Self {
        let fields = sort_spec
            .iter()
            .map(|(field, dir)| {
                let value = SortFieldValue::extract(field, record, record_key);
                (value.into_owned(), dir.clone())
            })
            .collect();

        Self {
            fields,
            _key: record_key.to_string(),
        }
    }

    /// Compares two sort keys following per-field ASC / DESC semantics, finishing
    /// with the mandatory `_key` tie-break (always ascending).
    ///
    /// Returns the comparison result for the NATURAL order: the record that should
    /// appear FIRST on the result page is `Less`. `Ord` delegates directly to this
    /// function (without inversion) so the `BinaryHeap` root is the WORST row (the
    /// one that sorts LAST on the page) and is the first to be evicted when the heap
    /// exceeds `limit + 1` — see the struct docs on `BinaryHeap` polarity.
    #[must_use]
    #[allow(clippy::used_underscore_binding)]
    pub fn natural_cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;

        for ((a_val, dir), (b_val, _)) in self.fields.iter().zip(other.fields.iter()) {
            let field_cmp = a_val.cmp(b_val);
            if field_cmp == Ordering::Equal {
                continue;
            }
            // Invert the comparison result for DESC fields.
            return match dir {
                SortDirection::Asc => field_cmp,
                SortDirection::Desc => field_cmp.reverse(),
            };
        }

        // All sort fields are equal: apply the mandatory _key tie-break (always ASC).
        self._key.cmp(&other._key)
    }
}

/// `Ord` uses the natural comparison so `BinaryHeap<SortKey>` keeps the WORST row
/// at the root (max-heap root = largest = worst row on the page). When the heap
/// overflows `limit + 1`, popping removes the worst row, retaining the best `limit + 1`.
impl Ord for SortKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Natural order: WORSE rows are Greater, so they float to the heap root
        // and are evicted first when the heap exceeds limit + 1.
        self.natural_cmp(other)
    }
}

impl PartialOrd for SortKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod agreement_tests;
#[cfg(test)]
mod order_tests;

#[cfg(test)]
#[allow(
    clippy::used_underscore_binding,
    clippy::cast_possible_truncation,
    clippy::doc_markdown
)]
mod tests {
    use std::collections::BinaryHeap;

    use topgun_core::messages::base::SortDirection;

    use super::*;

    fn int_record(field: &str, n: i64) -> rmpv::Value {
        rmpv::Value::Map(vec![(
            rmpv::Value::String(field.into()),
            rmpv::Value::Integer(n.into()),
        )])
    }

    fn str_record(field: &str, s: &str) -> rmpv::Value {
        rmpv::Value::Map(vec![(
            rmpv::Value::String(field.into()),
            rmpv::Value::String(s.into()),
        )])
    }

    fn spec_asc(field: &str) -> Vec<(String, SortDirection)> {
        vec![(field.to_string(), SortDirection::Asc)]
    }

    fn spec_desc(field: &str) -> Vec<(String, SortDirection)> {
        vec![(field.to_string(), SortDirection::Desc)]
    }

    /// `natural_cmp`: smaller integer value is Less in ASC order.
    #[test]
    fn natural_cmp_asc_integer() {
        let a = SortKey::new(&spec_asc("v"), &int_record("v", 10), "ka");
        let b = SortKey::new(&spec_asc("v"), &int_record("v", 20), "kb");
        assert_eq!(a.natural_cmp(&b), std::cmp::Ordering::Less);
        assert_eq!(b.natural_cmp(&a), std::cmp::Ordering::Greater);
    }

    /// `natural_cmp`: LARGER integer value is Less in DESC order (comes first in DESC page).
    #[test]
    fn natural_cmp_desc_integer() {
        let a = SortKey::new(&spec_desc("v"), &int_record("v", 20), "ka");
        let b = SortKey::new(&spec_desc("v"), &int_record("v", 10), "kb");
        assert_eq!(a.natural_cmp(&b), std::cmp::Ordering::Less);
    }

    /// `natural_cmp` tie-break: equal sort values → `_key` ASC decides.
    #[test]
    fn natural_cmp_key_tiebreak_on_equal_sort_value() {
        let a = SortKey::new(&spec_asc("v"), &int_record("v", 5), "key-a");
        let b = SortKey::new(&spec_asc("v"), &int_record("v", 5), "key-b");
        // "key-a" < "key-b" → a is Less (a sorts first on the page).
        assert_eq!(a.natural_cmp(&b), std::cmp::Ordering::Less);
    }

    /// Two `SortKey`s for the same record are Equal.
    #[test]
    fn natural_cmp_same_record_is_equal() {
        let a = SortKey::new(&spec_asc("v"), &int_record("v", 7), "k1");
        let b = SortKey::new(&spec_asc("v"), &int_record("v", 7), "k1");
        assert_eq!(a.natural_cmp(&b), std::cmp::Ordering::Equal);
    }

    /// `BinaryHeap` with inverted `Ord` acts as a min-heap over natural order:
    /// pushing limit+1 entries and popping gives the WORST entry (the one
    /// that sorts LAST on the page).
    #[test]
    fn binary_heap_acts_as_min_heap_for_page_eviction() {
        // ASC sort by "v", limit = 3.
        // Insert values 50, 10, 30, 70, 20 with cap = limit+1 = 4.
        // The heap should retain the 4 best (smallest) values: 10, 20, 30, 50.
        // The root (heap.peek()) is the WORST of the best: 50.
        let spec = spec_asc("v");
        let mut heap: BinaryHeap<SortKey> = BinaryHeap::new();
        let cap = 4; // limit + 1

        for &(v, key) in &[(50, "k5"), (10, "k1"), (30, "k3"), (70, "k7"), (20, "k2")] {
            heap.push(SortKey::new(&spec, &int_record("v", v), key));
            if heap.len() > cap {
                heap.pop(); // evict the worst (largest natural value)
            }
        }

        // Heap has 4 entries: 10, 20, 30, 50. Root is 50 (worst of the best).
        assert_eq!(heap.len(), cap);
        let root = heap.peek().unwrap();
        assert_eq!(root._key, "k5", "root must be the worst (v=50)");

        // Drain into sorted order: pop the worst first, so reverse to get page order.
        let mut page: Vec<i64> = Vec::new();
        while let Some(sk) = heap.pop() {
            if let SortFieldValue::Number(n) = &sk.fields[0].0 {
                page.push(n.0 as i64);
            }
        }
        page.reverse(); // heap gives worst-first; reverse to get best-first (page order)
        assert_eq!(page, vec![10, 20, 30, 50]);
    }

    /// `_key` tie-break: among entries with the same sort value, keys sort
    /// ascending and the max-heap root is the one with the LARGEST key (worst).
    #[test]
    fn key_tiebreak_in_heap_evicts_largest_key_first() {
        let spec = spec_asc("v");
        let mut heap: BinaryHeap<SortKey> = BinaryHeap::new();
        let cap = 2; // limit + 1

        // All have v=5; keys are "c", "a", "b".
        // Natural order (page order): a < b < c.
        // Heap inverts: heap root = "c" (worst = largest key).
        for key in &["c", "a", "b"] {
            heap.push(SortKey::new(&spec, &int_record("v", 5), key));
            if heap.len() > cap {
                heap.pop();
            }
        }

        // With cap=2, "c" (largest key = worst) is evicted; heap keeps "a" and "b".
        let keys: Vec<_> = heap.iter().map(|sk| sk._key.clone()).collect();
        assert!(keys.contains(&"a".to_string()));
        assert!(keys.contains(&"b".to_string()));
        assert!(
            !keys.contains(&"c".to_string()),
            "worst key must be evicted"
        );
    }

    /// `SortFieldValue::extract` handles missing fields gracefully.
    #[test]
    fn extract_missing_field_returns_missing() {
        let rec = int_record("other", 42);
        assert_eq!(
            SortFieldValue::extract("v", &rec, "k1"),
            SortFieldValue::Missing
        );
    }

    /// `SortFieldValue::extract` handles non-map records gracefully.
    #[test]
    fn extract_from_non_map_record_returns_missing() {
        assert_eq!(
            SortFieldValue::extract("v", &rmpv::Value::Nil, "k1"),
            SortFieldValue::Missing
        );
    }

    /// String records sort correctly.
    #[test]
    fn natural_cmp_asc_string() {
        let a = SortKey::new(&spec_asc("name"), &str_record("name", "Alice"), "k1");
        let b = SortKey::new(&spec_asc("name"), &str_record("name", "Bob"), "k2");
        assert_eq!(a.natural_cmp(&b), std::cmp::Ordering::Less);
    }
}
