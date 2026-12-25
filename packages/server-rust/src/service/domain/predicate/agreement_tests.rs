//! Filters mean the same on the server and on the client, and permission
//! policies keep the meaning they have (TG-PRED-001, TG-AUTHZ-002).

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use rmpv::Value as V;
use topgun_core::messages::base::{PredicateNode, PredicateOp, Query};

use super::{
    evaluate_policy_condition_on, evaluate_predicate, evaluate_where, execute_query,
    is_bad_pattern, matches_query, patterns_of, EvalContext,
};
use crate::dag::converter::QueryToDagConverter;
use crate::dag::coordinator::make_supplier_from_descriptor;
use crate::dag::executor::{VecDequeInbox, VecDequeOutbox};
use crate::dag::processors::inject_key;
use crate::dag::types::ProcessorType;
use crate::storage::datastores::NullDataStore;
use crate::storage::factory::RecordStoreFactory;
use crate::storage::impls::StorageConfig;

fn text(s: &str) -> V {
    V::from(s)
}

fn object(fields: &[(&str, V)]) -> V {
    V::Map(
        fields
            .iter()
            .map(|(name, value)| (text(name), value.clone()))
            .collect(),
    )
}

fn xy() -> V {
    object(&[("x", V::from(1)), ("y", V::from(2))])
}

fn yx() -> V {
    object(&[("y", V::from(2)), ("x", V::from(1))])
}

fn leaf(op: PredicateOp, attribute: &str, value: Option<V>) -> PredicateNode {
    PredicateNode {
        op,
        attribute: Some(attribute.to_string()),
        value,
        ..Default::default()
    }
}

fn not(child: PredicateNode) -> PredicateNode {
    PredicateNode {
        op: PredicateOp::Not,
        children: Some(vec![child]),
        ..Default::default()
    }
}

// ---- Permission policies ----

/// One malformed condition of each kind (TG-AUTHZ-003), on the field `f`: twelve
/// comparisons, then four combinators.
pub(crate) fn malformed_examples() -> Vec<(&'static str, PredicateNode)> {
    use PredicateOp as Op;
    let given = |op, value| leaf(op, "f", Some(value));
    let of = |op, children| PredicateNode {
        op,
        children,
        ..Default::default()
    };
    let good = || given(Op::Eq, text("abc"));
    vec![
        ("no value", leaf(Op::Eq, "f", None)),
        (
            "no attribute",
            PredicateNode {
                attribute: None,
                ..good()
            },
        ),
        ("an empty attribute", leaf(Op::Eq, "", Some(text("abc")))),
        ("gt, a boolean", given(Op::Gt, V::from(true))),
        ("in, nulls only", given(Op::In, V::Array(vec![V::Nil]))),
        (
            "between, one bound",
            given(Op::Between, V::Array(vec![V::from(1)])),
        ),
        (
            "startsWith, a list",
            given(Op::StartsWith, V::Array(vec![text("a")])),
        ),
        ("endsWith, a number", given(Op::EndsWith, V::from(5))),
        ("regex, a number", given(Op::Regex, V::from(5))),
        ("regex, a bad pattern", given(Op::Regex, text("("))),
        ("like, a number", given(Op::Like, V::from(5))),
        (
            "like, over the size limit",
            given(Op::Like, text(&"_".repeat(500_000))),
        ),
        ("and without children", of(Op::And, None)),
        ("or without children", of(Op::Or, None)),
        ("not of nothing", of(Op::Not, Some(vec![]))),
        ("not of two", of(Op::Not, Some(vec![good(), good()]))),
    ]
}

/// The answers for an allow and for a deny, as `evaluate_key` asks for them.
fn policy_answers(condition: &PredicateNode, auth: Option<&V>, data: &V) -> (bool, bool) {
    let resource = object(&[("map", text("m")), ("key", text("k"))]);
    let ctx = EvalContext { auth, data };
    (
        evaluate_policy_condition_on(condition, &ctx, false, &resource),
        evaluate_policy_condition_on(condition, &ctx, true, &resource),
    )
}

