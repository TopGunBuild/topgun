//! Filters mean the same on the server and on the client, and permission
//! policies keep the meaning they have (TG-PRED-001, TG-AUTHZ-002).

use std::cell::Cell;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use rmpv::Value as V;
use topgun_core::messages::base::{PredicateNode, PredicateOp, Query};

use super::{
    compile_pattern, evaluate_leaf, evaluate_policy_condition_on, evaluate_predicate,
    evaluate_where, execute_query, like_source, malformed, matches_query, ClientPattern,
    EvalContext, PolicyScope, QueryPatterns, QueryScope, MAX_PATTERN_BYTES,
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

/// What [`policy_matrix`] gave before queries got answers of their own, but that
/// objects are equal by content, and `?` where the given value is malformed
/// (TG-AUTHZ-003): in every row then, because the record is not asked.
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
            "?.................1.",
            "?...............11..",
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
            "?11111111111111111.1",
            "?111111111111111..11",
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
            "?.............?.11..",
            "?.............?...1.",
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
            "?..........1....111.",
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
            "?...............111.",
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
/// condition answers as it did (TG-PRED-001, TG-AUTHZ-002), but that an object is
/// one of the same content whatever the order of its names, as it is stored. Only
/// a malformed node is unknown, which can do neither (TG-AUTHZ-003).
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
        ("eq, one order", given(Op::Eq, "o", xy()), None, yes),
        ("eq, another order", given(Op::Eq, "o", yx()), None, yes),
        ("neq, another order", given(Op::Neq, "o", yx()), None, no),
        (
            "in, another order",
            given(Op::In, "o", V::Array(vec![yx()])),
            None,
            yes,
        ),
        (
            "in, an object of a list",
            given(Op::In, "list", yx()),
            None,
            yes,
        ),
        (
            "containsAll, another order",
            given(Op::ContainsAll, "list", V::Array(vec![yx()])),
            None,
            yes,
        ),
        (
            "containsAny, another order",
            given(Op::ContainsAny, "list", V::Array(vec![yx()])),
            None,
            yes,
        ),
        (
            "eq, another order inside",
            given(Op::Eq, "nested", object(&[("o", yx())])),
            None,
            yes,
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

// ---- No record shown ----

/// Conditions on the record field `field`: the node, the record it is asked on,
/// and what it says there and of a record without the field.
fn record_field_nodes(field: &str) -> Vec<(PredicateNode, V, bool, bool)> {
    use PredicateOp as Op;
    let list = |items: &[&str]| V::Array(items.iter().map(|item| text(item)).collect());
    let bounds = |low: i64, high: i64| V::Array(vec![V::from(low), V::from(high)]);
    let reference = format!("data.{field}");
    let mut nodes = Vec::new();

    for (op, literal, value, holds) in [
        (Op::Eq, text("b"), text("b"), true),
        (Op::Neq, text("c"), text("b"), true),
        (Op::Gt, V::from(1), V::from(5), true),
        (Op::Gte, V::from(5), V::from(5), true),
        (Op::Lt, V::from(9), V::from(5), true),
        (Op::Lte, V::from(4), V::from(5), false),
        (Op::Like, text("B%"), text("bob"), true),
        (Op::Regex, text("^b"), text("bob"), true),
        (Op::In, list(&["a", "b"]), text("b"), true),
        (Op::In, text("b"), list(&["a", "b"]), true),
        (Op::Between, bounds(1, 9), V::from(5), true),
        (Op::ContainsAll, list(&["a"]), list(&["a", "b"]), true),
        (Op::ContainsAny, list(&["z"]), list(&["a", "b"]), false),
        (Op::StartsWith, text("b"), text("bob"), true),
        (Op::EndsWith, text("x"), text("bob"), false),
    ] {
        nodes.push((
            leaf(op, field, Some(literal)),
            object(&[(field, value)]),
            holds,
            false,
        ));
    }
    let present = object(&[(field, text("b"))]);
    nodes.push((leaf(Op::IsNull, field, None), present.clone(), false, true));
    nodes.push((leaf(Op::IsNotNull, field, None), present, true, false));

    // The field on the right, and another one of the record on the left.
    for (op, left, value, holds) in [
        (Op::Eq, text("b"), text("b"), true),
        (Op::Neq, text("b"), text("c"), true),
        (Op::Gt, V::from(5), V::from(1), true),
        (Op::Gte, V::from(5), V::from(6), false),
        (Op::Lt, V::from(5), V::from(6), true),
        (Op::Lte, V::from(5), V::from(5), true),
        (Op::Like, text("bob"), text("B%"), true),
        (Op::Regex, text("bob"), text("^b"), true),
        (Op::In, text("b"), list(&["a", "b"]), true),
        (Op::Between, V::from(5), bounds(1, 9), true),
        (Op::ContainsAll, list(&["a", "b"]), list(&["a"]), true),
        (Op::ContainsAny, list(&["a", "b"]), list(&["z"]), false),
        (Op::StartsWith, text("bob"), text("b"), true),
        (Op::EndsWith, text("bob"), text("b"), true),
    ] {
        nodes.push((
            referring(op, "left", &reference),
            object(&[("left", left), (field, value)]),
            holds,
            false,
        ));
    }
    // The caller or the target on the left: `alice`, `k`, the role `admin`.
    for (left, own) in [("auth.id", "alice"), ("resource.key", "k")] {
        for (op, value, holds) in [
            (Op::Eq, text(own), true),
            (Op::Neq, text(own), false),
            (Op::Gt, text("a"), true),
            (Op::Gte, text("z"), false),
            (Op::Lt, text("z"), true),
            (Op::Lte, text(own), true),
            (Op::Like, text("%"), true),
            (Op::Regex, text(&format!("^{own}$")), true),
            (Op::In, list(&["b", own]), true),
            (Op::Between, list(&["a", "z"]), true),
            (Op::StartsWith, text(own), true),
            (Op::EndsWith, text("x"), false),
        ] {
            nodes.push((
                referring(op, left, &reference),
                object(&[(field, value)]),
                holds,
                false,
            ));
        }
    }
    for op in [Op::ContainsAll, Op::ContainsAny] {
        nodes.push((
            referring(op, "auth.roles", &reference),
            object(&[(field, list(&["admin"]))]),
            true,
            false,
        ));
    }
    // And on the right.
    for (op, value_ref, value) in [
        (Op::Eq, "auth.id", text("alice")),
        (Op::In, "auth.roles", text("admin")),
        (Op::Eq, "resource.key", text("k")),
    ] {
        nodes.push((
            referring(op, field, value_ref),
            object(&[(field, value)]),
            true,
            false,
        ));
    }
    nodes
}

/// TG-AUTHZ-003: a policy condition on a record field is unknown, and so is its
/// negation, where no record is shown. A record that lacks the field, and a value
/// without any field, are shown and keep their answers; so do a condition on the
/// caller or the target alone, and a query.
#[test]
fn without_a_record_a_record_field_is_unknown() {
    use PredicateOp as Op;

    let alice = object(&[
        ("id", text("alice")),
        ("roles", V::Array(vec![text("admin")])),
    ]);
    let answers = |node: &PredicateNode, data: &V| policy_answers(node, Some(&alice), data);
    let unknown = (false, true);
    let both = |holds: bool| (holds, holds);

    let mut operators = [BTreeSet::new(), BTreeSet::new()];
    for field in ["x", "author", "authorId", "resourceId"] {
        for (node, record, with, without) in record_field_nodes(field) {
            let negation = not(node.clone());
            let label = shown(&node);
            operators[usize::from(node.value_ref.is_some())].insert(name_of(&node.op));

            assert_eq!(answers(&node, &V::Nil), unknown, "no record: {label}");
            assert_eq!(
                answers(&negation, &V::Nil),
                unknown,
                "no record: not {label}"
            );
            for (data, holds) in [
                (&object(&[]), without),
                (&text("a bare text"), without),
                (&record, with),
            ] {
                assert_eq!(answers(&node, data), both(holds), "{data}: {label}");
                assert_eq!(
                    answers(&negation, data),
                    both(!holds),
                    "{data}: not {label}"
                );
            }

            let is_null = node.op == Op::IsNull;
            assert_eq!(answer(&node, &V::Nil), is_null, "a query: {label}");
            assert_eq!(answer(&negation, &V::Nil), !is_null, "a query: not {label}");
        }
    }
    // All but `and`, `or` and `not`; and of them all but the two tests for null.
    assert_eq!(operators.map(|seen| seen.len()), [16, 14]);

    for (node, expected) in [
        (leaf(Op::Eq, "auth.id", Some(text("alice"))), both(true)),
        (leaf(Op::Neq, "auth.id", Some(text("alice"))), both(false)),
        (leaf(Op::In, "auth.roles", Some(text("admin"))), both(true)),
        (leaf(Op::Eq, "auth.tenant", Some(text("t"))), unknown),
        (leaf(Op::IsNull, "auth", None), both(false)),
        (leaf(Op::IsNull, "auth.tenant", None), both(true)),
        (leaf(Op::Eq, "resource.map", Some(text("m"))), both(true)),
        (leaf(Op::IsNotNull, "resource.key", None), both(true)),
        (referring(Op::Neq, "resource.key", "auth.id"), both(true)),
        (referring(Op::Eq, "auth.id", "resource.map"), both(false)),
    ] {
        for data in [&V::Nil, &object(&[])] {
            assert_eq!(answers(&node, data), expected, "{data}: {}", shown(&node));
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
    QueryPatterns::compile_now(predicate).is_none()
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

/// TG-PRED-001: without a key, as in vector and hybrid search, `_key` is a field
/// like any other, for `evaluate_where` and `execute_query` alike.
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

/// TG-PRED-001: the matcher of client patterns, whose caches are held here, takes and
/// refuses the same patterns as `regex::Regex` and gives the same answers, on every
/// pattern and text of the vectors and on ordinary ones.
#[test]
#[allow(clippy::too_many_lines)]
fn a_client_pattern_means_what_it_means_to_regex() {
    fn collect(value: &V, texts: &mut Vec<String>) {
        match value {
            V::String(text) => texts.extend(text.as_str().map(str::to_string)),
            V::Array(items) => items.iter().for_each(|item| collect(item, texts)),
            V::Map(fields) => fields.iter().for_each(|(_, value)| collect(value, texts)),
            _ => {}
        }
    }
    let mut sources: Vec<String> = [
        "",
        "^$",
        "x1.*",
        "[0-9]+",
        r"^.*@gmail\.com$",
        "^[A-Z]{2}-[0-9]{4}$",
        r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}",
        r"\d{4}-\d{2}-\d{2}",
        r"\w+",
        r"\w+@\w+\.\w+",
        r"\bdog\b",
        "^(draft|review|done)$",
        r"\p{L}+ \p{L}+$",
        "(?i)(alpha|beta|größe)",
        r"\w+\s+\w+\s+\w+ zz",
        "(?i)KIEL",
        "(?i)strasse|ß",
        "a|ab",
        "a*?$",
        "(?-u:a)",
        r"(?-u:\xFF)",
        r"(?-u)\w",
        r"\W",
        ".",
        "(?s).",
        r"^\s*$",
        r"[^a]",
        r"\P{Greek}",
        "k",
        "(",
        "a(?=b)",
        r"\pX",
        "[z-a]",
        "a{1000}{1000}",
        r"\b\w()()[0-9]",
        r"\b(\w+) (\w+)\b (?P<last>x)$",
        r"(é)\b|\b(z)\b",
        r"\b\w(?:(?:b??){9}[^~\s])*[!-9]",
        r"\B(ß|ss)\B",
    ]
    .map(str::to_string)
    .to_vec();
    let mut texts: Vec<String> = [
        "",
        " ",
        "a",
        "ab",
        "é",
        "ß",
        "K",
        "Größe",
        "GRÖSSE",
        "κόσμε",
        "٣",
        "日本 語",
        "x\ny",
        "\r\n",
        "\u{2028}",
        "x12",
        "draft",
        "hot dog stand",
        "ann@example.org",
        "AB-1234",
        "2026-12-28",
        "one two three zz",
        "\0",
        "🦊",
        "é7",
        "é z",
        "éccc7",
        "Größe",
    ]
    .map(str::to_string)
    .to_vec();
    // Longer than 128 bytes and not ASCII, where a slow matcher takes over.
    texts.extend(["é7", "é z", "é x", "écc7", "Größe", "é"].map(|end| "é ".repeat(100) + end));
    let Vectors { cases, differences } = vectors();
    for vector in cases.iter().chain(&differences) {
        collect(&vector.record(), &mut texts);
        let Some(query) = vector.query() else {
            continue;
        };
        let mut nodes: Vec<PredicateNode> = query.predicate.into_iter().collect();
        while let Some(node) = nodes.pop() {
            if let Some(text) = node.value.as_ref().and_then(V::as_str) {
                match node.op {
                    PredicateOp::Regex => sources.push(text.to_string()),
                    PredicateOp::Like => sources.push(like_source(text)),
                    _ => {}
                }
            }
            nodes.extend(node.children.into_iter().flatten());
        }
    }
    assert!(
        sources.len() > 60 && texts.len() > 100,
        "the vectors are read"
    );
    texts.truncate(2_000);
    let (mut taken, mut found) = (0, 0);
    for source in &sources {
        for limit in [MAX_PATTERN_BYTES, 60_000] {
            let ours = ClientPattern::compile(source, limit, &Arc::default());
            let theirs = regex::RegexBuilder::new(source)
                .size_limit(limit)
                .build()
                .ok();
            assert_eq!(
                ours.is_some(),
                theirs.is_some(),
                "{source:?} within {limit}"
            );
            let (Some(ours), Some(theirs)) = (ours, theirs) else {
                continue;
            };
            taken += 1;
            for text in &texts {
                let expected = theirs.is_match(text);
                assert_eq!(ours.is_match(text), expected, "{source:?} on {text:?}");
                found += usize::from(expected);
            }
        }
    }
    assert!(
        taken > 60 && found > 500,
        "{taken} patterns, {found} matches"
    );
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

// ---- Comparisons with the caller and the resource ----

/// A comparison with the caller or the resource that a condition cannot mean,
/// because the two sides never have the same kind (TG-AUTHZ-003): every operator
/// `auth.roles` or a text field takes with nothing, one wrong literal for each
/// field, and the references. The record field is `f`.
pub(crate) fn wrong_kind_examples() -> Vec<PredicateNode> {
    use PredicateOp as Op;
    let given = |op, attribute, value| leaf(op, attribute, Some(value));
    let two = || V::Array(vec![text("a"), text("b")]);
    let mut examples: Vec<PredicateNode> = [Op::Gt, Op::Gte, Op::Lt, Op::Lte]
        .into_iter()
        .chain([Op::StartsWith, Op::EndsWith, Op::Regex, Op::Like])
        .map(|op| given(op, "auth.roles", text("a")))
        .collect();
    examples.push(given(Op::Between, "auth.roles", two()));
    for field in TEXT_FIELDS {
        examples.push(given(Op::ContainsAll, field, text("a")));
        examples.push(given(Op::ContainsAny, field, two()));
        examples.push(given(Op::Neq, field, V::from(42)));
    }
    examples.push(given(Op::Eq, "auth.roles", text("a")));
    examples.push(given(Op::Neq, "auth.roles", text("a")));
    examples.push(given(Op::In, "auth.roles", two()));
    examples.push(given(
        Op::In,
        "auth.roles",
        V::Array(vec![V::Array(vec![V::from(42)])]),
    ));
    examples.push(given(Op::In, "auth.id", text("a")));
    for (op, attribute, value_ref) in [
        (Op::Neq, "f", "auth.roles"),
        (Op::Neq, "auth.roles", "auth.id"),
        (Op::In, "auth.roles", "data.f"),
        (Op::Between, "f", "auth.id"),
        (Op::Neq, "auth.id", "auth"),
        (Op::Neq, "resource.key", "data"),
        (Op::Neq, "auth.id", "data."),
    ] {
        examples.push(referring(op, attribute, value_ref));
    }
    examples.push(given(Op::Neq, "auth", text("a")));
    examples
}

const TEXT_FIELDS: [&str; 5] = [
    "auth.id",
    "auth.kind",
    "auth.tenant",
    "resource.map",
    "resource.key",
];

/// `data.` resolves to the whole record, as `data` does.
const REFERENCES: [&str; 11] = [
    "auth.roles",
    "auth.id",
    "auth.kind",
    "auth.tenant",
    "resource.map",
    "resource.key",
    "data.x",
    "auth.level",
    "auth",
    "data",
    "data.",
];

fn referring(op: PredicateOp, attribute: &str, value_ref: &str) -> PredicateNode {
    PredicateNode {
        value_ref: Some(value_ref.to_string()),
        ..leaf(op, attribute, None)
    }
}

/// The literals of the tables, in the order of their columns.
fn literals() -> [V; 12] {
    let list = |items: &[V]| V::Array(items.to_vec());
    let a = || text("a");
    [
        a(),
        V::from(5),
        V::from(true),
        list(&[]),
        list(&[a()]),
        list(&[a(), V::from(5)]),
        list(&[V::from(5)]),
        list(&[list(&[a()])]),
        list(&[a(), text("b")]),
        list(&[V::from(1), V::from(2)]),
        list(&[list(&[V::from(5)])]),
        list(&[list(&[])]),
    ]
}

/// What is well-formed (`+`) for an operator with `auth.roles` and with a text
/// field on its left, each with the [`literals`] and the [`REFERENCES`], and
/// then with the references on the right of a record field.
type KindRow = (PredicateOp, [&'static str; 5]);

fn kind_table() -> Vec<KindRow> {
    use PredicateOp as Op;
    const NO_LITERAL: &str = "............";
    const NO_REFERENCE: &str = "...........";
    let mut rows = Vec::new();
    for op in [Op::Eq, Op::Neq] {
        rows.push((
            op,
            [
                "...++...+...",
                NO_REFERENCE,
                "+...........",
                ".+++++++...",
                ".+++++++...",
            ],
        ));
    }
    for op in [Op::Gt, Op::Gte, Op::Lt, Op::Lte].into_iter().chain([
        Op::StartsWith,
        Op::EndsWith,
        Op::Regex,
        Op::Like,
    ]) {
        rows.push((
            op,
            [
                NO_LITERAL,
                NO_REFERENCE,
                "+...........",
                ".+++++++...",
                ".+++++++...",
            ],
        ));
    }
    rows.push((
        Op::In,
        [
            "+..+...+...+",
            ".+++++.+...",
            "...+++..+...",
            "+.....+....",
            "++++++++...",
        ],
    ));
    rows.push((
        Op::Between,
        [
            NO_LITERAL,
            NO_REFERENCE,
            "........+...",
            "......+....",
            "......++...",
        ],
    ));
    rows.push((
        Op::ContainsAll,
        [
            "+..++...+...",
            "++++++++...",
            NO_LITERAL,
            NO_REFERENCE,
            "++++++++...",
        ],
    ));
    rows.push((
        Op::ContainsAny,
        [
            "+..+++..+...",
            "++++++++...",
            NO_LITERAL,
            NO_REFERENCE,
            "++++++++...",
        ],
    ));
    rows
}

/// A caller, the target of an operation and a record.
struct Setting {
    auth: V,
    resource: V,
    data: V,
}

/// The first of two settings that differ in every field, or the second, in which
/// each text is greater.
fn setting(second: bool, x: Option<V>) -> Setting {
    let pick = |a: &str, b: &str| text(if second { b } else { a });
    Setting {
        auth: object(&[
            ("id", pick("alice", "bob")),
            ("roles", V::Array(vec![pick("admin", "editor")])),
            ("kind", pick("guest", "user")),
            ("tenant", pick("acme", "beta")),
        ]),
        resource: object(&[("map", pick("m1", "m2")), ("key", pick("k1", "k2"))]),
        data: object(&x.map(|x| ("x", x)).into_iter().collect::<Vec<_>>()),
    }
}

/// Every caller, target and record that a refused comparison is asked about.
fn settings() -> Vec<Setting> {
    let a = || text("a");
    let mut all = Vec::new();
    for id in ["a", "bob"] {
        for roles in [vec![], vec![a()], vec![a(), text("b")]] {
            for tenant in [None, Some("a"), Some("beta")] {
                for key in [None, Some("a"), Some("k")] {
                    for x in [
                        None,
                        Some(a()),
                        Some(V::from(5)),
                        Some(V::Array(vec![a()])),
                        Some(V::Array(vec![a(), text("b")])),
                    ] {
                        let mut auth = vec![
                            ("id", text(id)),
                            ("roles", V::Array(roles.clone())),
                            ("kind", text(if id == "a" { "guest" } else { "user" })),
                        ];
                        auth.extend(tenant.map(|tenant| ("tenant", text(tenant))));
                        let mut resource = vec![("map", text(if id == "a" { "a" } else { "m" }))];
                        resource.extend(key.map(|key| ("key", text(key))));
                        all.push(Setting {
                            auth: object(&auth),
                            resource: object(&resource),
                            data: object(&x.map(|x| ("x", x)).into_iter().collect::<Vec<_>>()),
                        });
                    }
                }
            }
        }
    }
    all
}

/// What the operator itself answers, whether the node is malformed or not;
/// `None` where a reference finds nothing.
fn compared(node: &PredicateNode, setting: &Setting) -> Option<bool> {
    let ctx = EvalContext {
        auth: Some(&setting.auth),
        data: &setting.data,
    };
    let answer = |unknown| {
        let scope = PolicyScope {
            unknown,
            resource: Some(&setting.resource),
        };
        evaluate_leaf(node, &ctx, Some(scope), QueryScope::default())
    };
    let (allow, deny) = (answer(false), answer(true));
    (allow == deny).then_some(allow)
}

/// TG-AUTHZ-003: the kinds of `auth` and `resource` are known, so a comparison
/// of another kind is malformed. The tables are held against the evaluator: what
/// is refused tells nobody apart, and what is accepted does.
#[test]
#[expect(clippy::too_many_lines, reason = "two tables and their examples")]
fn comparisons_with_the_caller_are_judged_by_kind() {
    use PredicateOp as Op;

    let refused = |node: &PredicateNode| malformed(node, compile_pattern).is_some();
    let literals = literals();
    let settings = settings();
    let mut judged = Vec::new();
    for (op, [roles, roles_by_ref, texts, texts_by_ref, right]) in kind_table() {
        let mut row = |attribute: &str, literal_signs: &str, reference_signs: &str| {
            let nodes = (literals.iter())
                .map(|value| leaf(op.clone(), attribute, Some(value.clone())))
                .take(literal_signs.len())
                .chain(REFERENCES.map(|reference| referring(op.clone(), attribute, reference)));
            let signs = literal_signs.chars().chain(reference_signs.chars());
            judged.extend(nodes.zip(signs.map(|sign| sign == '+')));
        };
        row("auth.roles", roles, roles_by_ref);
        for field in TEXT_FIELDS {
            row(field, texts, texts_by_ref);
        }
        row("auth", "............", "...........");
        row("x", "", right);
    }
    assert_eq!(judged.len(), 14 * (7 * 23 + 11));

    let wrong: Vec<String> = (judged.iter())
        .filter(|(node, accepted)| refused(node) == *accepted)
        .map(|(node, accepted)| format!("accepted must be {accepted}: {}", shown(node)))
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {}:\n{}",
        wrong.len(),
        judged.len(),
        wrong.join("\n")
    );

    // A refused one gives one answer to every caller. Refused although they tell
    // some apart: the whole caller and record, a list of a record or of two bounds
    // that happens to be the caller's roles, and a record field asked whether the
    // caller has it as a role, which is another question when it is a list.
    let by_chance = |node: &PredicateNode| {
        let (attribute, value_ref) = (node.attribute.as_deref(), node.value_ref.as_deref());
        attribute == Some("auth")
            || matches!(value_ref, Some("auth" | "data" | "data."))
            || matches!(node.op, Op::Eq | Op::Neq | Op::Between) && value_ref == Some("auth.roles")
            || matches!(node.op, Op::Eq | Op::Neq | Op::In)
                && attribute == Some("auth.roles")
                && value_ref == Some("data.x")
    };
    for (node, _) in (judged.iter()).filter(|(node, accepted)| !accepted && !by_chance(node)) {
        let answers: BTreeSet<bool> = (settings.iter())
            .filter_map(|setting| compared(node, setting))
            .collect();
        assert!(answers.len() < 2, "tells callers apart: {}", shown(node));
    }

    // Every accepted cell (operator, field, kind of the other side) has an
    // example that holds in one of two settings only.
    let mut examples: Vec<(&str, &str, PredicateNode, Option<V>)> = Vec::new();
    let mut example = |op: &Op, field: &'static str, value: V| {
        let kind = if value.is_array() { "list" } else { "text" };
        examples.push((
            field,
            kind,
            leaf(op.clone(), field, Some(value.clone())),
            None,
        ));
        if field != "auth.roles" || !matches!(op, Op::Eq | Op::Neq | Op::In) {
            let by_reference = referring(op.clone(), field, "data.x");
            examples.push((field, "reference", by_reference, Some(value)));
        }
    };
    let pairs = [
        ("auth.id", "alice", "bob"),
        ("auth.kind", "guest", "user"),
        ("auth.tenant", "acme", "beta"),
        ("resource.map", "m1", "m2"),
        ("resource.key", "k1", "k2"),
    ];
    let of = |value: V| V::Array(vec![value]);
    let texts = [Op::Eq, Op::Neq, Op::Gt, Op::Gte, Op::Lt, Op::Lte]
        .into_iter()
        .chain([Op::StartsWith, Op::EndsWith, Op::Regex, Op::Like]);
    for (field, less, greater) in pairs {
        for op in texts.clone() {
            let turned = matches!(op, Op::Gte | Op::Lt);
            example(&op, field, text(if turned { greater } else { less }));
        }
        example(&Op::In, field, of(text(less)));
        example(&Op::Between, field, V::Array(vec![text(less), text(less)]));
    }
    for op in [Op::Eq, Op::Neq, Op::ContainsAll, Op::ContainsAny] {
        example(&op, "auth.roles", of(text("admin")));
    }
    for op in [Op::In, Op::ContainsAll, Op::ContainsAny] {
        example(&op, "auth.roles", text("admin"));
    }
    example(&Op::In, "auth.roles", of(of(text("admin"))));
    for (reference, less, greater) in pairs {
        for op in texts.clone() {
            let turned = matches!(op, Op::Gt | Op::Lte);
            let x = text(if turned { greater } else { less });
            examples.push(("x", reference, referring(op, "x", reference), Some(x)));
        }
        for op in [Op::In, Op::ContainsAll, Op::ContainsAny] {
            let x = of(text(less));
            examples.push(("x", reference, referring(op, "x", reference), Some(x)));
        }
    }
    for (op, x) in [
        (Op::In, text("admin")),
        (Op::ContainsAll, of(text("admin"))),
        (Op::ContainsAny, of(text("admin"))),
    ] {
        examples.push(("x", "auth.roles", referring(op, "x", "auth.roles"), Some(x)));
    }

    // The two settings give no caller an id among its roles; these do.
    let by_id = referring(Op::In, "auth.roles", "auth.id");
    let answers: BTreeSet<Option<bool>> = (settings.iter())
        .map(|setting| compared(&by_id, setting))
        .collect();
    assert_eq!(answers, BTreeSet::from([Some(false), Some(true)]));

    let mut covered = BTreeSet::from(["In auth.roles reference".to_string()]);
    for (field, kind, node, x) in examples {
        assert!(!refused(&node), "{}", shown(&node));
        let answers = [false, true].map(|second| compared(&node, &setting(second, x.clone())));
        assert!(
            answers == [Some(true), Some(false)] || answers == [Some(false), Some(true)],
            "{answers:?}: {}",
            shown(&node)
        );
        covered.insert(format!("{:?} {field} {kind}", node.op));
    }
    for (node, _) in judged.iter().filter(|(_, accepted)| *accepted) {
        let field = node.attribute.as_deref().unwrap_or_default();
        let kind = match (field, node.value_ref.as_deref()) {
            // What a record field and a field nobody has hold is not known.
            ("x", Some("data.x" | "auth.level")) => continue,
            ("x", Some(reference)) => reference,
            (_, Some(_)) => "reference",
            (_, None) if node.value.as_ref().is_some_and(V::is_array) => "list",
            _ => "text",
        };
        let cell = format!("{:?} {field} {kind}", node.op);
        assert!(covered.contains(&cell), "no example for {cell}");
    }
}

fn shown(node: &PredicateNode) -> String {
    format!(
        "{:?} {:?} value {:?} reference {:?}",
        node.op, node.attribute, node.value, node.value_ref
    )
}
