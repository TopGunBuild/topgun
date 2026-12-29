//! A server decodes the `opOrigin` and `opOriginFloors` a client sends into its
//! wire types (TG-SYNC-004 (e)), never fails a frame or a request because of
//! their values, and serializes a value without them byte for byte as before.
//!
//! The `*_WITH` / `*_WITHOUT` bytes are what the TypeScript client sends
//! (`serialize` of `packages/core/src/serializer.ts`), embedded as hex. The test
//! "Op origin fields, bytes embedded in the Rust decode test" of
//! `packages/core/src/__tests__/cross-lang-fixtures.test.ts` regenerates them and
//! fails when they differ. One floor is below 2^32 (a msgpack uint) and one is
//! above it (a msgpack float64), as msgpackr packs them.
//!
//! Frames a client encoder does not write (another msgpack number family, a
//! malformed value) are built with `rmpv`; where `rmpv` cannot write the
//! encoding, a placeholder string is spliced out for hand-written bytes.

use rmpv::Value;
use topgun_core::messages::base::{ClientOp, OpOrigin, OpOriginFloors};
use topgun_core::messages::http_sync::HttpSyncRequest;
use topgun_core::messages::sync::OpBatchPayload;
use topgun_core::messages::Message;

const CLIENT_OP_WITH: &str =
    "de0002a474797065a9434c49454e545f4f50a77061796c6f6164de0007a26964a131a76d61704e616d65a56e6f746573a36b6579a26b31a66f7054797065a3505554a67265636f7264de0002a576616c7565a176a974696d657374616d70de0003a66d696c6c6973cb4278bcfe56800000a7636f756e74657201a66e6f64654964a66e6f64652d31a86f704f726967696ed9203031323334353637383961626364656630313233343536373839616263646566ae6f704f726967696e466c6f6f7273de0002d920303132333435363738396162636465663031323334353637383961626364656607d9206666666666666666666666666666666666666666666666666666666666666666cb4200000000000000";
const CLIENT_OP_WITHOUT: &str =
    "de0002a474797065a9434c49454e545f4f50a77061796c6f6164de0005a26964a131a76d61704e616d65a56e6f746573a36b6579a26b31a66f7054797065a3505554a67265636f7264de0002a576616c7565a176a974696d657374616d70de0003a66d696c6c6973cb4278bcfe56800000a7636f756e74657201a66e6f64654964a66e6f64652d31";
const OP_BATCH_WITH: &str =
    "de0002a474797065a84f505f4241544348a77061796c6f6164de0002a36f707391de0006a26964a131a76d61704e616d65a56e6f746573a36b6579a26b31a66f7054797065a3505554a67265636f7264de0002a576616c7565a176a974696d657374616d70de0003a66d696c6c6973cb4278bcfe56800000a7636f756e74657201a66e6f64654964a66e6f64652d31a86f704f726967696ed9203031323334353637383961626364656630313233343536373839616263646566ae6f704f726967696e466c6f6f7273de0002d920303132333435363738396162636465663031323334353637383961626364656607d9206666666666666666666666666666666666666666666666666666666666666666cb4200000000000000";
const OP_BATCH_WITHOUT: &str =
    "de0002a474797065a84f505f4241544348a77061796c6f6164de0001a36f707391de0005a26964a131a76d61704e616d65a56e6f746573a36b6579a26b31a66f7054797065a3505554a67265636f7264de0002a576616c7565a176a974696d657374616d70de0003a66d696c6c6973cb4278bcfe56800000a7636f756e74657201a66e6f64654964a66e6f64652d31";
const OP_BATCH_EMPTY_WITH: &str =
    "de0002a474797065a84f505f4241544348a77061796c6f6164de0002a36f707390ae6f704f726967696e466c6f6f7273de0002d920303132333435363738396162636465663031323334353637383961626364656607d9206666666666666666666666666666666666666666666666666666666666666666cb4200000000000000";
