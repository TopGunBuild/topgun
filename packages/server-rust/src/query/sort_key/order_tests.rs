//! The order's axioms, its cross-language vectors and the cursor's encoding of it
//! (TG-SORT-001).

#![allow(clippy::used_underscore_binding)]

use std::cmp::Ordering;

use proptest::prelude::*;
use topgun_core::messages::base::SortDirection;

use super::{SortFieldValue, SortKey};
use crate::query::cursor::{
    build_next_cursor, decode_cursor, encode_cursor, is_after_cursor, CursorData, SortValue,
};

/// Numbers where the order has an edge: signed zeroes, infinities, `NaN`s of both signs.
pub(super) fn edge_number() -> impl Strategy<Value = f64> {
    prop_oneof![
        Just(0.0),
        Just(-0.0),
        Just(f64::INFINITY),
        Just(f64::NEG_INFINITY),
        Just(f64::NAN),
        Just(-f64::NAN),
        Just(f64::from_bits(0x7ff8_0000_0000_0001)),
        any::<u64>().prop_map(f64::from_bits),
    ]
}

/// Any `MsgPack` value, the ones that have no order included.
pub(super) fn any_value() -> impl Strategy<Value = rmpv::Value> {
    prop_oneof![
        Just(rmpv::Value::Nil),
        any::<bool>().prop_map(rmpv::Value::Boolean),
        any::<i64>().prop_map(|i| rmpv::Value::Integer(i.into())),
        any::<u64>().prop_map(|i| rmpv::Value::Integer(i.into())),
        (-3i64..3).prop_map(|i| rmpv::Value::Integer(i.into())),
        edge_number().prop_map(rmpv::Value::F64),
        any::<u32>().prop_map(|bits| rmpv::Value::F32(f32::from_bits(bits))),
        any::<String>().prop_map(rmpv::Value::from),
        "[ab]{0,2}".prop_map(rmpv::Value::from),
        prop::collection::vec(any::<u8>(), 0..3).prop_map(rmpv::Value::Binary),
        any::<i64>().prop_map(|i| rmpv::Value::Array(vec![rmpv::Value::Integer(i.into())])),
        any::<String>()
            .prop_map(|s| rmpv::Value::Map(vec![(rmpv::Value::from("x"), rmpv::Value::from(s))])),
        any::<i8>().prop_map(|t| rmpv::Value::Ext(t, vec![0])),
    ]
}

pub(super) fn direction() -> impl Strategy<Value = SortDirection> {
    prop_oneof![Just(SortDirection::Asc), Just(SortDirection::Desc)]
}

/// One to three fields `f0..`, each with a direction.
fn sort_spec() -> impl Strategy<Value = Vec<(String, SortDirection)>> {
    prop::collection::vec(direction(), 1..4).prop_map(|directions| {
        directions
            .into_iter()
            .enumerate()
            .map(|(i, d)| (format!("f{i}"), d))
            .collect()
    })
}

/// A record that holds some of the fields `f0..f2`.
fn any_record() -> impl Strategy<Value = rmpv::Value> {
    prop::collection::vec(prop::option::of(any_value()), 3).prop_map(|values| {
        rmpv::Value::Map(
            values
                .into_iter()
                .enumerate()
                .filter_map(|(i, v)| Some((rmpv::Value::from(format!("f{i}")), v?)))
                .collect(),
        )
    })
}

/// The template a query's sort gives [`build_next_cursor`].
pub(super) fn template(spec: &[(String, SortDirection)]) -> Vec<SortValue> {
    spec.iter()
        .map(|(field, direction)| SortValue {
            field: field.clone(),
            value: serde_json::Value::Null,
            direction: direction.clone(),
        })
        .collect()
}

fn cursor_of(spec: &[(String, SortDirection)], key: &str, record: &rmpv::Value) -> CursorData {
    decode_cursor(&build_next_cursor(key, record, &template(spec), 0, 0, 0)).expect("decodes")
}

