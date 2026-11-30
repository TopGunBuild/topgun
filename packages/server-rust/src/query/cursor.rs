//! Transport-neutral keyset cursor for paginated queries.
//!
//! A single cursor implementation consumed by both the HTTP sync handler and (in the
//! DAG Cursor stage) the structured query pipeline. Keeping one copy here prevents
//! the HTTP-specific `HttpCursorData` and any future per-transport cursors from
//! diverging silently.

use topgun_core::messages::base::{Query, SortDirection};
use topgun_core::messages::query::CursorStatus;

use crate::query::sort_key::SortFieldValue;

// ---------------------------------------------------------------------------
// CursorData
// ---------------------------------------------------------------------------

/// Keyset cursor that encodes the resume point for paginated queries.
///
/// Multi-field keyset: `sort_values` holds one entry per ordered sort field (aligned to
/// `Query.sort`). A single-field cursor is the degenerate 1-element list, maintaining
/// backward compatibility with the former single-field HTTP cursor.
///
/// The cursor is JSON-serialized and base64url-encoded for safe transport in HTTP
/// headers and URL query parameters.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorData {
    /// One `(field_name, last_value)` pair per ordered sort field.
    ///
    /// Aligned to the caller's `Query.sort` order. For key-only ordering, this list
    /// is empty and the `last_key` tie-break is the sole comparator.
    pub sort_values: Vec<SortValue>,
    /// Key of the last result in the page, used as tiebreaker for equal sort values.
    pub last_key: String,
    /// Hash of the predicate applied in this query (0 if no predicate).
    ///
    /// Stored as `u64` because predicate hashes are unsigned integer values.
    pub predicate_hash: u64,
    /// Hash of the sort specification (0 if no sort).
    ///
    /// Stored as `u64` because sort hashes are unsigned integer values.
    pub sort_hash: u64,
    /// Unix timestamp (ms) when this cursor was created; used for expiry checks.
    ///
    /// `i64` to match `Timestamp.millis` (system clock returns signed ms since epoch).
    pub timestamp: i64,
}

/// One sort-field position in the multi-field keyset tuple.
///
/// Pairs the field name with the last seen value for that field and the sort direction
/// used for this query, so `is_after_cursor` can apply per-field ASC/DESC semantics
/// without needing the original `Query.sort` list at comparison time.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SortValue {
    /// Name of the sort field.
    pub field: String,
    /// Last seen value for this field, encoded as JSON for cursor serialization.
    ///
    /// The encoding is [`SortFieldValue::to_cursor_json`]'s.
    pub value: serde_json::Value,
    /// Sort direction for this field.
    pub direction: SortDirection,
}

// ---------------------------------------------------------------------------
// Encode / decode
// ---------------------------------------------------------------------------

/// Encodes cursor data as a base64url-encoded JSON string for HTTP transport.
///
/// The encoding is URL-safe with no padding so the cursor can be passed as a URL
/// query parameter without additional escaping.
///
/// # Panics
///
/// Panics if `serde_json` fails to serialize `CursorData`, which cannot happen for
/// well-formed `CursorData` values (all fields are JSON-serializable primitives).
#[must_use]
pub fn encode_cursor(data: &CursorData) -> String {
    let json = serde_json::to_vec(data).expect("CursorData serialization is infallible");
    base64::engine::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, &json)
}

/// Decodes and validates a cursor string.
///
/// Returns `None` when the cursor is malformed, not valid base64url, or fails JSON
/// deserialization. Callers must additionally validate the timestamp for expiry and
/// check `predicate_hash`/`sort_hash` against the current query.
#[must_use]
pub fn decode_cursor(cursor: &str) -> Option<CursorData> {
    let bytes =
        base64::engine::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, cursor)
            .ok()?;
    serde_json::from_slice::<CursorData>(&bytes).ok()
}

// ---------------------------------------------------------------------------
// Cursor position check
// ---------------------------------------------------------------------------

/// TTL for cursors: cursors older than 10 minutes are rejected.
const CURSOR_TTL_MS: i64 = 10 * 60 * 1000;