const OP_BATCH_EMPTY_WITHOUT: &str =
    "de0002a474797065a84f505f4241544348a77061796c6f6164de0001a36f707390";
const HTTP_SYNC_REQUEST_WITH: &str =
    "de0004a8636c69656e744964a8636c69656e742d31a9636c69656e74486c63de0003a66d696c6c6973cb4278bcfe56801000a7636f756e74657200a66e6f64654964a66e6f64652d32aa6f7065726174696f6e7391de0006a26964a131a76d61704e616d65a56e6f746573a36b6579a26b31a66f7054797065a3505554a67265636f7264de0002a576616c7565a176a974696d657374616d70de0003a66d696c6c6973cb4278bcfe56800000a7636f756e74657201a66e6f64654964a66e6f64652d31a86f704f726967696ed9203031323334353637383961626364656630313233343536373839616263646566ae6f704f726967696e466c6f6f7273de0002d920303132333435363738396162636465663031323334353637383961626364656607d9206666666666666666666666666666666666666666666666666666666666666666cb4200000000000000";
const HTTP_SYNC_REQUEST_WITHOUT: &str =
    "de0003a8636c69656e744964a8636c69656e742d31a9636c69656e74486c63de0003a66d696c6c6973cb4278bcfe56801000a7636f756e74657200a66e6f64654964a66e6f64652d32aa6f7065726174696f6e7391de0005a26964a131a76d61704e616d65a56e6f746573a36b6579a26b31a66f7054797065a3505554a67265636f7264de0002a576616c7565a176a974696d657374616d70de0003a66d696c6c6973cb4278bcfe56800000a7636f756e74657201a66e6f64654964a66e6f64652d31";

const O: &str = "0123456789abcdef0123456789abcdef";
const F_HI: &str = "ffffffffffffffffffffffffffffffff";
const MAX: u64 = (1 << 53) - 1;

fn bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, b| {
        write!(out, "{b:02x}").expect("write to a String");
        out
    })
}

fn message(hex: &str) -> Message {
    rmp_serde::from_slice(&bytes(hex)).expect("decodes as a Message")
}

fn http(hex: &str) -> HttpSyncRequest {
    rmp_serde::from_slice(&bytes(hex)).expect("decodes as an HttpSyncRequest")
}

fn origin(hex: &str) -> OpOrigin {
    OpOrigin::from_hex(hex).expect("valid origin")
}

/// `F` of the TS frames: `{O: 7, F_HI: 2^33}`, the second a float64.
fn f() -> OpOriginFloors {
    OpOriginFloors::from_pairs([(origin(O), 7), (origin(F_HI), 1 << 33)])
}

// ---------------------------------------------------------------------------
// What the TypeScript client sends decodes into the fields
// ---------------------------------------------------------------------------

#[test]
fn client_op_decodes_its_origin_and_skips_the_floors_key() {
    let Message::ClientOp(mut with) = message(CLIENT_OP_WITH) else {
        panic!("expected CLIENT_OP");
    };
    assert_eq!(with.payload.op_origin, Some(origin(O)));
    with.payload.op_origin = None;
    assert_eq!(Message::ClientOp(with), message(CLIENT_OP_WITHOUT));
}

#[test]
fn op_batch_decodes_the_op_origin_and_the_floors() {
    let Message::OpBatch(mut with) = message(OP_BATCH_WITH) else {
        panic!("expected OP_BATCH");
    };
    assert_eq!(with.payload.ops[0].op_origin, Some(origin(O)));
    assert_eq!(with.payload.op_origin_floors, Some(f()));
    with.payload.ops[0].op_origin = None;
    with.payload.op_origin_floors = None;
    assert_eq!(Message::OpBatch(with), message(OP_BATCH_WITHOUT));
}

