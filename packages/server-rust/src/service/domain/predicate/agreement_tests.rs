//! Filters mean the same on the server and on the client, and permission
//! policies keep the meaning they have (TG-PRED-001, TG-AUTHZ-002).

use rmpv::Value as V;
use topgun_core::messages::base::{PredicateNode, PredicateOp};

use super::{evaluate_policy_condition_on, EvalContext};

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
/// where the condition holds.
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
            let (allow, deny) = policy_answers(&condition, None, &data);
            assert_eq!(allow, deny, "nothing is unknown in {op:?} on {field:?}");
            out.push(if allow { '1' } else { '.' });
        }
        out.push('\n');
    }
    out
}

/// What [`policy_matrix`] gave before queries got answers of their own.
const POLICY_ANSWERS: [(PredicateOp, [&str; 11]); 16] = [
    (
        PredicateOp::Eq,
        [
            "....................",
            "....................",
            "..11................",
            ".....1..............",
            "....................",
            "..........1.........",
            "...........1........",
            "....................",
            "....................",
            "................1...",
            "...................1",
        ],
    ),
    (
        PredicateOp::Neq,
        [
            "....................",
            "....................",
            ".1..1111111111111111",
            ".1111.11111111111111",
            ".1111111111111111111",
            ".111111111.111111111",
            ".1111111111.11111111",
            ".1111111111111111111",
            ".1111111111111111111",
            ".111111111111111.111",
            ".111111111111111111.",
        ],
    ),
    (
        PredicateOp::Gt,
        [
            "....................",
            "....................",
            "....1...............",
            "......11.1..........",
            ".........1..........",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::Gte,
        [
            "....................",
            "....................",
            "..111...............",
            ".....111.1..........",
            ".........1..........",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::Lt,
        [
            "....................",
            "....................",
            "....................",
            "........1...........",
            ".....1111...........",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::Lte,
        [
            "....................",
            "....................",
            "..11................",
            ".....1..1...........",
            ".....1111...........",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::Like,
        [
            "....................",
            "....................",
            "....................",
            ".....11.............",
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
        PredicateOp::Regex,
        [
            "....................",
            "....................",
            "....................",
            ".....1..11..........",
            ".........1..........",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::In,
        [
            "....................",
            "....................",
            "............1..1....",
            "............1.......",
            "....................",
            "....................",
            "....................",
            ".111.1..............",
            "................1...",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::Between,
        [
            "....................",
            "....................",
            ".............1......",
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
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "...........1........",
            ".111.1.....11.11....",
            "...........1....1...",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::ContainsAny,
        [
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            ".111.1......1.11....",
            "................1...",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::StartsWith,
        [
            "....................",
            "....................",
            "....................",
            ".....1...1..........",
            ".........1..........",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
        ],
    ),
    (
        PredicateOp::EndsWith,
        [
            "....................",
            "....................",
            "....................",
            ".....1..11..........",
            ".........1..........",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
            "....................",
        ],
    ),
];

/// An allow that begins to match admits what it refused, and a deny that stops
/// matching admits what it forbade: whatever changes in queries, a stored
/// condition answers as it did (TG-PRED-001, TG-AUTHZ-002).
#[test]
fn policy_conditions_keep_their_answers() {
    use PredicateOp as Op;

    for (op, rows) in POLICY_ANSWERS {
        let expected: String = rows.iter().map(|row| format!("{row}\n")).collect();
        let actual = policy_matrix(&op);
        assert!(
            actual == expected,
            "{op:?} answers\n{actual}not\n{expected}"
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
    let (yes, no) = ((true, true), (false, false));
    let unknown = (false, true);

    let table: Vec<(&str, PredicateNode, Option<&V>, (bool, bool))> = vec![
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
        // Every pattern is compiled, and one that does not compile matches nothing.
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
            no,
        ),
        (
            "regex, not of one over the limit",
            not(given(Op::Regex, "long", text(&long))),
            None,
            yes,
        ),
        (
            "regex, a bad one",
            given(Op::Regex, "t", text("(")),
            None,
            no,
        ),
        (
            "regex, not of a bad one",
            not(given(Op::Regex, "t", text("("))),
            None,
            yes,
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
    ];
    for (name, condition, auth, expected) in table {
        assert_eq!(policy_answers(&condition, auth, &data), expected, "{name}");
    }
}