/// One line per value of the record's field `f`, one sign per given value: `1`
/// where the condition holds, `?` where it is unknown.
fn policy_matrix(op: &PredicateOp) -> String {
    let fields = [
        None,
        Some(V::Nil),
        Some(V::from(5)),
        Some(text("abc")),
        Some(text("5")),
        Some(V::from(true)),
        Some(V::Array(vec![])),
        Some(V::Array(vec![V::from(5), text("abc"), V::Nil])),
        Some(V::Array(vec![xy()])),
        Some(xy()),
        Some(V::Binary(vec![1, 2])),
    ];
    let given = [
        None,
        Some(V::Nil),
        Some(V::from(5)),
        Some(V::from(5.0)),
        Some(V::from(4)),
        Some(text("abc")),
        Some(text("a%")),
        Some(text("^A")),
        Some(text("c")),
        Some(text("")),
        Some(V::from(true)),
        Some(V::Array(vec![])),
        Some(V::Array(vec![V::from(5), text("abc")])),
        Some(V::Array(vec![V::from(4), V::from(6)])),
        Some(V::Array(vec![V::Nil])),
        Some(V::Array(vec![V::from(5), V::Nil])),
        Some(xy()),
        Some(yx()),
        Some(V::Array(vec![yx()])),
        Some(V::Binary(vec![1, 2])),
    ];
    let mut out = String::new();
    for field in &fields {
        let data = object(
            &field
                .iter()
                .map(|value| ("f", value.clone()))
                .collect::<Vec<_>>(),
        );
        for value in &given {
            let condition = leaf(op.clone(), "f", value.clone());
            out.push(match policy_answers(&condition, None, &data) {
                (true, true) => '1',
                (false, false) => '.',
                (false, true) => '?',
                (true, false) => panic!("unknown opens access in {op:?} on {field:?}"),
            });
        }
        out.push('\n');
    }
    out
}