#[test]
fn op_less_op_batch_decodes_the_floors() {
    let Message::OpBatch(mut with) = message(OP_BATCH_EMPTY_WITH) else {
        panic!("expected OP_BATCH");
    };
    assert!(with.payload.ops.is_empty());
    assert_eq!(with.payload.op_origin_floors, Some(f()));
    with.payload.op_origin_floors = None;
    assert_eq!(Message::OpBatch(with), message(OP_BATCH_EMPTY_WITHOUT));
}

#[test]
fn http_sync_request_decodes_the_op_origin_and_the_floors() {
    let mut with = http(HTTP_SYNC_REQUEST_WITH);
    let operations = with.operations.as_mut().expect("operations");
    assert_eq!(operations[0].op_origin, Some(origin(O)));
    operations[0].op_origin = None;
    assert_eq!(with.op_origin_floors, Some(f()));
    with.op_origin_floors = None;
    assert_eq!(with, http(HTTP_SYNC_REQUEST_WITHOUT));
}

// ---------------------------------------------------------------------------
// Malformed values decode as absent (or the entry is dropped)
// ---------------------------------------------------------------------------

fn s(v: &str) -> Value {
    Value::String(v.into())
}

/// A placeholder string whose encoding is replaced by `raw` bytes.
struct Raw(&'static str, &'static str);

const INT8_5: Raw = Raw("@raw-int8-5@", "d005");
const INT64_5: Raw = Raw("@raw-int64-5@", "d30000000000000005");
const INT8_NEG: Raw = Raw("@raw-int8-neg@", "d0ff");
const F32_5: Raw = Raw("@raw-f32-5@", "ca40a00000");
const F32_5_5: Raw = Raw("@raw-f32-5.5@", "ca40b00000");
const U64_2P53: Raw = Raw("@raw-u64-2p53@", "cf0020000000000000");
const F64_2P53: Raw = Raw("@raw-f64-2p53@", "cb4340000000000000");
const U64_MAX: Raw = Raw("@raw-u64-max@", "cf001fffffffffffff");
const F64_MAX: Raw = Raw("@raw-f64-max@", "cb433fffffffffffff");
const BAD_UTF8: Raw = Raw(
    "@raw-bad-utf8@",
    "d920ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
);

impl Raw {
    fn value(&self) -> Value {
        s(self.0)
    }
}

fn encode(value: &Value, raws: &[&Raw]) -> Vec<u8> {
    let mut out = Vec::new();
    rmpv::encode::write_value(&mut out, value).expect("encode");
    for raw in raws {
        let mut placeholder = Vec::new();
        rmpv::encode::write_value(&mut placeholder, &raw.value()).expect("encode");
        let at = out
            .windows(placeholder.len())
            .position(|w| w == placeholder)
            .expect("placeholder present");
        out.splice(at..at + placeholder.len(), bytes(raw.1));
    }
    out
}

fn raws_in(value: &Value) -> Vec<&'static Raw> {
    let all: [&'static Raw; 10] = [
        &INT8_5, &INT64_5, &INT8_NEG, &F32_5, &F32_5_5, &U64_2P53, &F64_2P53, &U64_MAX, &F64_MAX,
        &BAD_UTF8,
    ];
    let mut out = Vec::new();
    rmpv::encode::write_value(&mut out, value).expect("encode");
    all.into_iter()
        .filter(|raw| {
            let mut placeholder = Vec::new();
            rmpv::encode::write_value(&mut placeholder, &raw.value()).expect("encode");
            out.windows(placeholder.len()).any(|w| w == placeholder)
        })
        .collect()
}

/// An op map: `before` entries, then the ordinary fields, so a skipped value
/// must leave the decoder positioned for the fields that follow it.
fn op(before: Vec<(Value, Value)>) -> Value {
    let mut entries = before;
    entries.extend([
        (s("id"), s("1")),
        (s("mapName"), s("notes")),
        (s("key"), s("k1")),
        (s("opType"), s("PUT")),
    ]);
    Value::Map(entries)
}