/// Returns `true` when `(key, record_value)` comes strictly **after** the cursor
/// position, meaning it should appear on the next page.
///
/// The cursor is a position in the order of [`SortKey`](crate::query::sort_key::SortKey)
/// (TG-SORT-001): the sort fields decide left to right, each in its direction, then the
/// key, ascending. Allocates nothing: both sides borrow their text.
#[must_use]
pub fn is_after_cursor(key: &str, record_value: &rmpv::Value, cursor: &CursorData) -> bool {
    for sv in &cursor.sort_values {
        let row = SortFieldValue::extract(&sv.field, record_value, key);
        let cmp = row.cmp(&SortFieldValue::from_cursor_json(&sv.value));
        let cmp = match sv.direction {
            SortDirection::Asc => cmp,
            SortDirection::Desc => cmp.reverse(),
        };
        if cmp.is_ne() {
            return cmp.is_gt();
        }
    }

    // All sort fields are equal (or sort_values is empty): apply key tie-break.
    // Keys are unique strings; the tie-break is always ascending.
    key > cursor.last_key.as_str()
}

/// Validates cursor authenticity against the current query's hashes.
///
/// Returns `false` when the `predicate_hash` or `sort_hash` in the cursor does not
/// match the supplied values, indicating a cursor was produced by a different query
/// shape. Callers should reject the request with a 400 when this returns `false`.
#[must_use]
pub fn validate_cursor_hashes(cursor: &CursorData, predicate_hash: u64, sort_hash: u64) -> bool {
    cursor.predicate_hash == predicate_hash && cursor.sort_hash == sort_hash
}

/// Validates that the cursor has not expired relative to `now_ms`.
///
/// Returns `false` when the cursor is older than [`CURSOR_TTL_MS`].
#[must_use]
pub fn validate_cursor_expiry(cursor: &CursorData, now_ms: i64) -> bool {
    now_ms - cursor.timestamp <= CURSOR_TTL_MS
}

/// Classifies the status to report for an incoming query cursor, reusing the exact
/// expiry + hash checks the DAG's `CursorProcessor` applies. Because the emission path
/// and the DAG both validate against the same `(predicate_hash, sort_hash)` derived from
/// `cursor_query_hashes`, the reported status agrees with the DAG's accept/reject decision
/// by construction.
///
/// Expiry is checked before hash-match so a stale-but-shape-matching token reports
/// `Expired` (the client should refresh) rather than `Invalid`. Returns `None` when no
/// cursor was supplied. This is deterministic and does NOT infer rejection from an empty
/// result page — a legitimately empty final page stays `Valid`.
#[must_use]
pub fn classify_cursor_status(
    cursor: Option<&CursorData>,
    now_ms: i64,
    predicate_hash: u64,
    sort_hash: u64,
) -> CursorStatus {
    match cursor {
        None => CursorStatus::None,
        Some(c) if !validate_cursor_expiry(c, now_ms) => CursorStatus::Expired,
        Some(c) if !validate_cursor_hashes(c, predicate_hash, sort_hash) => CursorStatus::Invalid,
        Some(_) => CursorStatus::Valid,
    }
}

// ---------------------------------------------------------------------------
// Shared hash computation for cursor validation
// ---------------------------------------------------------------------------

/// Computes the predicate and sort hashes for a query in a single authoritative place.
///
/// Both the cursor *consumption* path (`build_cursor_vertex_config` in `dag/converter.rs`)
/// and the cursor *emission* path (`query.rs::handle_query_subscribe`) must call this
/// function so their hashes are identical by construction — making hash divergence
/// structurally impossible regardless of how query fields evolve.
///
/// Returns `(predicate_hash, sort_hash)`. Either value is `0` when the corresponding
/// field is absent from the query.
///
/// Hash stability note: uses `DefaultHasher` over `format!("{:?}")` — acceptable for
/// short-lived (≤10 min TTL) cursors always validated by the same binary that emitted them.
#[must_use]
pub fn cursor_query_hashes(query: &Query) -> (u64, u64) {
    use std::hash::{Hash, Hasher};

    let hash_debug = |value: &dyn std::fmt::Debug| -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        format!("{value:?}").hash(&mut h);
        h.finish()
    };

    let predicate_hash = query.predicate.as_ref().map_or(0, |p| hash_debug(p));
    let sort_hash = query.sort.as_ref().map_or(0, |s| hash_debug(s));

    (predicate_hash, sort_hash)
}