/// What [`policy_matrix`] gave before queries got answers of their own, and `?`
/// where the given value is malformed (TG-AUTHZ-003): in every row then, because
/// the record is not asked.
const POLICY_ANSWERS: [(PredicateOp, [&str; 11]); 16] = [
    (
        PredicateOp::Eq,
        [
            "?...................",
            "?...................",
            "?.11................",
            "?....1..............",
            "?...................",
            "?.........1.........",
            "?..........1........",
            "?...................",
            "?...................",
            "?...............1...",
            "?..................1",
        ],
    ),
    (
        PredicateOp::Neq,
        [
            "?...................",
            "?...................",
            "?1..1111111111111111",
            "?1111.11111111111111",
            "?1111111111111111111",
            "?111111111.111111111",
            "?1111111111.11111111",
            "?1111111111111111111",
            "?1111111111111111111",
            "?111111111111111.111",
            "?111111111111111111.",
        ],
    ),
    (
        PredicateOp::Gt,
        [
            "??........??????????",
            "??........??????????",
            "??..1.....??????????",
            "??....11.1??????????",
            "??.......1??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
        ],
    ),
    (
        PredicateOp::Gte,
        [
            "??........??????????",
            "??........??????????",
            "??111.....??????????",
            "??...111.1??????????",
            "??.......1??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
        ],
    ),
    (
        PredicateOp::Lt,
        [
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??......1.??????????",
            "??...1111.??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
        ],
    ),
    (
        PredicateOp::Lte,
        [
            "??........??????????",
            "??........??????????",
            "??11......??????????",
            "??...1..1.??????????",
            "??...1111.??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
            "??........??????????",
        ],
    ),
    (
        PredicateOp::Like,
        [
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????11...??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
        ],
    ),
    (
        PredicateOp::Regex,
        [
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????1..11??????????",
            "?????....1??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
        ],
    ),
    (
        PredicateOp::In,
        [
            "?.............?.....",
            "?.............?.....",
            "?...........1.?1....",
            "?...........1.?.....",
            "?.............?.....",
            "?.............?.....",
            "?.............?.....",
            "?111.1........?.....",
            "?.............?.1...",
            "?.............?.....",
            "?.............?.....",
        ],
    ),
    (
        PredicateOp::Between,
        [
            "?????????????.??????",
            "?????????????.??????",
            "?????????????1??????",
            "?????????????.??????",
            "?????????????.??????",
            "?????????????.??????",
            "?????????????.??????",
            "?????????????.??????",
            "?????????????.??????",
            "?????????????.??????",
            "?????????????.??????",
        ],
    ),
    (
        PredicateOp::IsNull,
        [
            "11111111111111111111",
            "11111111111111111111",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::IsNotNull,
        [
            "....................",
            "....................",
            "11111111111111111111",
            "11111111111111111111",
            "11111111111111111111",
            "11111111111111111111",
            "11111111111111111111",
            "11111111111111111111",
            "11111111111111111111",
            "11111111111111111111",
            "11111111111111111111",
        ],
    ),
    (
        PredicateOp::ContainsAll,
        [
            "?...................",
            "?...................",
            "?...................",
            "?...................",
            "?...................",
            "?...................",
            "?..........1........",
            "?111.1.....11.11....",
            "?..........1....1...",
            "?...................",
            "?...................",
        ],
    ),
    (
        PredicateOp::ContainsAny,
        [
            "?...................",
            "?...................",
            "?...................",
            "?...................",
            "?...................",
            "?...................",
            "?...................",
            "?111.1......1.11....",
            "?...............1...",
            "?...................",
            "?...................",
        ],
    ),
    (
        PredicateOp::StartsWith,
        [
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????1...1??????????",
            "?????....1??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
        ],
    ),
    (
        PredicateOp::EndsWith,
        [
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????1..11??????????",
            "?????....1??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
            "?????.....??????????",
        ],
    ),
];

/// An allow that begins to match admits what it refused, and a deny that stops
/// matching admits what it forbade: whatever changes in queries, a stored
/// condition answers as it did (TG-PRED-001, TG-AUTHZ-002). Only a malformed
/// node is unknown, which can do neither (TG-AUTHZ-003).
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "the table of conditions is its length"
)]
fn policy_conditions_keep_their_answers() {
    type Case<'a> = (&'a str, PredicateNode, Option<&'a V>, (bool, bool));
    use PredicateOp as Op;

    for (op, rows) in POLICY_ANSWERS {
        let actual = policy_matrix(&op);
        assert!(
            actual.lines().eq(rows),
            "{op:?} answers\n{actual}not\n{rows:#?}"
        );
    }

    let long = r"ab\.\*".repeat(500_000 / 6);
    let data = object(&[
        ("o", xy()),
        ("list", V::Array(vec![xy()])),
        ("nested", object(&[("o", xy())])),
        ("nil", V::Nil),
        ("t", text(r"a\%b")),
        ("long", text(&"ab.*".repeat(500_000 / 6))),
        ("other", V::from(1)),
        ("f", text("abc")),
        ("nums", V::Array(vec![V::from(5)])),
        ("off", V::from(false)),
        ("zero", V::from(0)),
        ("empty", text("")),
        ("good", text("^a")),
        ("bad", text("(")),
        ("_key", text("own")),
        (
            "auth",
            object(&[("id", text("mallory")), ("level", V::from(9))]),
        ),
    ]);
    let alice = object(&[("id", text("alice")), ("team", V::Nil)]);
    let given = |op, attribute, value| leaf(op, attribute, Some(value));
    let referred = |op, attribute, value_ref: &str| PredicateNode {
        value_ref: Some(value_ref.to_string()),
        ..leaf(op, attribute, None)
    };
    let of = |op| PredicateNode {
        op,
        children: Some(vec![]),
        ..Default::default()
    };
    let (yes, no) = ((true, true), (false, false));
    let unknown = (false, true);

    let table: Vec<Case> = vec![
        // Objects are compared with the order of their names.
        ("eq, one order", given(Op::Eq, "o", xy()), None, yes),
        ("eq, another order", given(Op::Eq, "o", yx()), None, no),
        ("neq, another order", given(Op::Neq, "o", yx()), None, yes),
        (
            "in, another order",
            given(Op::In, "o", V::Array(vec![yx()])),
            None,
            no,
        ),
        (
            "in, an object of a list",
            given(Op::In, "list", yx()),
            None,
            no,
        ),
        (
            "containsAll, another order",
            given(Op::ContainsAll, "list", V::Array(vec![yx()])),
            None,
            no,
        ),
        (
            "containsAny, another order",
            given(Op::ContainsAny, "list", V::Array(vec![yx()])),
            None,
            no,
        ),
        (
            "eq, another order inside",
            given(Op::Eq, "nested", object(&[("o", yx())])),
            None,
            no,
        ),
        (
            "eq by reference",
            referred(Op::Eq, "o", "data.nested.o"),
            None,
            yes,
        ),
        (
            "neq to a null field",
            referred(Op::Neq, "other", "data.nil"),
            None,
            yes,
        ),
        // `auth` is the caller, never the record's field.
        ("no caller", leaf(Op::IsNull, "auth", None), None, yes),
        (
            "no caller, not null",
            leaf(Op::IsNotNull, "auth", None),
            None,
            no,
        ),
        (
            "no caller, a field",
            leaf(Op::IsNull, "auth.id", None),
            None,
            yes,
        ),
        (
            "no caller, a field not null",
            leaf(Op::IsNotNull, "auth.level", None),
            None,
            no,
        ),
        ("a caller", leaf(Op::IsNull, "auth", None), Some(&alice), no),
        (
            "a caller, not null",
            leaf(Op::IsNotNull, "auth", None),
            Some(&alice),
            yes,
        ),
        (
            "a caller's field",
            leaf(Op::IsNotNull, "auth.id", None),
            Some(&alice),
            yes,
        ),
        (
            "a field the caller lacks",
            leaf(Op::IsNull, "auth.level", None),
            Some(&alice),
            yes,
        ),
        (
            "a null field of the caller",
            leaf(Op::IsNull, "auth.team", None),
            Some(&alice),
            yes,
        ),
        (
            "the caller's id",
            given(Op::Eq, "auth.id", text("alice")),
            Some(&alice),
            yes,
        ),
        (
            "the record's auth.id",
            given(Op::Eq, "auth.id", text("mallory")),
            Some(&alice),
            no,
        ),
        (
            "an unresolved field",
            given(Op::Eq, "auth.level", V::from(9)),
            Some(&alice),
            unknown,
        ),
        (
            "not of an unresolved field",
            not(given(Op::Eq, "auth.level", V::from(9))),
            Some(&alice),
            unknown,
        ),
        // `_key` is a field of the record.
        ("_key", given(Op::Eq, "_key", text("own")), None, yes),
        (
            "_key, the record's key",
            given(Op::Eq, "_key", text("k")),
            None,
            no,
        ),
        (
            "resource.key",
            given(Op::Eq, "resource.key", text("k")),
            None,
            yes,
        ),
        // A backslash escapes nothing in `like`.
        (
            "like, a backslash",
            given(Op::Like, "t", text(r"a\%")),
            None,
            yes,
        ),
        (
            "like, a backslash before a wildcard",
            given(Op::Like, "t", text(r"%\%c")),
            None,
            no,
        ),
        // Every pattern is compiled, and one that does not compile is unknown.
        (
            "regex, a literal",
            given(Op::Regex, "t", text(r"a\\%")),
            None,
            yes,
        ),
        (
            "regex, a literal that is not there",
            given(Op::Regex, "t", text(r"a\.")),
            None,
            no,
        ),
        (
            "regex, a literal over the size limit",
            given(Op::Regex, "long", text(&long)),
            None,
            unknown,
        ),
        (
            "regex, not of one over the limit",
            not(given(Op::Regex, "long", text(&long))),
            None,
            unknown,
        ),
        (
            "regex, a bad one",
            given(Op::Regex, "t", text("(")),
            None,
            unknown,
        ),
        (
            "regex, not of a bad one",
            not(given(Op::Regex, "t", text("("))),
            None,
            unknown,
        ),
        (
            "not eq of a missing field",
            not(given(Op::Eq, "absent", V::from(1))),
            None,
            yes,
        ),
        (
            "an operator of the caller's list",
            given(Op::In, "auth.id", V::Array(vec![V::Nil, text("alice")])),
            Some(&alice),
            yes,
        ),
        // A pattern of a reference is compiled before the field is read.
        (
            "regex by reference",
            referred(Op::Regex, "f", "data.good"),
            None,
            yes,
        ),
        (
            "regex by reference, a bad one",
            referred(Op::Regex, "f", "data.bad"),
            None,
            unknown,
        ),
        (
            "regex by reference, a bad one on a missing field",
            referred(Op::Regex, "absent", "data.bad"),
            None,
            unknown,
        ),
        (
            "like by reference, one over the limit on a missing field",
            referred(Op::Like, "absent", "data.long"),
            None,
            unknown,
        ),
        // Any other value of a reference keeps its answer.
        (
            "startsWith by reference, a number",
            referred(Op::StartsWith, "f", "data.zero"),
            None,
            no,
        ),
        (
            "a reference that finds nothing",
            referred(Op::Regex, "f", "data.absent"),
            None,
            no,
        ),
        (
            "a bad value beside a good reference",
            PredicateNode {
                value: Some(text("(")),
                ..referred(Op::Regex, "f", "data.good")
            },
            None,
            yes,
        ),
        // Well-formed, whether anything meets it or not.
        ("and of nothing", of(Op::And), None, yes),
        ("or of nothing", of(Op::Or), None, no),
        ("in nothing", given(Op::In, "f", V::Array(vec![])), None, no),
        (
            "containsAny of nothing",
            given(Op::ContainsAny, "nums", V::Array(vec![])),
            None,
            no,
        ),
        (
            "between, upside down",
            given(Op::Between, "zero", V::Array(vec![V::from(9), V::from(1)])),
            None,
            no,
        ),
        (
            "in, one value on a list",
            given(Op::In, "nums", V::from(5)),
            None,
            yes,
        ),
        ("lt, the empty text", given(Op::Lt, "f", text("")), None, no),
        ("eq, false", given(Op::Eq, "off", V::from(false)), None, yes),
        ("eq, zero", given(Op::Eq, "zero", V::from(0)), None, yes),
        (
            "eq, the empty text",
            given(Op::Eq, "empty", text("")),
            None,
            yes,
        ),
    ];
    let negated = |(allow, deny): (bool, bool)| (!deny, !allow);
    for (name, condition, auth, expected) in table {
        assert_eq!(policy_answers(&condition, auth, &data), expected, "{name}");
        assert_eq!(
            policy_answers(&not(condition), auth, &data),
            negated(expected),
            "not of: {name}"
        );
    }

    // A malformed node is unknown whatever the record holds, and without one.
    let mut malformed = malformed_examples();
    for (name, op) in [("isNull", Op::IsNull), ("isNotNull", Op::IsNotNull)] {
        malformed.push((
            name,
            PredicateNode {
                op: op.clone(),
                ..Default::default()
            },
        ));
        malformed.push((name, leaf(op, "", None)));
    }
    for (name, bounds) in [
        ("between, three", vec![V::from(1), V::from(2), V::from(3)]),
        ("between, a null", vec![V::Nil, V::from(5)]),
        ("between, a mixed pair", vec![V::from(1), text("b")]),
    ] {
        malformed.push((name, given(Op::Between, "zero", V::Array(bounds))));
    }
    for (name, condition) in malformed {
        let negation = not(condition.clone());
        for data in [&data, &object(&[]), &V::Nil] {
            assert_eq!(policy_answers(&condition, None, data), unknown, "{name}");
            assert_eq!(
                policy_answers(&negation, None, data),
                unknown,
                "not of: {name}"
            );
        }
    }
}