/// The same content sent both ways a client sends it: an `OP_BATCH` frame
/// (the internally tagged `Message` path) and a `POST /sync` body (a direct
/// decode). `payload` entries come first, then `ops` / `operations`.
fn both_ways(op: Value, payload: Vec<(Value, Value)>) -> (Vec<u8>, Vec<u8>) {
    let mut batch = payload.clone();
    batch.push((s("ops"), Value::Array(vec![op.clone()])));
    let frame = Value::Map(vec![
        (s("type"), s("OP_BATCH")),
        (s("payload"), Value::Map(batch)),
    ]);
    let mut body = payload;
    body.extend([
        (s("clientId"), s("client-1")),
        (
            s("clientHlc"),
            Value::Map(vec![
                (s("millis"), Value::from(1)),
                (s("counter"), Value::from(0)),
                (s("nodeId"), s("n")),
            ]),
        ),
        (s("operations"), Value::Array(vec![op])),
    ]);
    let body = Value::Map(body);
    (
        encode(&frame, &raws_in(&frame)),
        encode(&body, &raws_in(&body)),
    )
}

/// Decodes both ways; returns the single op and the floors of each.
fn decode_both(op: Value, payload: Vec<(Value, Value)>) -> [(ClientOp, Option<OpOriginFloors>); 2] {
    let (frame, body) = both_ways(op, payload);
    let batch: OpBatchPayload = match rmp_serde::from_slice::<Message>(&frame) {
        Ok(Message::OpBatch(m)) => m.payload,
        other => panic!("OP_BATCH frame: {other:?}"),
    };
    let request: HttpSyncRequest = match rmp_serde::from_slice(&body) {
        Ok(r) => r,
        Err(e) => panic!("POST /sync body: {e}"),
    };
    let mut operations = request.operations.expect("operations");
    assert_eq!(batch.ops.len(), 1);
    assert_eq!(operations.len(), 1);
    [
        (
            batch.ops.into_iter().next().unwrap(),
            batch.op_origin_floors,
        ),
        (operations.remove(0), request.op_origin_floors),
    ]
}

fn plain_op() -> ClientOp {
    let [(op, _), _] = decode_both(op(vec![]), vec![]);
    op
}

fn junk() -> Vec<(&'static str, Value)> {
    vec![
        (
            "a map",
            Value::Map(vec![(s("a"), Value::Array(vec![s(O)]))]),
        ),
        ("an array", Value::Array(vec![s(O), Value::from(1)])),
        ("a 1 MiB string", s(&"a".repeat(1 << 20))),
    ]
}

/// Every msgpack family no valid origin or floor uses.
fn other_families() -> Vec<(&'static str, Value)> {
    vec![
        ("nil", Value::Nil),
        ("a bool", Value::Boolean(true)),
        ("a bin", Value::Binary(O.as_bytes().to_vec())),
        ("an ext", Value::Ext(1, O.as_bytes().to_vec())),
        ("a non-UTF-8 str", BAD_UTF8.value()),
    ]
}

#[test]
fn a_malformed_op_origin_decodes_as_absent() {
    let mut cases = vec![
        ("a number", Value::from(5)),
        ("31 chars", s(&O[..31])),
        ("33 chars", s(&format!("{O}0"))),
        ("uppercase", s(&O.to_uppercase())),
        ("non-hex", s(&format!("{}g", &O[..31]))),
    ];
    cases.extend(other_families());
    cases.extend(junk());
    let plain = plain_op();
    for (name, value) in cases {
        for (decoded, _) in decode_both(op(vec![(s("opOrigin"), value)]), vec![]) {
            assert_eq!(decoded, plain, "opOrigin as {name}");
        }
    }
}

#[test]
fn a_floors_value_that_is_not_a_map_decodes_as_absent() {
    let mut cases = vec![
        ("an array", Value::Array(vec![s(O), Value::from(7)])),
        ("a string", s(O)),
        ("a number", Value::from(7)),
    ];
    cases.extend(other_families());
    let plain = plain_op();
    for (name, value) in cases {
        let payload = vec![(s("opOriginFloors"), value)];
        for (decoded, floors) in decode_both(op(vec![]), payload) {
            assert_eq!(floors, None, "opOriginFloors as {name}");
            assert_eq!(decoded, plain, "opOriginFloors as {name}");
        }
    }
}