fn f64_value(n: f64) -> SortFieldValue<'static> {
    SortFieldValue::Number(n.into())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(10_000))]

    #[test]
    fn sort_key_order_is_total(
        spec in sort_spec(),
        rows in prop::collection::vec((any_record(), "[ab]{0,2}"), 3),
    ) {
        let keys: Vec<SortKey> =
            rows.iter().map(|(record, key)| SortKey::new(&spec, record, key)).collect();
        for a in &keys {
            prop_assert_eq!(a.cmp(a), Ordering::Equal);
            for b in &keys {
                prop_assert_eq!(a.cmp(b), b.cmp(a).reverse());
                prop_assert_eq!(a == b, a.cmp(b) == Ordering::Equal);
                for c in &keys {
                    if a <= b && b <= c {
                        prop_assert!(a <= c);
                    }
                }
            }
        }
    }

    #[test]
    fn two_rows_are_equal_only_with_one_key(
        spec in sort_spec(),
        a in (any_record(), "[ab]{0,2}"),
        b in (any_record(), "[ab]{0,2}"),
    ) {
        let equal = SortKey::new(&spec, &a.0, &a.1) == SortKey::new(&spec, &b.0, &b.1);
        prop_assert!(!equal || a.1 == b.1);
        // The same record under two keys never ties.
        if a.1 != b.1 {
            prop_assert_ne!(SortKey::new(&spec, &a.0, &a.1), SortKey::new(&spec, &a.0, &b.1));
        }
    }

    #[test]
    fn the_cursor_codec_round_trips(
        value in prop_oneof![
            any::<u64>().prop_map(|bits| f64_value(f64::from_bits(bits))),
            edge_number().prop_map(f64_value),
            any::<bool>().prop_map(SortFieldValue::Bool),
            any::<String>().prop_map(|s| SortFieldValue::Text(s.into())),
            Just(SortFieldValue::Missing),
        ],
        key in any::<String>(),
    ) {
        let cursor = CursorData {
            sort_values: vec![SortValue {
                field: "v".to_string(),
                value: value.to_cursor_json(),
                direction: SortDirection::Asc,
            }],
            last_key: key.clone(),
            predicate_hash: 1,
            sort_hash: 2,
            timestamp: 3,
        };
        let read = decode_cursor(&encode_cursor(&cursor)).expect("decodes");
        prop_assert_eq!(read.last_key, key);
        let back = SortFieldValue::from_cursor_json(&read.sort_values[0].value);
        prop_assert_eq!(&back, &value);
        if let (SortFieldValue::Number(a), SortFieldValue::Number(b)) = (back, value) {
            prop_assert_eq!(a.to_bits(), b.to_bits());
        }
    }

    #[test]
    fn is_after_cursor_equals_the_sort_key_order(
        spec in sort_spec(),
        a in (any_record(), "[ab]{0,2}"),
        b in (any_record(), "[ab]{0,2}"),
    ) {
        let cursor = cursor_of(&spec, &a.1, &a.0);
        prop_assert_eq!(
            is_after_cursor(&b.1, &b.0, &cursor),
            SortKey::new(&spec, &b.0, &b.1) > SortKey::new(&spec, &a.0, &a.1)
        );
    }
}