// ---- Queries ----

thread_local! {
    /// How often two names of objects were compared on this thread.
    pub(super) static NAME_COMPARISONS: Cell<u64> = const { Cell::new(0) };
}

/// A vector as this file reads it: the wire form alone.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Vector {
    name: String,
    #[serde(default)]
    literal: bool,
    expect: Option<bool>,
    /// Of a difference: a boolean, or `"refused"`.
    server: Option<serde_json::Value>,
    record_hex: String,
    filter_hex: String,
}

#[derive(serde::Deserialize)]
struct Vectors {
    cases: Vec<Vector>,
    differences: Vec<Vector>,
}

fn vectors() -> Vectors {
    serde_json::from_str(include_str!(
        "../../../../../core-rust/tests/fixtures/predicate_vectors.json"
    ))
    .expect("the vectors parse")
}

fn bytes_of(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
        .collect()
}

impl Vector {
    fn record(&self) -> V {
        rmp_serde::from_slice(&bytes_of(&self.record_hex)).expect("the record decodes")
    }

    /// `None` for a filter this server cannot decode.
    fn query(&self) -> Option<Query> {
        rmp_serde::from_slice(&bytes_of(&self.filter_hex)).ok()
    }
}

/// Whether the server refuses the query for one of its patterns.
fn has_bad_pattern(predicate: &PredicateNode) -> bool {
    patterns_of(predicate).into_iter().any(is_bad_pattern)
}