/// Decodes a floors map of `entries`, both ways, and checks the op is intact.
fn floors_of(entries: Vec<(Value, Value)>) -> OpOriginFloors {
    let plain = plain_op();
    let payload = vec![(s("opOriginFloors"), Value::Map(entries))];
    let [(op_a, floors_a), (op_b, floors_b)] = decode_both(op(vec![]), payload);
    assert_eq!(op_a, plain);
    assert_eq!(op_b, plain);
    assert_eq!(floors_a, floors_b, "the frame and the body decode alike");
    floors_a.expect("a map decodes as floors")
}

#[test]
fn an_empty_floors_map_decodes_as_empty_floors() {
    assert!(floors_of(vec![]).is_empty());
}

#[test]
fn a_bad_floor_entry_is_dropped_and_the_next_one_kept() {
    let mut values = vec![
        ("negative", Value::from(-1)),
        ("negative int8", INT8_NEG.value()),
        ("fractional", Value::F64(1.5)),
        ("fractional float32", F32_5_5.value()),
        ("NaN", Value::F64(f64::NAN)),
        ("+inf", Value::F64(f64::INFINITY)),
        ("-inf", Value::F64(f64::NEG_INFINITY)),
        ("a string", s("5")),
        ("2^53 as a uint", U64_2P53.value()),
        ("2^53 as a float64", F64_2P53.value()),
    ];
    values.extend(other_families());
    values.extend(junk());
    for (name, value) in values {
        let floors = floors_of(vec![(s(F_HI), value), (s(O), Value::from(7))]);
        assert_eq!(
            floors,
            OpOriginFloors::from_pairs([(origin(O), 7)]),
            "floor value as {name}"
        );
    }

    let mut keys = vec![
        ("a number", Value::from(1)),
        ("31 chars", s(&O[..31])),
        ("uppercase", s(&O.to_uppercase())),
    ];
    keys.extend(other_families());
    keys.extend(junk());
    for (name, key) in keys {
        let floors = floors_of(vec![(key, Value::from(3)), (s(O), Value::from(7))]);
        assert_eq!(
            floors,
            OpOriginFloors::from_pairs([(origin(O), 7)]),
            "floor key as {name}"
        );
    }
}

#[test]
fn a_floor_in_any_number_family_is_kept_as_the_same_uint() {
    for (name, value, expected) in [
        ("uint 5", Value::from(5), 5),
        ("int8 5", INT8_5.value(), 5),
        ("int64 5", INT64_5.value(), 5),
        ("float32 5.0", F32_5.value(), 5),
        ("float64 5.0", Value::F64(5.0), 5),
        ("2^53 - 1 as a uint", U64_MAX.value(), MAX),
        ("2^53 - 1 as a float64", F64_MAX.value(), MAX),
    ] {
        let floors = floors_of(vec![(s(O), value)]);
        assert_eq!(
            floors,
            OpOriginFloors::from_pairs([(origin(O), expected)]),
            "{name}"
        );
        assert_eq!(floors.get(&origin(O)), Some(expected), "{name}");
    }
}

fn nth(n: u32) -> String {
    format!("{n:032x}")
}