/// Builds an encoded keyset cursor from the last entry in a page.
///
/// This is the single authoritative cursor-encode emission helper. Both the HTTP sync
/// handler and the WS query handler call this function so there is exactly one encoding
/// path — no duplicated `CursorData` construction logic.
///
/// Takes `predicate_hash`/`sort_hash` as parameters (hash-source-agnostic) so callers
/// can supply their own hash sources without coupling the encode logic to any particular
/// derivation strategy:
/// - WS path: passes values from `cursor_query_hashes(query)`
/// - HTTP cursor branch: passes values copied from the incoming cursor
/// - HTTP offset branch: passes `0/0` (offset-based cursors do not validate hashes)
///
/// `sort_values_template` provides the sort-field names and directions (from the query's
/// sort spec or from the incoming cursor's `sort_values`). Field values are extracted
/// from `last_entry` by name.
#[must_use]
pub fn build_next_cursor(
    last_entry_key: &str,
    last_entry_value: &rmpv::Value,
    sort_values_template: &[SortValue],
    predicate_hash: u64,
    sort_hash: u64,
    now_ms: i64,
) -> String {
    let sort_values: Vec<SortValue> = sort_values_template
        .iter()
        .map(|sv| SortValue {
            field: sv.field.clone(),
            value: SortFieldValue::extract(&sv.field, last_entry_value, last_entry_key)
                .to_cursor_json(),
            direction: sv.direction.clone(),
        })
        .collect();

    let cursor_data = CursorData {
        sort_values,
        last_key: last_entry_key.to_string(),
        predicate_hash,
        sort_hash,
        timestamp: now_ms,
    };

    encode_cursor(&cursor_data)
}

// ---------------------------------------------------------------------------
// Cursor value encoding
// ---------------------------------------------------------------------------