/// The key of every record of the vectors.
const KEY: &str = "k";

/// Whether the first answer of a query has the record: its plan is made, and the
/// record sent through the filter of it, as the scan emits it.
fn planned(query: &Query, record: &V) -> bool {
    let plan = QueryToDagConverter::convert_query(query, "m", &HashMap::new()).expect("a plan");
    let Some(vertex) = (plan.vertices.iter()).find(|v| v.processor_type == ProcessorType::Filter)
    else {
        return true;
    };
    let factory = RecordStoreFactory::new(
        StorageConfig::default(),
        Arc::new(NullDataStore),
        Vec::new(),
    );
    let mut filter = make_supplier_from_descriptor(vertex, Arc::new(factory))
        .expect("a filter")
        .get(1)
        .remove(0);
    let (mut inbox, mut outbox) = (VecDequeInbox::new(1), VecDequeOutbox::new(1, 1));
    inbox.push(inject_key(KEY, record.clone()));
    filter.process(0, &mut inbox, &mut outbox).expect("filters");
    let passed = outbox.drain_bucket(0).count();
    passed == 1
}

fn answer(predicate: &PredicateNode, data: &V) -> bool {
    evaluate_predicate(predicate, &EvalContext::data_only(data))
}

/// The name of an operator. An operator added to the enum does not compile here
/// without one, and `the_vectors_hold` then asks for a case of it.
fn name_of(op: &PredicateOp) -> &'static str {
    match op {
        PredicateOp::Eq => "eq",
        PredicateOp::Neq => "neq",
        PredicateOp::Gt => "gt",
        PredicateOp::Gte => "gte",
        PredicateOp::Lt => "lt",
        PredicateOp::Lte => "lte",
        PredicateOp::Like => "like",
        PredicateOp::Regex => "regex",
        PredicateOp::And => "and",
        PredicateOp::Or => "or",
        PredicateOp::Not => "not",
        PredicateOp::In => "in",
        PredicateOp::Between => "between",
        PredicateOp::IsNull => "isNull",
        PredicateOp::IsNotNull => "isNotNull",
        PredicateOp::ContainsAll => "containsAll",
        PredicateOp::ContainsAny => "containsAny",
        PredicateOp::StartsWith => "startsWith",
        PredicateOp::EndsWith => "endsWith",
    }
}