#[test]
fn the_first_64_distinct_origins_are_kept_and_a_kept_one_merges_anywhere() {
    let mut entries: Vec<(Value, Value)> = (0..65).map(|n| (s(&nth(n)), Value::from(n))).collect();
    // The 66th entry repeats a kept origin with a larger value.
    entries.push((s(&nth(2)), Value::from(900)));
    let floors = floors_of(entries);
    assert_eq!(floors.len(), 64);
    let kept: Vec<OpOrigin> = floors.iter().map(|(o, _)| o).collect();
    assert_eq!(kept, (0..64).map(|n| origin(&nth(n))).collect::<Vec<_>>());
    assert_eq!(floors.get(&origin(&nth(64))), None);
    assert_eq!(floors.get(&origin(&nth(2))), Some(900));
    assert_eq!(floors.get(&origin(&nth(1))), Some(1));

    let floors = floors_of(vec![
        (s(O), Value::from(3)),
        (s(O), Value::from(9)),
        (s(O), Value::from(4)),
    ]);
    assert_eq!(floors, OpOriginFloors::from_pairs([(origin(O), 9)]));
}

// ---------------------------------------------------------------------------
// A repeated field key is refused whole (the one carve-out of the lenient decode)
// ---------------------------------------------------------------------------
//
// This section and the next name only types that existed before the fields, so
// they compile against a server without them.

fn rv_s(v: &str) -> rmpv::Value {
    rmpv::Value::String(v.into())
}

fn rv_encode(value: &rmpv::Value) -> Vec<u8> {
    let mut out = Vec::new();
    rmpv::encode::write_value(&mut out, value).expect("encode");
    out
}

fn rv_op(extra: Vec<(rmpv::Value, rmpv::Value)>) -> rmpv::Value {
    let mut entries = vec![(rv_s("mapName"), rv_s("notes")), (rv_s("key"), rv_s("k1"))];
    entries.extend(extra);
    rmpv::Value::Map(entries)
}

fn rv_frame(kind: &str, payload: Vec<(rmpv::Value, rmpv::Value)>) -> Vec<u8> {
    rv_encode(&rmpv::Value::Map(vec![
        (rv_s("type"), rv_s(kind)),
        (rv_s("payload"), rmpv::Value::Map(payload)),
    ]))
}

fn rv_floors() -> rmpv::Value {
    rmpv::Value::Map(vec![(
        rv_s("0123456789abcdef0123456789abcdef"),
        rmpv::Value::from(7),
    )])
}

fn twice(key: &str, value: &rmpv::Value) -> Vec<(rmpv::Value, rmpv::Value)> {
    vec![(rv_s(key), value.clone()), (rv_s(key), value.clone())]
}

#[test]
fn a_repeated_op_origin_or_floors_key_is_refused() {
    let origin = rv_s("0123456789abcdef0123456789abcdef");
    let op_twice = rv_op(twice("opOrigin", &origin));
    let frames = [
        (
            "OP_BATCH op repeating opOrigin",
            rv_frame(
                "OP_BATCH",
                vec![(rv_s("ops"), rmpv::Value::Array(vec![op_twice.clone()]))],
            ),
        ),
        ("OP_BATCH repeating opOriginFloors", {
            let mut payload = vec![(rv_s("ops"), rmpv::Value::Array(vec![rv_op(vec![])]))];
            payload.extend(twice("opOriginFloors", &rv_floors()));
            rv_frame("OP_BATCH", payload)
        }),
        ("CLIENT_OP repeating opOrigin", {
            let rmpv::Value::Map(entries) = op_twice else {
                unreachable!()
            };
            rv_frame("CLIENT_OP", entries)
        }),
    ];
    // Every case is checked before the assertion, so a failure names them all.
    let mut decoded = Vec::new();
    for (name, frame) in frames {
        if let Ok(message) = rmp_serde::from_slice::<Message>(&frame) {
            decoded.push(format!("{name}: {message:?}"));
        }
    }

    let mut body = vec![
        (rv_s("clientId"), rv_s("client-1")),
        (
            rv_s("clientHlc"),
            rmpv::Value::Map(vec![
                (rv_s("millis"), rmpv::Value::from(1)),
                (rv_s("counter"), rmpv::Value::from(0)),
                (rv_s("nodeId"), rv_s("n")),
            ]),
        ),
    ];
    body.extend(twice("opOriginFloors", &rv_floors()));
    if let Ok(request) =
        rmp_serde::from_slice::<HttpSyncRequest>(&rv_encode(&rmpv::Value::Map(body)))
    {
        decoded.push(format!(
            "POST /sync body repeating opOriginFloors: {request:?}"
        ));
    }
    assert!(
        decoded.is_empty(),
        "decoded instead of refused:\n{}",
        decoded.join("\n")
    );
}