#[test]
fn extraction_maps_each_kind() {
    #[allow(clippy::cast_precision_loss)]
    fn int(i: i64) -> SortFieldValue<'static> {
        f64_value(i as f64)
    }
    const TWO_53: i64 = 1 << 53;
    let cases: Vec<(rmpv::Value, SortFieldValue)> = vec![
        (rmpv::Value::Nil, SortFieldValue::Missing),
        (rmpv::Value::Boolean(true), SortFieldValue::Bool(true)),
        (rmpv::Value::Integer((-1).into()), int(-1)),
        (rmpv::Value::Integer(TWO_53.into()), int(TWO_53)),
        (rmpv::Value::Integer((TWO_53 + 1).into()), int(TWO_53)),
        (rmpv::Value::Integer((TWO_53 + 2).into()), int(TWO_53 + 2)),
        (rmpv::Value::Integer(i64::MIN.into()), int(i64::MIN)),
        (
            rmpv::Value::Integer(u64::MAX.into()),
            f64_value(18_446_744_073_709_551_616.0),
        ),
        (rmpv::Value::F32(0.1), f64_value(f64::from(0.1f32))),
        (rmpv::Value::F64(0.1), f64_value(0.1)),
        (rmpv::Value::F64(-0.0), f64_value(0.0)),
        (rmpv::Value::F64(-f64::NAN), f64_value(f64::NAN)),
        (rmpv::Value::from("10"), SortFieldValue::Text("10".into())),
        (rmpv::Value::Binary(vec![0xff]), SortFieldValue::Missing),
        (rmpv::Value::Array(vec![1.into()]), SortFieldValue::Missing),
        (rmpv::Value::Map(vec![]), SortFieldValue::Missing),
        (rmpv::Value::Ext(5, vec![0]), SortFieldValue::Missing),
    ];
    for (value, expected) in &cases {
        assert_eq!(&SortFieldValue::from_value(value), expected, "{value:?}");
        let record = rmpv::Value::Map(vec![(rmpv::Value::from("v"), value.clone())]);
        assert_eq!(
            &SortFieldValue::extract("v", &record, "k"),
            expected,
            "{value:?}"
        );
    }

    // A string that is not UTF-8 reaches the server as binary.
    let wire: rmpv::Value = rmp_serde::from_slice(&[0xa1, 0xff]).expect("decodes");
    assert_eq!(SortFieldValue::from_value(&wire), SortFieldValue::Missing);
    // As `rmpv` itself decodes it, a string that has no text.
    let raw = rmpv::decode::read_value(&mut &[0xa1u8, 0xff][..]).expect("decodes");
    assert_eq!(SortFieldValue::from_value(&raw), SortFieldValue::Missing);

    let record = rmpv::Value::Map(vec![
        (rmpv::Value::from(1), rmpv::Value::from("a non-string key")),
        (rmpv::Value::from("v"), rmpv::Value::from(1)),
        (rmpv::Value::from("v"), rmpv::Value::from(2)),
        (rmpv::Value::from("a.b"), rmpv::Value::from(3)),
        (
            rmpv::Value::from("a"),
            rmpv::Value::Map(vec![(rmpv::Value::from("b"), rmpv::Value::from(4))]),
        ),
        (rmpv::Value::from("_key"), rmpv::Value::from("its own")),
    ]);
    let of = |field| SortFieldValue::extract(field, &record, "the key");
    assert_eq!(of("v"), int(1), "the first of two entries counts");
    assert_eq!(of("a.b"), int(3), "a field name is literal");
    assert_eq!(of("1"), SortFieldValue::Missing);
    assert_eq!(of("absent"), SortFieldValue::Missing);
    let key = SortFieldValue::Text("the key".into());
    assert_eq!(of("_key"), key, "the reserved field is the record's key");
    for record in [rmpv::Value::from(5), rmpv::Value::Nil] {
        assert_eq!(
            SortFieldValue::extract("v", &record, "k"),
            SortFieldValue::Missing
        );
        assert_eq!(SortFieldValue::extract("_key", &record, "the key"), key);
    }
}

#[test]
fn an_older_cursor_is_read() {
    let older = [
        (serde_json::json!(5), f64_value(5.0)),
        (serde_json::json!(-1.5), f64_value(-1.5)),
        (
            serde_json::json!(u64::MAX),
            f64_value(18_446_744_073_709_551_616.0),
        ),
        (serde_json::json!("abc"), SortFieldValue::Text("abc".into())),
        (serde_json::json!(true), SortFieldValue::Bool(true)),
        (serde_json::Value::Null, SortFieldValue::Missing),
    ];
    for (json, expected) in older {
        assert_eq!(SortFieldValue::from_cursor_json(&json), expected);
    }
}