const OPERATORS: usize = 19;

fn operators_of(predicate: &PredicateNode, seen: &mut BTreeSet<&'static str>) {
    seen.insert(name_of(&predicate.op));
    for child in predicate.children.iter().flatten() {
        operators_of(child, seen);
    }
}

/// The same predicate with patterns that are no longer the escaped form of a
/// text, so they are compiled.
fn compiled(mut predicate: PredicateNode) -> PredicateNode {
    if predicate.op == PredicateOp::Regex {
        let pattern = predicate
            .value
            .as_ref()
            .and_then(V::as_str)
            .expect("a pattern");
        predicate.value = Some(text(&format!("(?:{pattern})")));
    }
    predicate.children = predicate
        .children
        .map(|children| children.into_iter().map(compiled).collect());
    predicate
}

/// TG-PRED-001: the vectors the client is tested against too.
#[test]
fn the_vectors_hold() {
    let Vectors { cases, differences } = vectors();
    assert_eq!((cases.len(), differences.len()), (272, 32));
    assert_eq!(cases.iter().filter(|case| case.literal).count(), 21);

    let mut wrong = Vec::new();
    let mut seen = BTreeSet::new();
    for case in &cases {
        let query = case.query().expect("the filter decodes");
        let (record, expected) = (case.record(), case.expect.expect("an answer"));
        if matches_query(&query, Some(KEY), &record) != expected {
            wrong.push(format!("{}: live", case.name));
        }
        if planned(&query, &record) != expected {
            wrong.push(format!("{}: first answer", case.name));
        }
        let Some(predicate) = query.predicate else {
            continue;
        };
        operators_of(&predicate, &mut seen);
        if has_bad_pattern(&predicate) {
            wrong.push(format!("{}: refused", case.name));
        }
        if case.literal && answer(&compiled(predicate), &record) != expected {
            wrong.push(format!("{}: compiled", case.name));
        }
    }
    for case in &differences {
        let actual = match case.query() {
            Some(query) if !query.predicate.as_ref().is_some_and(has_bad_pattern) => {
                matches_query(&query, Some(KEY), &case.record()).into()
            }
            _ => serde_json::Value::from("refused"),
        };
        if Some(&actual) != case.server.as_ref() {
            wrong.push(format!("{}: {actual}", case.name));
        }
    }
    assert!(wrong.is_empty(), "{} of them: {wrong:#?}", wrong.len());
    assert_eq!(seen.len(), OPERATORS, "an operator has no case: {seen:?}");
}