// ---------------------------------------------------------------------------
// A value without the fields serializes byte for byte as before
// ---------------------------------------------------------------------------
//
// Each `ORACLE_*` constant is `rmp_serde::to_vec_named` of the decoded frame, as
// the server serialized it before these fields existed (commit f6424a00,
// generated by `print_oracle` below, run there with `--ignored --nocapture`).
// The `/sync` fixture has carried a query since `syncMaps` left the wire, so of
// its constant only the part before `queries` is of that commit.

fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.msgpack"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn oracle_cases() -> Vec<(&'static str, Vec<u8>)> {
    fn reencode_message(bytes: &[u8]) -> Vec<u8> {
        let decoded: Message = rmp_serde::from_slice(bytes).expect("decodes as a Message");
        rmp_serde::to_vec_named(&decoded).expect("serialize")
    }
    fn reencode_http(bytes: &[u8]) -> Vec<u8> {
        let decoded: HttpSyncRequest = rmp_serde::from_slice(bytes).expect("decodes");
        rmp_serde::to_vec_named(&decoded).expect("serialize")
    }
    vec![
        (
            "ORACLE_CLIENT_OP_FIXTURE",
            reencode_message(&fixture("CLIENT_OP")),
        ),
        (
            "ORACLE_OP_BATCH_FIXTURE",
            reencode_message(&fixture("OP_BATCH")),
        ),
        (
            "ORACLE_HTTP_SYNC_REQUEST_FIXTURE",
            reencode_http(&fixture("HTTP_SYNC_REQUEST")),
        ),
        (
            "ORACLE_CLIENT_OP_WITHOUT",
            reencode_message(&bytes(CLIENT_OP_WITHOUT)),
        ),
        (
            "ORACLE_OP_BATCH_WITHOUT",
            reencode_message(&bytes(OP_BATCH_WITHOUT)),
        ),
        (
            "ORACLE_OP_BATCH_EMPTY_WITHOUT",
            reencode_message(&bytes(OP_BATCH_EMPTY_WITHOUT)),
        ),
        (
            "ORACLE_HTTP_SYNC_REQUEST_WITHOUT",
            reencode_http(&bytes(HTTP_SYNC_REQUEST_WITHOUT)),
        ),
    ]
}

#[test]
#[ignore = "generator: prints the oracle constants; run on the base commit"]
fn print_oracle() {
    for (name, reencoded) in oracle_cases() {
        println!("const {name}: &str =\n    \"{}\";", hex(&reencoded));
    }
}

const ORACLE_CLIENT_OP_FIXTURE: &str =
    "82a474797065a9434c49454e545f4f50a77061796c6f616485a26964a46f702d31a76d61704e616d65a57573657273a36b6579a6757365722d31a66f7054797065a3505554a67265636f726483a576616c756582a46e616d65a5416c696365a36167651ea974696d657374616d7083a66d696c6c6973cf0000018bcfe56800a7636f756e74657201a66e6f64654964a66e6f64652d31a574746c4d73cdea60";
const ORACLE_OP_BATCH_FIXTURE: &str =
    "82a474797065a84f505f4241544348a77061796c6f616483a36f70739284a26964a46f702d31a76d61704e616d65a57573657273a36b6579a6757365722d31a67265636f726482a576616c7565a5416c696365a974696d657374616d7083a66d696c6c6973cf0000018bcfe56800a7636f756e74657201a66e6f64654964a66e6f64652d3184a26964a46f702d32a76d61704e616d65a57573657273a36b6579a6757365722d32a67265636f726482a576616c7565a3426f62a974696d657374616d7083a66d696c6c6973cf0000018bcfe56801a7636f756e74657200a66e6f64654964a66e6f64652d32ac7772697465436f6e6365726ea64d454d4f5259a774696d656f7574cd1388";