/// Converts an `rmpv::Value` to a `serde_json::Value` for cursor serialization.
///
/// The encoding is the sort value's: a value that has no order is `null`, the position
/// of a missing one.
#[must_use]
pub fn rmpv_to_json_value(v: &rmpv::Value) -> Option<serde_json::Value> {
    Some(SortFieldValue::from_value(v).to_cursor_json())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // encode / decode round-trip
    // -----------------------------------------------------------------------

    #[test]
    fn encode_decode_roundtrip_single_field() {
        let cursor = CursorData {
            sort_values: vec![SortValue {
                field: "score".to_string(),
                value: serde_json::Value::Number(serde_json::Number::from(42i64)),
                direction: SortDirection::Asc,
            }],
            last_key: "record-abc".to_string(),
            predicate_hash: 12345u64,
            sort_hash: 67890u64,
            timestamp: 1_700_000_000_000i64,
        };

        let encoded = encode_cursor(&cursor);
        let decoded = decode_cursor(&encoded).expect("valid cursor must decode");

        assert_eq!(decoded.last_key, cursor.last_key);
        assert_eq!(decoded.predicate_hash, cursor.predicate_hash);
        assert_eq!(decoded.sort_hash, cursor.sort_hash);
        assert_eq!(decoded.timestamp, cursor.timestamp);
        assert_eq!(decoded.sort_values.len(), 1);
        assert_eq!(decoded.sort_values[0].field, "score");
        assert_eq!(decoded.sort_values[0].direction, SortDirection::Asc);
        assert_eq!(
            decoded.sort_values[0].value,
            serde_json::Value::Number(serde_json::Number::from(42i64))
        );
    }

    #[test]
    fn encode_decode_roundtrip_multi_field() {
        let cursor = CursorData {
            sort_values: vec![
                SortValue {
                    field: "age".to_string(),
                    value: serde_json::Value::Number(serde_json::Number::from(30i64)),
                    direction: SortDirection::Asc,
                },
                SortValue {
                    field: "name".to_string(),
                    value: serde_json::json!("Alice"),
                    direction: SortDirection::Desc,
                },
            ],
            last_key: "user-42".to_string(),
            predicate_hash: 0u64,
            sort_hash: 99u64,
            timestamp: 1_700_000_000_001i64,
        };

        let encoded = encode_cursor(&cursor);
        let decoded = decode_cursor(&encoded).expect("multi-field cursor must decode");

        assert_eq!(decoded.sort_values.len(), 2);
        assert_eq!(decoded.sort_values[0].field, "age");
        assert_eq!(decoded.sort_values[0].direction, SortDirection::Asc);
        assert_eq!(decoded.sort_values[1].field, "name");
        assert_eq!(decoded.sort_values[1].direction, SortDirection::Desc);
        assert_eq!(decoded.last_key, "user-42");
    }

    #[test]
    fn decode_rejects_invalid_inputs() {
        assert!(decode_cursor("!!!not-base64!!!").is_none());
        assert!(decode_cursor("aGVsbG8=").is_none()); // valid base64, not a cursor
    }

    // -----------------------------------------------------------------------
    // is_after_cursor: single-field ASC
    // -----------------------------------------------------------------------

    fn make_record(field: &str, val: rmpv::Value) -> rmpv::Value {
        rmpv::Value::Map(vec![(rmpv::Value::String(field.into()), val)])
    }

    #[test]
    fn is_after_cursor_asc_greater_value_returns_true() {
        let cursor = CursorData {
            sort_values: vec![SortValue {
                field: "score".to_string(),
                value: serde_json::Value::Number(serde_json::Number::from(10i64)),
                direction: SortDirection::Asc,
            }],
            last_key: "k".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: 0,
        };
        let record = make_record("score", rmpv::Value::Integer(20.into()));
        assert!(is_after_cursor("z", &record, &cursor));
    }

    #[test]
    fn is_after_cursor_asc_lesser_value_returns_false() {
        let cursor = CursorData {
            sort_values: vec![SortValue {
                field: "score".to_string(),
                value: serde_json::Value::Number(serde_json::Number::from(10i64)),
                direction: SortDirection::Asc,
            }],
            last_key: "k".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: 0,
        };
        let record = make_record("score", rmpv::Value::Integer(5.into()));
        assert!(!is_after_cursor("a", &record, &cursor));
    }

    #[test]
    fn is_after_cursor_asc_equal_value_key_tiebreak() {
        let cursor = CursorData {
            sort_values: vec![SortValue {
                field: "score".to_string(),
                value: serde_json::Value::Number(serde_json::Number::from(10i64)),
                direction: SortDirection::Asc,
            }],
            last_key: "m".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: 0,
        };
        let record = make_record("score", rmpv::Value::Integer(10.into()));
        // key "z" > "m" → after cursor
        assert!(is_after_cursor("z", &record, &cursor));
        // key "a" < "m" → before cursor
        assert!(!is_after_cursor("a", &record, &cursor));
        // key "m" == "m" → not after cursor (strictly after)
        assert!(!is_after_cursor("m", &record, &cursor));
    }

    // -----------------------------------------------------------------------
    // is_after_cursor: single-field DESC
    // -----------------------------------------------------------------------

    #[test]
    fn is_after_cursor_desc_lower_value_returns_true() {
        let cursor = CursorData {
            sort_values: vec![SortValue {
                field: "score".to_string(),
                value: serde_json::Value::Number(serde_json::Number::from(10i64)),
                direction: SortDirection::Desc,
            }],
            last_key: "k".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: 0,
        };
        let record = make_record("score", rmpv::Value::Integer(5.into()));
        assert!(is_after_cursor("z", &record, &cursor));
    }

    #[test]
    fn is_after_cursor_desc_higher_value_returns_false() {
        let cursor = CursorData {
            sort_values: vec![SortValue {
                field: "score".to_string(),
                value: serde_json::Value::Number(serde_json::Number::from(10i64)),
                direction: SortDirection::Desc,
            }],
            last_key: "k".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: 0,
        };
        let record = make_record("score", rmpv::Value::Integer(20.into()));
        assert!(!is_after_cursor("z", &record, &cursor));
    }

    // -----------------------------------------------------------------------
    // is_after_cursor: multi-field (ASC + DESC mixed)
    // -----------------------------------------------------------------------

    fn make_two_field_record(f1: &str, v1: rmpv::Value, f2: &str, v2: rmpv::Value) -> rmpv::Value {
        rmpv::Value::Map(vec![
            (rmpv::Value::String(f1.into()), v1),
            (rmpv::Value::String(f2.into()), v2),
        ])
    }

    #[test]
    fn is_after_cursor_multi_field_first_field_dominates() {
        // Cursor: age ASC at 30, name DESC at "Alice", last_key "k1"
        let cursor = CursorData {
            sort_values: vec![
                SortValue {
                    field: "age".to_string(),
                    value: serde_json::Value::Number(serde_json::Number::from(30i64)),
                    direction: SortDirection::Asc,
                },
                SortValue {
                    field: "name".to_string(),
                    value: serde_json::json!("Alice"),
                    direction: SortDirection::Desc,
                },
            ],
            last_key: "k1".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: 0,
        };

        // Record with age=40 (> 30 ASC) → after cursor regardless of name
        let rec_after = make_two_field_record(
            "age",
            rmpv::Value::Integer(40.into()),
            "name",
            rmpv::Value::String("Zara".into()),
        );
        assert!(is_after_cursor("z", &rec_after, &cursor));

        // Record with age=20 (< 30 ASC) → before cursor regardless of name
        let rec_before = make_two_field_record(
            "age",
            rmpv::Value::Integer(20.into()),
            "name",
            rmpv::Value::String("Zara".into()),
        );
        assert!(!is_after_cursor("z", &rec_before, &cursor));
    }

    #[test]
    fn is_after_cursor_multi_field_second_field_tiebreak() {
        // Cursor: age ASC at 30, name DESC at "Alice", last_key "k1"
        let cursor = CursorData {
            sort_values: vec![
                SortValue {
                    field: "age".to_string(),
                    value: serde_json::Value::Number(serde_json::Number::from(30i64)),
                    direction: SortDirection::Asc,
                },
                SortValue {
                    field: "name".to_string(),
                    value: serde_json::json!("Alice"),
                    direction: SortDirection::Desc,
                },
            ],
            last_key: "k1".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: 0,
        };

        // age equal (30), name "Aardvark" < "Alice" → DESC means lower value is after
        let rec_aardvark = make_two_field_record(
            "age",
            rmpv::Value::Integer(30.into()),
            "name",
            rmpv::Value::String("Aardvark".into()),
        );
        assert!(is_after_cursor("z", &rec_aardvark, &cursor));

        // age equal (30), name "Zara" > "Alice" → DESC means higher value is before
        let rec_zara = make_two_field_record(
            "age",
            rmpv::Value::Integer(30.into()),
            "name",
            rmpv::Value::String("Zara".into()),
        );
        assert!(!is_after_cursor("z", &rec_zara, &cursor));
    }

    #[test]
    fn is_after_cursor_empty_sort_values_key_only() {
        // No sort fields → key-only ordering.
        let cursor = CursorData {
            sort_values: vec![],
            last_key: "m".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: 0,
        };
        let record = rmpv::Value::Nil;
        assert!(is_after_cursor("z", &record, &cursor));
        assert!(!is_after_cursor("a", &record, &cursor));
        assert!(!is_after_cursor("m", &record, &cursor));
    }

    // -----------------------------------------------------------------------
    // validate_cursor_hashes
    // -----------------------------------------------------------------------

    #[test]
    fn validate_cursor_hashes_match() {
        let cursor = CursorData {
            sort_values: vec![],
            last_key: "k".to_string(),
            predicate_hash: 42u64,
            sort_hash: 99u64,
            timestamp: 0,
        };
        assert!(validate_cursor_hashes(&cursor, 42, 99));
        assert!(!validate_cursor_hashes(&cursor, 43, 99)); // predicate mismatch
        assert!(!validate_cursor_hashes(&cursor, 42, 100)); // sort mismatch
        assert!(!validate_cursor_hashes(&cursor, 1, 2)); // both mismatch
    }

    // -----------------------------------------------------------------------
    // validate_cursor_expiry
    // -----------------------------------------------------------------------

    #[test]
    fn validate_cursor_expiry_within_ttl() {
        let now_ms = 1_700_000_000_000i64;
        let cursor = CursorData {
            sort_values: vec![],
            last_key: "k".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: now_ms - 60_000, // 1 minute ago → within TTL
        };
        assert!(validate_cursor_expiry(&cursor, now_ms));
    }

    #[test]
    fn validate_cursor_expiry_past_ttl() {
        let now_ms = 1_700_000_000_000i64;
        let cursor = CursorData {
            sort_values: vec![],
            last_key: "k".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: now_ms - 11 * 60 * 1000, // 11 minutes ago → expired
        };
        assert!(!validate_cursor_expiry(&cursor, now_ms));
    }

    // -----------------------------------------------------------------------
    // classify_cursor_status
    // -----------------------------------------------------------------------

    #[test]
    fn classify_cursor_status_none_when_absent() {
        assert_eq!(
            classify_cursor_status(None, 1_700_000_000_000, 42, 99),
            CursorStatus::None
        );
    }

    #[test]
    fn classify_cursor_status_valid_when_fresh_and_matching() {
        let now_ms = 1_700_000_000_000i64;
        let cursor = CursorData {
            sort_values: vec![],
            last_key: "k".to_string(),
            predicate_hash: 42,
            sort_hash: 99,
            timestamp: now_ms - 60_000, // within TTL
        };
        assert_eq!(
            classify_cursor_status(Some(&cursor), now_ms, 42, 99),
            CursorStatus::Valid
        );
    }

    #[test]
    fn classify_cursor_status_invalid_on_hash_mismatch() {
        let now_ms = 1_700_000_000_000i64;
        let cursor = CursorData {
            sort_values: vec![],
            last_key: "k".to_string(),
            predicate_hash: 42,
            sort_hash: 99,
            timestamp: now_ms - 60_000, // fresh, so only the hash differs
        };
        // Query shape changed under the same token → Invalid, not Valid.
        assert_eq!(
            classify_cursor_status(Some(&cursor), now_ms, 43, 99),
            CursorStatus::Invalid
        );
    }

    #[test]
    fn classify_cursor_status_expired_takes_precedence_over_hash() {
        let now_ms = 1_700_000_000_000i64;
        // Stale AND hash-mismatched: expiry is checked first, so it reports Expired
        // (the client should refresh the token) rather than Invalid.
        let cursor = CursorData {
            sort_values: vec![],
            last_key: "k".to_string(),
            predicate_hash: 1,
            sort_hash: 2,
            timestamp: now_ms - 11 * 60 * 1000, // past TTL
        };
        assert_eq!(
            classify_cursor_status(Some(&cursor), now_ms, 42, 99),
            CursorStatus::Expired
        );
    }
}