#[test]
fn a_crafted_cursor_value_is_missing() {
    let crafted = [
        serde_json::json!([]),
        serde_json::json!([1]),
        serde_json::json!({}),
        serde_json::json!({ "g64": 0 }),
        serde_json::json!({ "f64": "x" }),
        serde_json::json!({ "f64": -1 }),
        serde_json::json!({ "f64": 1.5 }),
        serde_json::json!({ "f64": null }),
        serde_json::json!({ "f64": 0, "x": 0 }),
    ];
    for json in crafted {
        assert_eq!(
            SortFieldValue::from_cursor_json(&json),
            SortFieldValue::Missing,
            "{json}"
        );
        let cursor = CursorData {
            sort_values: vec![SortValue {
                field: "v".to_string(),
                value: json,
                direction: SortDirection::Asc,
            }],
            last_key: "k".to_string(),
            predicate_hash: 0,
            sort_hash: 0,
            timestamp: 0,
        };
        let missing = rmpv::Value::Map(vec![]);
        assert!(is_after_cursor("l", &missing, &cursor));
        assert!(!is_after_cursor("k", &missing, &cursor));
        let number = rmpv::Value::Map(vec![(rmpv::Value::from("v"), rmpv::Value::from(1))]);
        assert!(!is_after_cursor("l", &number, &cursor));
    }
}

#[derive(serde::Deserialize)]
struct Vectors {
    cases: Vec<VectorCase>,
}

#[derive(serde::Deserialize)]
struct VectorCase {
    name: String,
    sort: Vec<(String, SortDirection)>,
    /// `(key, MsgPack of the record, hex)`.
    rows: Vec<(String, String)>,
    order: Vec<String>,
}

/// The vectors the TypeScript client's order is tested against too.
#[test]
fn sort_order_vectors_hold() {
    let vectors: Vectors = serde_json::from_str(include_str!(
        "../../../../core-rust/tests/fixtures/sort_order_vectors.json"
    ))
    .expect("the vectors parse");
    assert_eq!(vectors.cases.len(), 26);
    for case in vectors.cases {
        let mut keys: Vec<SortKey> = case
            .rows
            .iter()
            .map(|(key, record)| {
                let bytes = hex::decode(record).expect("hex");
                let record: rmpv::Value = rmp_serde::from_slice(&bytes).expect("MsgPack");
                SortKey::new(&case.sort, &record, key)
            })
            .collect();
        keys.sort();
        let order: Vec<String> = keys.into_iter().map(|key| key._key).collect();
        assert_eq!(order, case.order, "{}", case.name);
    }
}

/// A local allocation proof, not a CI guard: CI never enables `count-alloc`, and the
/// counters are process-global, so it is meaningful only when run alone and single-threaded:
/// `cargo test --release -p topgun-server --lib --features count-alloc -- --ignored --test-threads=1 comparing_two_keys`
#[cfg(feature = "count-alloc")]
#[test]
#[ignore = "local allocation proof: run single-threaded under count-alloc"]
fn comparing_two_keys_does_not_allocate() {
    let allocations = || stats_alloc::INSTRUMENTED_SYSTEM.stats().allocations;
    let spec = vec![
        ("f0".to_string(), SortDirection::Desc),
        ("f1".to_string(), SortDirection::Asc),
    ];
    let record = |text: &str| {
        rmpv::Value::Map(vec![
            (rmpv::Value::from("f0"), rmpv::Value::from("the same text")),
            (rmpv::Value::from("f1"), rmpv::Value::from(text)),
        ])
    };
    let (a, b) = (record("text a"), record("text b"));
    let (ka, kb) = (SortKey::new(&spec, &a, "ka"), SortKey::new(&spec, &b, "kb"));
    let cursor = cursor_of(&spec, "ka", &a);

    // The counter is live: one formatted string moves it.
    let before = allocations();
    drop(std::hint::black_box(format!("k{}", spec.len())));
    assert!(allocations() > before);

    let before = allocations();
    for _ in 0..1000 {
        std::hint::black_box(ka.cmp(&kb));
        std::hint::black_box(ka == kb);
        std::hint::black_box(is_after_cursor("kb", &b, &cursor));
        std::hint::black_box(is_after_cursor("ka", &a, &cursor));
    }
    let compared = allocations() - before;
    println!(
        "comparing_two_keys allocations={compared} size_of SortKey={} field entry={}",
        std::mem::size_of::<SortKey>(),
        std::mem::size_of::<(SortFieldValue<'static>, SortDirection)>()
    );
    assert_eq!(compared, 0);
}