/// TG-PRED-001: no leaf of a query matches a null it is given. A null off the
/// wire decodes to no value at all, so the vectors do not show this.
#[test]
fn a_null_value_given_to_a_leaf_matches_nothing() {
    for (op, _) in POLICY_ANSWERS {
        if matches!(op, PredicateOp::IsNull | PredicateOp::IsNotNull) {
            continue;
        }
        let given = leaf(op.clone(), "a", Some(V::Nil));
        for a in [V::from(1), text("x"), V::Array(vec![V::Nil]), xy(), V::Nil] {
            let data = object(&[("a", a)]);
            assert!(!answer(&given, &data), "{op:?} on {data}");
            assert!(answer(&not(given.clone()), &data), "not {op:?} on {data}");
        }
    }
}

/// TG-PRED-001: a client sends null for a value its caller does not have, so a
/// null in `where` selects no row: not one whose field is null either.
#[test]
fn a_null_value_in_where_matches_nothing() {
    let wanted = |value| HashMap::from([("o".to_string(), value)]);
    for o in [V::Nil, text("bob")] {
        assert!(!evaluate_where(&wanted(V::Nil), &object(&[("o", o)])));
    }
    assert!(!evaluate_where(&wanted(V::Nil), &object(&[])));
    assert!(evaluate_where(&wanted(yx()), &object(&[("o", xy())])));
}