// ---------------------------------------------------------------------------
// Proptest suite
// ---------------------------------------------------------------------------

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// encode_cursor → decode_cursor must yield an equal cursor for any valid input.
        #[test]
        fn roundtrip_any_cursor(
            last_key in "[a-z]{1,20}",
            predicate_hash in 0u64..u64::MAX,
            sort_hash in 0u64..u64::MAX,
            timestamp in 0i64..2_000_000_000_000i64,
            num_sort_fields in 0usize..4usize,
        ) {
            // Build a cursor with `num_sort_fields` fields.
            let sort_values: Vec<SortValue> = (0..num_sort_fields)
                .map(|i| {
                    let i_i64 = i64::try_from(i).unwrap_or(0);
                    SortValue {
                        field: format!("field{i}"),
                        value: serde_json::Value::Number(serde_json::Number::from(i_i64)),
                        direction: if i % 2 == 0 { SortDirection::Asc } else { SortDirection::Desc },
                    }
                })
                .collect();

            let cursor = CursorData {
                sort_values,
                last_key: last_key.clone(),
                predicate_hash,
                sort_hash,
                timestamp,
            };

            let encoded = encode_cursor(&cursor);
            let decoded = decode_cursor(&encoded).expect("roundtrip must succeed");

            prop_assert_eq!(decoded.last_key, last_key);
            prop_assert_eq!(decoded.predicate_hash, predicate_hash);
            prop_assert_eq!(decoded.sort_hash, sort_hash);
            prop_assert_eq!(decoded.timestamp, timestamp);
            prop_assert_eq!(decoded.sort_values.len(), num_sort_fields);
        }

        /// is_after_cursor with a single ASC field: a strictly greater value is always after.
        #[test]
        fn is_after_asc_greater_always_true(
            cursor_val in 0i64..1000i64,
            record_val in 1001i64..2000i64,
            last_key in "[a-m]{1,10}",
            test_key in "[n-z]{1,10}",
        ) {
            let cursor = CursorData {
                sort_values: vec![SortValue {
                    field: "v".to_string(),
                    value: serde_json::Value::Number(serde_json::Number::from(cursor_val)),
                    direction: SortDirection::Asc,
                }],
                last_key,
                predicate_hash: 0,
                sort_hash: 0,
                timestamp: 0,
            };
            let record = rmpv::Value::Map(vec![(
                rmpv::Value::String("v".into()),
                rmpv::Value::Integer(record_val.into()),
            )]);
            prop_assert!(is_after_cursor(&test_key, &record, &cursor));
        }

        /// is_after_cursor with a single DESC field: a strictly lower value is always after.
        #[test]
        fn is_after_desc_lower_always_true(
            cursor_val in 1001i64..2000i64,
            record_val in 0i64..1000i64,
            last_key in "[a-m]{1,10}",
            test_key in "[n-z]{1,10}",
        ) {
            let cursor = CursorData {
                sort_values: vec![SortValue {
                    field: "v".to_string(),
                    value: serde_json::Value::Number(serde_json::Number::from(cursor_val)),
                    direction: SortDirection::Desc,
                }],
                last_key,
                predicate_hash: 0,
                sort_hash: 0,
                timestamp: 0,
            };
            let record = rmpv::Value::Map(vec![(
                rmpv::Value::String("v".into()),
                rmpv::Value::Integer(record_val.into()),
            )]);
            prop_assert!(is_after_cursor(&test_key, &record, &cursor));
        }
    }
}