const ORACLE_HTTP_SYNC_REQUEST_FIXTURE: &str =
    "84a8636c69656e744964a8636c69656e742d31a9636c69656e74486c6383a66d696c6c6973cf0000018bcfe56800a7636f756e74657201a66e6f64654964a66e6f64652d31aa6f7065726174696f6e739184a26964a46f702d31a76d61704e616d65a57573657273a36b6579a6757365722d31a67265636f726482a576616c7565a5416c696365a974696d657374616d7083a66d696c6c6973cf0000018bcfe56800a7636f756e74657201a66e6f64654964a66e6f64652d31a7717565726965739183a771756572794964a3712d31a76d61704e616d65a57573657273a5717565727982a5776865726581a6616374697665c3a56c696d69740a";
const ORACLE_CLIENT_OP_WITHOUT: &str =
    "82a474797065a9434c49454e545f4f50a77061796c6f616485a26964a131a76d61704e616d65a56e6f746573a36b6579a26b31a66f7054797065a3505554a67265636f726482a576616c7565a176a974696d657374616d7083a66d696c6c6973cf0000018bcfe56800a7636f756e74657201a66e6f64654964a66e6f64652d31";
const ORACLE_OP_BATCH_WITHOUT: &str =
    "82a474797065a84f505f4241544348a77061796c6f616481a36f70739185a26964a131a76d61704e616d65a56e6f746573a36b6579a26b31a66f7054797065a3505554a67265636f726482a576616c7565a176a974696d657374616d7083a66d696c6c6973cf0000018bcfe56800a7636f756e74657201a66e6f64654964a66e6f64652d31";
const ORACLE_OP_BATCH_EMPTY_WITHOUT: &str =
    "82a474797065a84f505f4241544348a77061796c6f616481a36f707390";
const ORACLE_HTTP_SYNC_REQUEST_WITHOUT: &str =
    "83a8636c69656e744964a8636c69656e742d31a9636c69656e74486c6383a66d696c6c6973cf0000018bcfe56801a7636f756e74657200a66e6f64654964a66e6f64652d32aa6f7065726174696f6e739185a26964a131a76d61704e616d65a56e6f746573a36b6579a26b31a66f7054797065a3505554a67265636f726482a576616c7565a176a974696d657374616d7083a66d696c6c6973cf0000018bcfe56800a7636f756e74657201a66e6f64654964a66e6f64652d31";

#[test]
fn a_value_without_the_fields_serializes_as_before() {
    let oracle = [
        ("ORACLE_CLIENT_OP_FIXTURE", ORACLE_CLIENT_OP_FIXTURE),
        ("ORACLE_OP_BATCH_FIXTURE", ORACLE_OP_BATCH_FIXTURE),
        (
            "ORACLE_HTTP_SYNC_REQUEST_FIXTURE",
            ORACLE_HTTP_SYNC_REQUEST_FIXTURE,
        ),
        ("ORACLE_CLIENT_OP_WITHOUT", ORACLE_CLIENT_OP_WITHOUT),
        ("ORACLE_OP_BATCH_WITHOUT", ORACLE_OP_BATCH_WITHOUT),
        (
            "ORACLE_OP_BATCH_EMPTY_WITHOUT",
            ORACLE_OP_BATCH_EMPTY_WITHOUT,
        ),
        (
            "ORACLE_HTTP_SYNC_REQUEST_WITHOUT",
            ORACLE_HTTP_SYNC_REQUEST_WITHOUT,
        ),
    ];
    let cases = oracle_cases();
    assert_eq!(cases.len(), oracle.len());
    for ((name, reencoded), (oracle_name, expected)) in cases.into_iter().zip(oracle) {
        assert_eq!(name, oracle_name);
        assert_eq!(hex(&reencoded), expected, "{name}");
    }
}