/// TG-PRED-001: without a key, as in a filter over HTTP `/sync` and in vector and
/// hybrid search, `_key` is a field like any other. HTTP `/sync` asks twice, by
/// `evaluate_where` and by `execute_query`, which have to agree.
#[test]
fn without_a_key_the_name_is_a_field() {
    let data = object(&[("_key", text("own")), ("a", object(&[("b", V::from(1))]))]);
    let own = leaf(PredicateOp::Eq, "_key", Some(text("own")));
    assert!(answer(&own, &data));
    for (name, value, expected) in [
        ("_key", text("own"), true),
        ("_key", text(KEY), false),
        ("a.b", V::from(1), true),
        ("a.b", V::from(2), false),
    ] {
        let wanted = HashMap::from([(name.to_string(), value)]);
        assert_eq!(evaluate_where(&wanted, &data), expected, "{wanted:?}");
        let query = Query {
            r#where: Some(wanted),
            ..Query::default()
        };
        let found = execute_query(vec![(KEY.to_string(), data.clone())], &query);
        assert_eq!(found.len(), usize::from(expected), "{query:?}");
    }
}

/// TG-PRED-001: the client rewrites these escapes, because its engine knows
/// them only in the mode without `\p{…}`. Each is the sign and nothing else,
/// inside a class too, where a dash makes no range.
#[test]
fn an_escaped_sign_is_the_sign_itself() {
    let ascii: Vec<String> = (0_u8..128).map(|c| char::from(c).to_string()).collect();
    for sign in " !\"#%&',-:;=@_`~".chars() {
        for pattern in [format!(r"^\{sign}$"), format!(r"^[\{sign}]$")] {
            let regex = regex::Regex::new(&pattern).expect("compiles");
            let found: Vec<_> = ascii.iter().filter(|s| regex.is_match(s)).collect();
            assert_eq!(found, [&sign.to_string()], "{pattern}");
        }
        let class = regex::Regex::new(&format!(r"^[+\{sign}z]$")).expect("compiles");
        assert_eq!(
            ascii.iter().filter(|s| class.is_match(s)).count(),
            3,
            "no range or set operation: {sign}"
        );
    }
}

/// TG-PRED-001: what `contains` sends for a long text, and what comes near it.
#[test]
fn a_long_literal_pattern_is_searched_as_text() {
    let long = "ab.*".repeat(500_000 / 4);
    let pattern = r"ab\.\*".repeat(500_000 / 4);
    assert!(regex::Regex::new(&pattern).is_err(), "it does not compile");
    let data = object(&[("a", text(&format!("x{long}y")))]);
    for (pattern, expected) in [(pattern.clone(), true), (pattern + "z", false)] {
        let predicate = leaf(PredicateOp::Regex, "a", Some(text(&pattern)));
        assert!(!has_bad_pattern(&predicate));
        assert_eq!(answer(&predicate, &data), expected);
    }
}

/// TG-PRED-001: two objects of 100 000 names fit in two frames; searched name by
/// name they would cost 5 000 000 000 comparisons for every row.
#[test]
fn equal_objects_of_many_names_are_compared_without_a_nested_search() {
    let fields: Vec<_> = (0..100_000)
        .map(|n| (V::from(format!("n{n:06}")), V::from(n)))
        .collect();
    let reversed = fields.iter().rev().cloned().collect();
    let data = object(&[("a", V::Map(fields))]);
    let predicate = leaf(PredicateOp::Eq, "a", Some(V::Map(reversed)));

    NAME_COMPARISONS.set(0);
    assert!(answer(&predicate, &data));
    let comparisons = NAME_COMPARISONS.get();
    assert!(comparisons > 0, "the names are counted");
    assert!(comparisons < 10_000_000, "{comparisons} comparisons");
}
