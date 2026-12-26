//! Permission policy engine — types, trait, in-memory store, and evaluator.
//!
//! Provides declarative, pattern-based permission policies that control
//! read/write/remove access per map, with optional predicate conditions
//! evaluated against auth context and record data.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use topgun_core::messages::base::{PredicateNode, PredicateOp};
use topgun_core::types::PrincipalKind;
use utoipa::ToSchema;

use crate::service::domain::predicate::{compile_pattern, malformed, names_record_field};

// rmpv is used for auth context construction in PolicyEvaluator::evaluate.

pub mod durable;
pub mod expr_parser;

pub use durable::DurablePolicyStore;

/// Role name with a hardcoded privileged meaning in the policy engine.
///
/// A principal is only granted the RBAC admin bypass when its subject is on the
/// server-configured admin allow-list (see [`PolicyEvaluator`]) — never by
/// carrying this role in a JWT claim. The string is still reserved so that
/// untrusted mint paths (token exchange) strip it before signing, preventing a
/// self-granted `admin` role from satisfying a policy condition that references
/// `auth.roles`.
pub const RESERVED_ADMIN_ROLE: &str = "admin";

/// Roles that an external/untrusted token must never be able to inject. Stripped
/// at every mint boundary that copies attacker-influenced claims (token exchange).
pub const RESERVED_PRIVILEGED_ROLES: &[&str] = &[RESERVED_ADMIN_ROLE];

// ---------------------------------------------------------------------------
// Permission types
// ---------------------------------------------------------------------------

/// The specific data operation a policy governs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum PermissionAction {
    Read,
    Write,
    Remove,
    All,
}

/// Whether a matching policy grants or denies access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub enum PolicyEffect {
    Allow,
    Deny,
}

/// The outcome of a policy evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Deny,
}

/// The fail-closed gate decision returned by `PolicyEvaluator::should_evaluate`.
///
/// This is the single predicate both enforcement points (authorization
/// middleware and the HTTP sync path) consult before deciding whether to run
/// the full policy evaluation. It encodes the configured-marker decision table:
///
/// - `AllowAll`  — store was never configured (no policy ever upserted). Skip
///   evaluation entirely; backward-compatible permissive default.
/// - `Evaluate`  — store is configured (a policy has been upserted at least
///   once). Run `evaluate`, whose default-deny applies even if all policies
///   were since deleted.
/// - `Deny`      — the store could not be read. Fail closed: deny without
///   evaluating, so a backend outage cannot silently open access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    AllowAll,
    Evaluate,
    Deny,
}

/// A single permission rule binding a map pattern + action to an allow/deny effect.
///
/// Persisted through [`StoredPolicy`]: a policy that uses no placeholder and no
/// `key_pattern` keeps the encoding of earlier versions byte for byte; one that
/// uses either is written in a scoped encoding earlier versions refuse to
/// decode, so they stop at start instead of widening it (`TG-AUTHZ-003`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(
    rename_all = "camelCase",
    try_from = "StoredPolicy",
    into = "StoredPolicy"
)]
pub struct PermissionPolicy {
    pub id: String,
    /// `.`-segment pattern: `*` is one segment, `**` zero or more, a lone `*`
    /// everything; a whole segment `{auth.id}` or `{auth.tenant}` is the
    /// principal's own value.
    pub map_pattern: String,
    /// `:`-segment pattern over the keys a write names, same grammar; write
    /// rules only (`TG-AUTHZ-004`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub key_pattern: Option<String>,
    pub action: PermissionAction,
    pub effect: PolicyEffect,
    /// Optional predicate condition. When present, policy only applies if
    /// condition evaluates to true against the auth context and, for a write,
    /// the record; one on record fields is accepted for `write` only
    /// (`TG-AUTHZ-003`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    #[schema(value_type = Object, nullable = true)]
    pub condition: Option<PredicateNode>,
}

/// The persisted row of a [`PermissionPolicy`].
///
/// Field order and names of a plain policy are those of earlier versions, so
/// its bytes do not change. A scoped policy names its map pattern
/// `scopedMapPattern` and has no `mapPattern`: a binary built before
/// placeholders fails to decode it (missing field) and refuses to start,
/// instead of reading a placeholder as a literal or dropping `keyPattern`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredPolicy {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    map_pattern: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    scoped_map_pattern: Option<String>,
    action: PermissionAction,
    effect: PolicyEffect,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    condition: Option<PredicateNode>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    key_pattern: Option<String>,
}

impl From<PermissionPolicy> for StoredPolicy {
    fn from(policy: PermissionPolicy) -> Self {
        let scoped = policy.key_pattern.is_some() || has_placeholder(&policy.map_pattern, '.');
        let (map_pattern, scoped_map_pattern) = if scoped {
            (None, Some(policy.map_pattern))
        } else {
            (Some(policy.map_pattern), None)
        };
        Self {
            id: policy.id,
            map_pattern,
            scoped_map_pattern,
            action: policy.action,
            effect: policy.effect,
            condition: policy.condition,
            key_pattern: policy.key_pattern,
        }
    }
}

impl TryFrom<StoredPolicy> for PermissionPolicy {
    type Error = String;

    /// Applies the pattern grammar and the `keyPattern`/action rule to a
    /// stored row (not the tenancy or condition-namespace rules, so a policy
    /// stored under other settings still loads), and logs a condition whose
    /// meaning this version changes, a malformed one, and one on record fields
    /// for an action that shows no record: a typo in one policy must not keep a
    /// node down.
    fn try_from(row: StoredPolicy) -> Result<Self, String> {
        let map_pattern = match (row.map_pattern, row.scoped_map_pattern) {
            (Some(plain), None) => {
                if row.key_pattern.is_some() {
                    return Err("a plain row carries keyPattern".to_string());
                }
                if plain.contains(['{', '}']) {
                    return Err(format!(
                        "mapPattern {plain:?} contains a brace; a policy stored before \
                         placeholders existed is not read as a template"
                    ));
                }
                plain
            }
            (None, Some(scoped)) => scoped,
            _ => return Err("exactly one of mapPattern and scopedMapPattern".to_string()),
        };
        let policy = Self {
            id: row.id,
            map_pattern,
            key_pattern: row.key_pattern,
            action: row.action,
            effect: row.effect,
            condition: row.condition,
        };
        validate_patterns(&policy, None).map_err(|refusal| refusal.message)?;
        for warning in [condition_meaning_change(&policy)]
            .into_iter()
            .chain(condition_warnings(&policy))
            .flatten()
        {
            tracing::warn!("{warning}");
        }
        Ok(policy)
    }
}
// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors that can occur during policy storage operations.
#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("policy not found: {0}")]
    NotFound(String),
    #[error("internal error: {0}")]
    Internal(String),
}

// ---------------------------------------------------------------------------
// PolicyStore trait
// ---------------------------------------------------------------------------

/// Abstraction over policy persistence backends.
///
/// Implementations include `InMemoryPolicyStore` for v1 and future
/// durable stores. Using a trait here allows the storage
/// backend to be swapped without touching the evaluator or admin handlers.
#[async_trait]
pub trait PolicyStore: Send + Sync {
    /// Returns all policies whose `map_pattern` could match the given `map_name`.
    async fn get_policies(&self, map_name: &str) -> Result<Vec<PermissionPolicy>, PolicyError>;
    /// Returns all policies.
    async fn list_policies(&self) -> Result<Vec<PermissionPolicy>, PolicyError>;
    /// Creates or updates a policy by id.
    async fn upsert_policy(&self, policy: PermissionPolicy) -> Result<(), PolicyError>;
    /// Deletes a policy by id. Returns Ok(()) even if not found.
    async fn delete_policy(&self, policy_id: &str) -> Result<(), PolicyError>;

    /// Returns `true` once any policy has ever been upserted (the "configured"
    /// marker has been persisted), even if every policy was later deleted.
    ///
    /// This is the durable signal that distinguishes a deployment that has
    /// adopted RBAC (configured, possibly emptied -> must default-deny) from a
    /// deployment that has never configured RBAC at all (allow-all backward
    /// compat). It exists so the evaluator can fail closed after a restart:
    /// the empty-policy short-circuit must NOT be derived from live policy
    /// count, because a configured-but-emptied store still has to enforce
    /// default-deny semantics.
    async fn is_configured(&self) -> Result<bool, PolicyError>;
}

// ---------------------------------------------------------------------------
// Pattern grammar and matching
// ---------------------------------------------------------------------------

/// A principal value a pattern segment can name (`TG-AUTHZ-003`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placeholder {
    Id,
    Tenant,
}

impl Placeholder {
    fn token(self) -> &'static str {
        match self {
            Self::Id => "{auth.id}",
            Self::Tenant => "{auth.tenant}",
        }
    }

    fn parse(segment: &str) -> Option<Self> {
        match segment {
            "{auth.id}" => Some(Self::Id),
            "{auth.tenant}" => Some(Self::Tenant),
            _ => None,
        }
    }

    /// The principal's value when it fills one segment: present, non-empty
    /// and free of the pattern's separator. Never read from the evaluated name.
    fn fill(self, principal: Option<&topgun_core::Principal>, sep: char) -> Option<&str> {
        let value = match self {
            Self::Id => principal.map(|p| p.id.as_str()),
            Self::Tenant => principal.and_then(|p| p.tenant.as_deref()),
        }?;
        (!value.is_empty() && !value.contains(sep)).then_some(value)
    }
}

/// One pattern segment once placeholders are resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Segment<'a> {
    /// Compared byte for byte; a `*` inside it has no glob meaning.
    Literal(&'a str),
    One,
    Any,
}

/// Splits a pattern at `sep` outside braces, so a placeholder's inner `.`
/// does not cut it in two.
fn split_pattern(pattern: &str, sep: char) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut in_brace = false;
    for (i, c) in pattern.char_indices() {
        match c {
            '{' => in_brace = true,
            '}' => in_brace = false,
            c if c == sep && !in_brace => {
                segments.push(&pattern[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    segments.push(&pattern[start..]);
    segments
}

fn has_placeholder(pattern: &str, sep: char) -> bool {
    split_pattern(pattern, sep)
        .into_iter()
        .any(|seg| Placeholder::parse(seg).is_some())
}

/// Resolves a stored pattern's segments. A placeholder takes the principal's
/// value; one that is not fillable is recorded in `unfilled` and becomes one
/// `*` segment when `unfilled_as_one`, else the pattern matches nothing
/// (`None`).
fn resolve_pattern<'a>(
    pattern: &'a str,
    sep: char,
    principal: Option<&'a topgun_core::Principal>,
    unfilled_as_one: bool,
    unfilled: &mut Option<Placeholder>,
) -> Option<Vec<Segment<'a>>> {
    let mut resolved = Vec::new();
    for seg in split_pattern(pattern, sep) {
        resolved.push(match seg {
            "*" => Segment::One,
            "**" => Segment::Any,
            seg => match Placeholder::parse(seg) {
                None => Segment::Literal(seg),
                Some(placeholder) => {
                    if let Some(value) = placeholder.fill(principal, sep) {
                        Segment::Literal(value)
                    } else {
                        *unfilled = Some(placeholder);
                        if !unfilled_as_one {
                            return None;
                        }
                        Segment::One
                    }
                }
            },
        });
    }
    Some(resolved)
}

/// Whether resolved pattern segments match `input`. A lone `*` matches
/// everything (historical "match everything" behavior).
fn segments_match(pattern: &str, resolved: &[Segment], input: &str, sep: char) -> bool {
    if pattern == "*" {
        return true;
    }
    let inp: Vec<&str> = input.split(sep).collect();
    match_segments(resolved, &inp)
}

/// Matches a map pattern against a map name, every placeholder taken as one
/// `*` segment: the store pre-filter. It returns a superset of the policies
/// whose pattern matches for any principal, so it never drops a deny.
///
/// Segment semantics:
/// - A lone `"*"` matches any input (historical "match everything" behavior).
/// - `"*"` as a segment matches exactly one segment (`users.*` ⇒ `users.profiles`
///   but not `users` or `users.a.b`).
/// - `"**"` matches zero or more segments (recursive namespace lock). A trailing
///   `"**"` therefore locks an entire namespace: `users.**` matches `users`,
///   `users.profiles`, and `users.a.b.c`. This is the namespace-isolation form an
///   operator reaches for; single-segment `*` does NOT lock nested keys, so a deny
///   on `users.*` alone could be dodged by choosing a shallower/deeper map name.
/// - Any other segment matches literally.
pub(crate) fn glob_matches(pattern: &str, input: &str) -> bool {
    let mut unfilled = None;
    resolve_pattern(pattern, '.', None, true, &mut unfilled)
        .is_some_and(|resolved| segments_match(pattern, &resolved, input, '.'))
}

/// Recursive segment matcher: `Any` matches zero or more input segments, `One`
/// exactly one, and a literal must equal the corresponding input segment.
fn match_segments(pat: &[Segment], inp: &[&str]) -> bool {
    match pat.first() {
        // Pattern exhausted: match iff input is also exhausted.
        None => inp.is_empty(),
        Some(Segment::Any) => {
            // Try consuming 0, 1, 2, ... input segments against the remaining
            // pattern. Zero-consumption first so `users.**` matches `users`.
            for skip in 0..=inp.len() {
                if match_segments(&pat[1..], &inp[skip..]) {
                    return true;
                }
            }
            false
        }
        Some(Segment::One) => !inp.is_empty() && match_segments(&pat[1..], &inp[1..]),
        Some(Segment::Literal(seg)) => {
            !inp.is_empty() && *seg == inp[0] && match_segments(&pat[1..], &inp[1..])
        }
    }
}

/// Why a policy is refused, and the request field it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRefusal {
    pub field: &'static str,
    pub message: String,
}

impl PolicyRefusal {
    fn new(field: &'static str, message: String) -> Self {
        Self { field, message }
    }
}

/// Checks one pattern's grammar: each segment is a literal, `*`, `**` or a
/// whole placeholder; a `{` or `}` anywhere else and a partial star are
/// refused. With `tenancy` `Some(false)`, `{auth.tenant}` is refused too.
pub(crate) fn validate_pattern(
    pattern: &str,
    sep: char,
    field: &'static str,
    tenancy: Option<bool>,
) -> Result<(), PolicyRefusal> {
    for seg in split_pattern(pattern, sep) {
        if let Some(placeholder) = Placeholder::parse(seg) {
            if placeholder == Placeholder::Tenant && tenancy == Some(false) {
                return Err(PolicyRefusal::new(
                    field,
                    format!(
                        "{field} uses {{auth.tenant}} but tenancy is off \
                         (TOPGUN_TENANT_CLAIM is unset): no principal carries a tenant"
                    ),
                ));
            }
        } else if seg.contains(['{', '}']) {
            return Err(PolicyRefusal::new(
                field,
                format!(
                    "{field} segment {seg:?} has a brace but is not a whole placeholder; \
                     the placeholders are {{auth.id}} and {{auth.tenant}}, each a whole segment"
                ),
            ));
        } else if seg.contains('*') && seg != "*" && seg != "**" {
            return Err(PolicyRefusal::new(
                field,
                format!(
                    "{field} segment {seg:?} contains `*` but is neither `*` nor `**`; \
                     it would match only a name spelled with that star"
                ),
            ));
        }
    }
    Ok(())
}

/// The pattern rules: grammar of `mapPattern` and `keyPattern`, and
/// `keyPattern` on write rules only. `tenancy` `None` skips the tenancy rule,
/// as loading a stored row does.
fn validate_patterns(
    policy: &PermissionPolicy,
    tenancy: Option<bool>,
) -> Result<(), PolicyRefusal> {
    validate_pattern(&policy.map_pattern, '.', "mapPattern", tenancy)?;
    if let Some(key_pattern) = &policy.key_pattern {
        if key_pattern.is_empty() {
            return Err(PolicyRefusal::new(
                "keyPattern",
                "keyPattern is empty; omit it to match every key".to_string(),
            ));
        }
        match policy.action {
            PermissionAction::Write => {}
            PermissionAction::Remove => {
                return Err(PolicyRefusal::new(
                    "keyPattern",
                    "keyPattern is not accepted on a remove rule: removes are evaluated as \
                     writes, so a remove rule would never apply; put it on a write rule"
                        .to_string(),
                ))
            }
            PermissionAction::Read | PermissionAction::All => {
                return Err(PolicyRefusal::new(
                    "keyPattern",
                    "keyPattern is accepted only on a write rule: reads and keyless \
                     operations carry no key"
                        .to_string(),
                ))
            }
        }
        validate_pattern(key_pattern, ':', "keyPattern", tenancy)?;
    }
    Ok(())
}

/// The one rule an upserted policy must pass (`TG-AUTHZ-003`, `TG-AUTHZ-004`):
/// the pattern grammar, `keyPattern` on write rules only, `{auth.tenant}` only
/// while tenancy is on, and a condition whose references are all known, whose
/// every node says something, and which names record fields on write rules only.
///
/// # Errors
///
/// The first rule the policy breaks. A condition refusal names the field
/// `condition`; a caller that took the condition from `conditionExpr` names
/// that field instead.
pub fn validate_policy(policy: &PermissionPolicy, tenancy: bool) -> Result<(), PolicyRefusal> {
    validate_patterns(policy, Some(tenancy))?;
    if let Some(condition) = &policy.condition {
        if let Some(reference) = first_unknown_reference(condition) {
            let message = match reference.kind {
                ReferenceKind::Reserved => {
                    format!("{} is reserved and not supported yet", reference.path)
                }
                ReferenceKind::ResourceField => format!(
                    "{} is not a resource field; the fields are resource.map and resource.key",
                    reference.path
                ),
                ReferenceKind::Namespace | ReferenceKind::ResourceNow => format!(
                    "{} is not in a condition namespace; a reference names auth, data or resource",
                    reference.path
                ),
            };
            return Err(PolicyRefusal::new("condition", message));
        }
        if let Some((place, reason)) = find_node(condition, "condition", &|node| {
            malformed(node, compile_pattern).or_else(|| {
                let advice = if constant(node)? {
                    "leave the condition out to apply the policy always"
                } else {
                    "it holds for nobody"
                };
                Some(format!("`children` is empty; {advice}"))
            })
        }) {
            let message = format!("policy {}: {place}: {reason}", policy.id.escape_debug());
            return Err(PolicyRefusal::new("condition", message));
        }
        if let Some((place, reason)) = unseen_record_field(policy) {
            let message = format!("policy {}: {place}: {reason}", policy.id.escape_debug());
            return Err(PolicyRefusal::new("condition", message));
        }
    }
    Ok(())
}

/// Where a condition names a record field although the policy's action shows no
/// record, and what to write instead.
fn unseen_record_field(policy: &PermissionPolicy) -> Option<(String, String)> {
    let reason = match policy.action {
        PermissionAction::Write => return None,
        PermissionAction::Read => {
            "a read is decided for the whole map and sees no record. Do not just drop the record \
             field from an allow: it would then open every record. To keep records apart, give \
             them maps of their own, such as `{auth.id}.notes`"
        }
        PermissionAction::All => {
            "only a write shows its record. Send this condition in a policy for `write`. Reads \
             need a policy of their own that asks about the caller or the map only; an allow \
             without a condition opens every record of the map"
        }
        PermissionAction::Remove => "a remove shows no record",
    };
    find_node(policy.condition.as_ref()?, "condition", &|node| {
        names_record_field(node).then(|| reason.to_string())
    })
}

/// Whether the condition, the store and every client read the same in `value`.
///
/// Of a name sent twice the condition takes the first, the store and a client the last; a
/// name that is no text, an extension and an integer above `i64::MAX` are each
/// another thing to one of them. What else differs, the order of the names and the
/// width of a float, is no difference to a condition.
fn one_reading(value: &rmpv::Value) -> bool {
    match value {
        rmpv::Value::Ext(..) => false,
        rmpv::Value::Integer(n) => n.as_i64().is_some(),
        rmpv::Value::Array(items) => items.iter().all(one_reading),
        rmpv::Value::Map(fields) => {
            let mut names = Vec::with_capacity(fields.len());
            for (name, value) in fields {
                match name.as_str() {
                    Some(name) if one_reading(value) => names.push(name),
                    _ => return false,
                }
            }
            names.sort_unstable();
            names.windows(2).all(|pair| pair[0] != pair[1])
        }
        _ => true,
    }
}

/// Whether any node of a condition names a record field.
fn asks_the_record(condition: &PredicateNode) -> bool {
    names_record_field(condition) || condition.children.iter().flatten().any(asks_the_record)
}

/// The first node of a condition, in tree order, that `fault` finds fault with:
/// its place, which is its path and what it says, and the fault.
fn find_node(
    node: &PredicateNode,
    path: &str,
    fault: &dyn Fn(&PredicateNode) -> Option<String>,
) -> Option<(String, String)> {
    if let Some(reason) = fault(node) {
        return Some((describe_node(node, path), reason));
    }
    // The evaluator reads the children of these only.
    if !matches!(
        node.op,
        PredicateOp::And | PredicateOp::Or | PredicateOp::Not
    ) {
        return None;
    }
    (node.children.iter().flatten().enumerate())
        .find_map(|(i, child)| find_node(child, &format!("{path}.children[{i}]"), fault))
}

/// One short line, whatever the names and the value hold: it goes into a log.
fn describe_node(node: &PredicateNode, path: &str) -> String {
    let cut = |text: String| text.chars().take(80).collect::<String>();
    let op = serde_json::to_value(&node.op).unwrap_or_default();
    let op = op.as_str().unwrap_or_default();
    let attribute = (node.attribute.as_ref())
        .map(|attribute| format!(" on `{}`", cut(attribute.escape_debug().to_string())))
        .unwrap_or_default();
    // Texts in a value are escaped already.
    let value = (node.value.as_ref())
        .map(|value| format!(" with `{}`", cut(value.to_string())))
        .unwrap_or_default();
    format!("{path}: `{op}`{attribute}{value}")
}

/// The answer an `and` or `or` with an empty list gives to everybody. A stored
/// one keeps it, but it is hardly what its author meant.
fn constant(node: &PredicateNode) -> Option<bool> {
    let empty = node.children.as_ref().is_some_and(Vec::is_empty);
    match node.op {
        PredicateOp::And if empty => Some(true),
        PredicateOp::Or if empty => Some(false),
        _ => None,
    }
}

/// How a condition reference reads in policy scope, where it differs from
/// earlier versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReferenceKind {
    /// `resource.to`: reserved, unknown.
    Reserved,
    /// Bare `resource` or another `resource.…` field: unknown.
    ResourceField,
    /// A `value_ref` outside `auth`, `data` and `resource`: unknown.
    Namespace,
    /// `resource.map` / `resource.key`: now the evaluated resource.
    ResourceNow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Reference {
    path: String,
    kind: ReferenceKind,
    value_ref: bool,
}

/// Every reference of a condition tree whose policy-scope reading is not that
/// of a record field or a known namespace, in tree order.
fn special_references(node: &PredicateNode, out: &mut Vec<Reference>) {
    use crate::service::domain::predicate::{is_policy_namespace, resource_field, ResourceField};
    let classify = |path: &str, is_value_ref: bool| -> Option<ReferenceKind> {
        match resource_field(path) {
            Some(ResourceField::Map | ResourceField::Key) => Some(ReferenceKind::ResourceNow),
            Some(ResourceField::Other) if path == "resource.to" => Some(ReferenceKind::Reserved),
            Some(ResourceField::Other) => Some(ReferenceKind::ResourceField),
            None if is_value_ref && !is_policy_namespace(path) => Some(ReferenceKind::Namespace),
            None => None,
        }
    };
    for (path, is_value_ref) in [(&node.attribute, false), (&node.value_ref, true)] {
        if let Some(path) = path {
            if let Some(kind) = classify(path, is_value_ref) {
                out.push(Reference {
                    path: path.clone(),
                    kind,
                    value_ref: is_value_ref,
                });
            }
        }
    }
    for child in node.children.as_deref().unwrap_or(&[]) {
        special_references(child, out);
    }
}

fn first_unknown_reference(condition: &PredicateNode) -> Option<Reference> {
    let mut refs = Vec::new();
    special_references(condition, &mut refs);
    refs.into_iter()
        .find(|r| r.kind != ReferenceKind::ResourceNow)
}

/// The startup warning for a stored policy whose condition this version reads
/// differently (`TG-AUTHZ-003`): a reference that is now unknown, or a
/// `resource.map` / `resource.key` that was a record field. `None` for a
/// policy whose meaning is unchanged.
fn condition_meaning_change(policy: &PermissionPolicy) -> Option<String> {
    let mut refs = Vec::new();
    special_references(policy.condition.as_ref()?, &mut refs);
    // An unknown reference changes more than a renamed one, so it is named first.
    let reference = refs
        .iter()
        .find(|r| r.kind != ReferenceKind::ResourceNow)
        .or_else(|| refs.first())?;
    let field = reference.path.trim_start_matches("resource.");
    Some(match reference.kind {
        ReferenceKind::ResourceNow if reference.value_ref => format!(
            "policy {}: {} now names the evaluated {field}; it used to resolve to nothing",
            policy.id, reference.path
        ),
        ReferenceKind::ResourceNow => format!(
            "policy {}: {} now names the evaluated {field}, not a record field",
            policy.id, reference.path
        ),
        _ => format!(
            "policy {}: {} is not a known condition namespace; the condition now fails \
             closed: as an allow it does not match, as a deny it applies",
            policy.id, reference.path
        ),
    })
}

/// The startup warnings for a stored policy with a malformed node, for one with
/// an empty combinator, and for one on a record field that its action does not
/// show (`TG-AUTHZ-003`).
fn condition_warnings(policy: &PermissionPolicy) -> [Option<String>; 3] {
    let first = |fault: &dyn Fn(&PredicateNode) -> Option<String>| {
        find_node(policy.condition.as_ref()?, "condition", fault)
    };
    let id = policy.id.escape_debug();
    [
        first(&|node| malformed(node, compile_pattern)).map(|(place, reason)| {
            format!(
                "policy {id}: {place}: {reason}; it is now unknown: it cannot make an allow \
                 match, nor keep a deny from applying"
            )
        }),
        first(&|node| {
            let whom = if constant(node)? {
                "everybody"
            } else {
                "nobody"
            };
            Some(whom.to_string())
        })
        .map(|(place, whom)| format!("policy {id}: {place} without children holds for {whom}")),
        unseen_record_field(policy).map(|(place, _)| {
            let action = format!("{:?}", policy.action).to_lowercase();
            let advice = match policy.action {
                PermissionAction::Read => {
                    "A read condition can ask about the caller and the map only. Do not just drop \
                     the record field from an allow: it would then open every record of the map"
                }
                PermissionAction::Remove => {
                    "No operation is judged as `remove`: this policy has no effect and can be deleted"
                }
                PermissionAction::All | PermissionAction::Write => {
                    "For writes, send it with the action `write`. A deny then no longer refuses \
                     reads: to keep that, first store a deny for `read` under another id. A policy \
                     for `read` can ask about the caller and the map only; an allow without a \
                     condition opens every record of the map to every caller"
                }
            };
            format!(
                "policy {id}: {place}: names a record field, and the policy is for `{action}`: \
                 where an operation shows no record this is unknown; it cannot make an allow \
                 match, nor keep a deny from applying. {advice}"
            )
        }),
    ]
}

// ---------------------------------------------------------------------------
// InMemoryPolicyStore
// ---------------------------------------------------------------------------

/// Concurrent in-memory policy store backed by `DashMap`.
///
/// Suitable for single-node deployments and testing. Policies are lost on
/// restart; a durable store can be swapped in via the `PolicyStore`
/// trait without changing callers.
#[derive(Default)]
pub struct InMemoryPolicyStore {
    policies: DashMap<String, PermissionPolicy>,
    /// Process-lifetime sticky marker: set to `true` on the first upsert and
    /// never cleared on delete. Deliberately NOT derived from `policies.len()`
    /// so that a configured-then-emptied store reports `is_configured() == true`
    /// and keeps enforcing default-deny. Resets to `false` only on process
    /// restart — the documented, legitimate fail-open window for this
    /// ephemeral (non-durable) backend.
    configured: AtomicBool,
}

impl InMemoryPolicyStore {
    /// Creates a new empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            policies: DashMap::new(),
            configured: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl PolicyStore for InMemoryPolicyStore {
    async fn get_policies(&self, map_name: &str) -> Result<Vec<PermissionPolicy>, PolicyError> {
        let matching = self
            .policies
            .iter()
            .filter(|entry| glob_matches(&entry.map_pattern, map_name))
            .map(|entry| entry.value().clone())
            .collect();
        Ok(matching)
    }

    async fn list_policies(&self) -> Result<Vec<PermissionPolicy>, PolicyError> {
        let all = self
            .policies
            .iter()
            .map(|entry| entry.value().clone())
            .collect();
        Ok(all)
    }

    async fn upsert_policy(&self, policy: PermissionPolicy) -> Result<(), PolicyError> {
        self.policies.insert(policy.id.clone(), policy);
        // Sticky: once configured, stays configured for this process lifetime.
        self.configured.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn delete_policy(&self, policy_id: &str) -> Result<(), PolicyError> {
        self.policies.remove(policy_id);
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, PolicyError> {
        Ok(self.configured.load(Ordering::SeqCst))
    }
}

// ---------------------------------------------------------------------------
// PolicyEvaluator
// ---------------------------------------------------------------------------

/// Policies that have already logged an unfilled placeholder in this process.
/// Process-wide, not per evaluator, because HTTP `/sync` builds an evaluator
/// per request: each policy is logged once, not on every request.
static UNFILLED_LOGGED: std::sync::LazyLock<DashMap<String, ()>> =
    std::sync::LazyLock::new(DashMap::new);

/// Policies that have already logged a refused write whose record they were not
/// shown. Process-wide for the same reason.
static UNSEEN_LOGGED: std::sync::LazyLock<DashMap<String, ()>> =
    std::sync::LazyLock::new(DashMap::new);

/// Evaluates permission policies for a given principal, action, and map.
///
/// Uses deny-wins semantics: if any matching policy denies, the result is
/// `Deny` regardless of allow policies.
///
/// The admin RBAC bypass is **server-anchored**: a principal bypasses policy
/// checks only when its subject (`Principal.id`) is on the `admin_subjects`
/// allow-list, which is sourced exclusively from server-trusted configuration
/// (e.g. `TOPGUN_ADMIN_SUBJECTS`). A `roles: ["admin"]` claim in a JWT — whether
/// minted by an app, copied from an external `IdP` via token exchange, or issued by
/// the operator console — does **not** grant the bypass. This closes the
/// transitive-trust / self-grant footgun where a user-controllable `IdP` field
/// mapped to a roles claim could escalate to full RBAC bypass.
pub struct PolicyEvaluator {
    store: Arc<dyn PolicyStore>,
    /// Subjects (`Principal.id`) granted the unconditional RBAC bypass. Sourced
    /// only from server-trusted config; empty by default (no data-plane admin).
    admin_subjects: Arc<HashSet<String>>,
    /// Whether the tenant boundary (TG-TEN-001) is enforced by the
    /// authorization middleware that holds this evaluator.
    tenancy: bool,
}

impl PolicyEvaluator {
    /// Creates a new evaluator backed by the given policy store with no admin
    /// subjects configured (no principal receives the RBAC bypass).
    #[must_use]
    pub fn new(store: Arc<dyn PolicyStore>) -> Self {
        Self {
            store,
            admin_subjects: Arc::new(HashSet::new()),
            tenancy: false,
        }
    }

    /// Creates an evaluator with a server-trusted admin-subject allow-list.
    ///
    /// Only subjects in `admin_subjects` receive the RBAC admin bypass; the set
    /// must come from server configuration, never from token claims.
    #[must_use]
    pub fn with_admin_subjects(
        store: Arc<dyn PolicyStore>,
        admin_subjects: Arc<HashSet<String>>,
    ) -> Self {
        Self {
            store,
            admin_subjects,
            tenancy: false,
        }
    }

    /// Turns the tenant boundary (TG-TEN-001) on or off for the middleware
    /// that holds this evaluator. Set from the same value as
    /// `NetworkConfig.tenant_claim`, so the claim check and the boundary are
    /// either both on or both off.
    #[must_use]
    pub fn with_tenancy(mut self, tenancy: bool) -> Self {
        self.tenancy = tenancy;
        self
    }

    /// Whether the tenant boundary (TG-TEN-001) is enforced.
    #[must_use]
    pub fn tenancy(&self) -> bool {
        self.tenancy
    }

    /// Returns true if the store contains at least one policy.
    ///
    /// Used by the authorization middleware to implement a permissive default:
    /// when no policies are configured, all operations are allowed so existing
    /// deployments continue to work without any RBAC configuration.
    pub async fn has_policies(&self) -> bool {
        !self
            .store
            .list_policies()
            .await
            .unwrap_or_default()
            .is_empty()
    }

    /// Fail-closed gate consulted by enforcement points before evaluating.
    ///
    /// This replaces the bare `!has_policies()` permissive short-circuit at the
    /// call sites. The contract:
    ///
    /// | `is_configured()` | result          |
    /// |-----------------|-------------------|
    /// | Ok(false)       | `AllowAll` (skip — never configured, backward compat) |
    /// | Ok(true)        | `Evaluate` (configured — run `evaluate`, default-deny if empty) |
    /// | Err(_)          | `Deny` (fail closed — never silently allow on a read error) |
    ///
    /// The "configured" signal is durable (it survives policy deletion), so an
    /// operator who once enabled RBAC and then deleted every rule still gets
    /// default-deny rather than reverting to allow-all. `has_policies()` remains
    /// available for callers that need the live count, but it must NOT be used
    /// as the gate, because an emptied-but-configured store would wrongly skip.
    pub async fn should_evaluate(&self) -> GateDecision {
        match self.store.is_configured().await {
            Ok(true) => GateDecision::Evaluate,
            Ok(false) => GateDecision::AllowAll,
            Err(_) => GateDecision::Deny,
        }
    }

    /// Whether `principal` may read `map_name`, decided without waiting: the
    /// gate and the evaluation as the authorization middleware runs them, for
    /// a caller that must not await (the journal's delivery runs under a key
    /// writer). No record is shown, as on every read path, so a condition on a
    /// record field is unknown: it opens no map and spares none from a deny
    /// (`TG-AUTHZ-003`). A store that cannot answer at once denies, as a store that fails does.
    #[must_use]
    pub fn may_read_now(&self, principal: Option<&topgun_core::Principal>, map_name: &str) -> bool {
        use futures_util::FutureExt;

        match self.should_evaluate().now_or_never() {
            Some(GateDecision::AllowAll) => true,
            Some(GateDecision::Evaluate) => {
                self.evaluate(
                    principal,
                    PermissionAction::Read,
                    map_name,
                    &rmpv::Value::Nil,
                )
                .now_or_never()
                    == Some(PolicyDecision::Allow)
            }
            Some(GateDecision::Deny) | None => false,
        }
    }

    /// Evaluates whether the given principal may perform `action` on
    /// `map_name`, for an operation that names no key. `data` is `Nil` where the
    /// operation shows no record.
    pub async fn evaluate(
        &self,
        principal: Option<&topgun_core::Principal>,
        action: PermissionAction,
        map_name: &str,
        data: &rmpv::Value,
    ) -> PolicyDecision {
        self.evaluate_key(principal, action, map_name, None, data)
            .await
    }

    /// Evaluates whether the given principal may perform `action` on `key` of
    /// `map_name` (`TG-AUTHZ-004`); `key` is `None` for an operation that
    /// names none, where an allow with a `keyPattern` does not match and a
    /// deny with one applies.
    ///
    /// Policy conditions see the principal as `auth` (`id`, `roles`, `kind`
    /// and, for a tenanted principal, `tenant`), the record as `data`, and the
    /// evaluated resource `{map, key?}` as `resource` (`TG-AUTHZ-002`,
    /// `TG-AUTHZ-003`). `data` is the value of a put, an empty map for a record
    /// without fields, and `Nil` where the operation shows no record.
    pub async fn evaluate_key(
        &self,
        principal: Option<&topgun_core::Principal>,
        action: PermissionAction,
        map_name: &str,
        key: Option<&str>,
        data: &rmpv::Value,
    ) -> PolicyDecision {
        self.rules_for(principal, action, map_name)
            .await
            .decide(key, data)
    }

    /// The rules that decide `action` on `map_name` for `principal`, read once.
    ///
    /// For a write of many keys: every key is still decided on its own, but the
    /// store is asked, the map patterns are matched and the principal's `auth`
    /// value is built once and not once per key, which for the entries of one
    /// full message is most of the cost.
    pub(crate) async fn rules_for<'a>(
        &self,
        principal: Option<&'a topgun_core::Principal>,
        action: PermissionAction,
        map_name: &'a str,
    ) -> MapRules<'a> {
        let rules = |verdict, policies: Vec<PermissionPolicy>| MapRules {
            principal,
            map_name,
            verdict,
            on_record: (policies.iter())
                .filter_map(|policy| policy.condition.as_ref())
                .any(asks_the_record),
            policies,
            auth: None,
        };

        // Admin bypass is server-anchored: only subjects on the configured
        // allow-list bypass policy checks. A `roles: ["admin"]` JWT claim is
        // deliberately NOT sufficient — privilege must originate from server
        // configuration, not from a (possibly self-granted) token claim. A
        // guest never gets it: its `sub` comes from whoever minted the guest
        // token, so it may collide with an admin subject (TG-AUTHZ-005).
        if let Some(p) = principal {
            if p.kind == PrincipalKind::User && self.admin_subjects.contains(&p.id) {
                return rules(Some(PolicyDecision::Allow), Vec::new());
            }
        }

        let Ok(mut policies) = self.store.get_policies(map_name).await else {
            return rules(Some(PolicyDecision::Deny), Vec::new());
        };
        policies.retain(|p| {
            (p.action == action || p.action == PermissionAction::All)
                && map_applies(p, principal, map_name)
        });

        // A field the principal does not carry is absent, so a condition on it
        // is unknown (TG-AUTHZ-002).
        let auth = principal.map(|p| {
            let mut fields = vec![
                (
                    rmpv::Value::String("id".into()),
                    rmpv::Value::String(p.id.clone().into()),
                ),
                (
                    rmpv::Value::String("roles".into()),
                    rmpv::Value::Array(
                        p.roles
                            .iter()
                            .map(|r| rmpv::Value::String(r.clone().into()))
                            .collect(),
                    ),
                ),
                (
                    rmpv::Value::String("kind".into()),
                    rmpv::Value::String(p.kind.as_str().into()),
                ),
            ];
            if let Some(tenant) = &p.tenant {
                fields.push((
                    rmpv::Value::String("tenant".into()),
                    rmpv::Value::String(tenant.clone().into()),
                ));
            }
            rmpv::Value::Map(fields)
        });
        MapRules {
            auth,
            ..rules(None, policies)
        }
    }
}

/// What [`PolicyEvaluator::rules_for`] read for one principal, action and map.
pub(crate) struct MapRules<'a> {
    principal: Option<&'a topgun_core::Principal>,
    map_name: &'a str,
    /// The answer for every key when no rule has to be looked at: the admin
    /// bypass, or a policy read that failed.
    verdict: Option<PolicyDecision>,
    /// The policies on the action whose map pattern matches.
    policies: Vec<PermissionPolicy>,
    /// Whether the condition of one of them names a record field.
    on_record: bool,
    auth: Option<rmpv::Value>,
}

impl MapRules<'_> {
    /// The decision for one `key`, `None` for an operation that names none, and
    /// the record `data`; see [`PolicyEvaluator::evaluate_key`].
    ///
    /// Under a condition on a record field a value that is not [`one_reading`] is
    /// refused, whatever the effect of the policy: a live client or the store would
    /// hold another value than the condition judged, and the sender chooses the
    /// bytes.
    #[must_use]
    pub(crate) fn decide(&self, key: Option<&str>, data: &rmpv::Value) -> PolicyDecision {
        use crate::service::domain::predicate::{evaluate_policy_condition_on, EvalContext};

        if let Some(verdict) = self.verdict {
            return verdict;
        }
        if self.on_record && !one_reading(data) {
            return PolicyDecision::Deny;
        }
        let mut resource_value = vec![(
            rmpv::Value::String("map".into()),
            rmpv::Value::String(self.map_name.into()),
        )];
        if let Some(key) = key {
            resource_value.push((
                rmpv::Value::String("key".into()),
                rmpv::Value::String(key.into()),
            ));
        }
        let resource_value = rmpv::Value::Map(resource_value);

        // Evaluate conditions and collect policies that pass.
        let mut effective: Vec<&PermissionPolicy> = Vec::new();
        for policy in &self.policies {
            if !key_applies(policy, self.principal, key) {
                continue;
            }
            if let Some(ref condition) = policy.condition {
                // What is unknown must neither make an allow match nor keep a
                // deny from applying (TG-AUTHZ-002, TG-AUTHZ-003).
                let unknown = policy.effect == PolicyEffect::Deny;
                let applies = |data: &rmpv::Value| {
                    let ctx = EvalContext {
                        auth: self.auth.as_ref(),
                        data,
                    };
                    evaluate_policy_condition_on(condition, &ctx, unknown, &resource_value)
                };
                if !applies(data) {
                    continue;
                }
                if unknown
                    && self.on_record
                    && data.is_nil()
                    && policy.action == PermissionAction::Write
                {
                    log_unseen(policy, self.map_name, || {
                        !asks_the_record(condition) || applies(&rmpv::Value::Map(Vec::new()))
                    });
                }
            }
            effective.push(policy);
        }

        // Deny-wins: any deny in effective policies returns Deny.
        if effective.iter().any(|p| p.effect == PolicyEffect::Deny) {
            return PolicyDecision::Deny;
        }

        // Any allow returns Allow; otherwise default-deny.
        if effective.iter().any(|p| p.effect == PolicyEffect::Allow) {
            PolicyDecision::Allow
        } else {
            PolicyDecision::Deny
        }
    }
}

/// Whether `policy`'s map pattern matches `map_name` for `principal`
/// (`TG-AUTHZ-003`). A placeholder the principal cannot fill never widens an
/// allow and never narrows a deny: an allow does not match, and a deny's
/// segment matches as one `*`.
fn map_applies(
    policy: &PermissionPolicy,
    principal: Option<&topgun_core::Principal>,
    map_name: &str,
) -> bool {
    let deny = policy.effect == PolicyEffect::Deny;
    let mut unfilled = None;
    let fits = resolve_pattern(&policy.map_pattern, '.', principal, deny, &mut unfilled)
        .is_some_and(|resolved| segments_match(&policy.map_pattern, &resolved, map_name, '.'));
    log_unfilled(policy, unfilled);
    fits
}

/// Whether `policy`'s `keyPattern`, if it has one, covers `key` for `principal`
/// (`TG-AUTHZ-004`). On an operation with no key, and for a placeholder the
/// principal cannot fill, an allow does not match and a deny does.
fn key_applies(
    policy: &PermissionPolicy,
    principal: Option<&topgun_core::Principal>,
    key: Option<&str>,
) -> bool {
    let Some(key_pattern) = &policy.key_pattern else {
        return true;
    };
    let deny = policy.effect == PolicyEffect::Deny;
    let Some(key) = key else {
        return deny;
    };
    let mut unfilled = None;
    let fits = resolve_pattern(key_pattern, ':', principal, false, &mut unfilled)
        .map_or(deny, |resolved| {
            segments_match(key_pattern, &resolved, key, ':')
        });
    log_unfilled(policy, unfilled);
    fits
}

/// Says once per policy and process that a placeholder of it was not filled.
fn log_unfilled(policy: &PermissionPolicy, unfilled: Option<Placeholder>) {
    if let Some(placeholder) = unfilled {
        if UNFILLED_LOGGED.insert(policy.id.clone(), ()).is_none() {
            tracing::warn!(
                "policy {}: {} has no single-segment value for this principal; \
                 the policy fails closed: as an allow it does not match, as a deny it applies",
                policy.id,
                placeholder.token()
            );
        }
    }
}

/// Says once per policy and process that a deny on `write` refused a write only
/// because it is not shown the record: not when it `applies_anyway`.
fn log_unseen(policy: &PermissionPolicy, map_name: &str, applies_anyway: impl FnOnce() -> bool) {
    if UNSEEN_LOGGED.contains_key(&policy.id) || applies_anyway() {
        return;
    }
    if UNSEEN_LOGGED.insert(policy.id.clone(), ()).is_none() {
        tracing::warn!(
            "policy {}: refused a write on {} that shows no record: a condition on a record \
             field cannot judge OR-Map values, topic messages and counters. Name the maps it is \
             meant for in `mapPattern`",
            policy.id.escape_debug(),
            map_name.escape_debug()
        );
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- validate_pattern --

    fn refused_segment(pattern: &str) -> Option<String> {
        validate_pattern(pattern, '.', "mapPattern", Some(true))
            .err()
            .map(|refusal| refusal.message)
    }

    #[test]
    fn a_pattern_segment_with_a_partial_star_is_refused_by_name() {
        for (pattern, segment) in [
            ("users/*", "users/*"),
            ("a*", "a*"),
            ("a.b*", "b*"),
            ("a*.b*", "a*"),
        ] {
            let message = refused_segment(pattern).expect(pattern);
            assert!(message.contains(&format!("{segment:?}")), "{message}");
        }
    }

    #[test]
    fn whole_segment_stars_and_literal_patterns_are_accepted() {
        for pattern in ["*", "**", "a.**", "*.orders", "users/x"] {
            assert_eq!(refused_segment(pattern), None, "{pattern}");
        }
    }

    // -- glob_matches --

    #[test]
    fn glob_star_matches_anything() {
        assert!(glob_matches("*", "anything.here"));
        assert!(glob_matches("*", "users"));
        assert!(glob_matches("*", "a.b.c.d"));
    }

    #[test]
    fn glob_users_dot_star_matches_one_segment() {
        assert!(glob_matches("users.*", "users.profiles"));
        assert!(glob_matches("users.*", "users.settings"));
        assert!(!glob_matches("users.*", "users"));
        assert!(!glob_matches("users.*", "users.a.b"));
    }

    #[test]
    fn glob_exact_match() {
        assert!(glob_matches("users", "users"));
        assert!(!glob_matches("users", "posts"));
    }

    #[test]
    fn glob_multi_segment_wildcard() {
        assert!(glob_matches("users.*.settings", "users.abc.settings"));
        assert!(!glob_matches("users.*.settings", "users.settings"));
    }

    // F6: recursive `**` locks an entire namespace — covers the base segment and
    // any depth beneath it. This is the namespace-isolation form single-segment
    // `*` could not express.
    #[test]
    fn glob_double_star_locks_namespace() {
        assert!(glob_matches("users.**", "users")); // base segment
        assert!(glob_matches("users.**", "users.profiles")); // one deeper
        assert!(glob_matches("users.**", "users.a.b.c")); // arbitrarily deep
                                                          // Does not leak into a sibling namespace.
        assert!(!glob_matches("users.**", "posts"));
        assert!(!glob_matches("users.**", "usersX.a"));
    }

    // F6 negative control (crafted-key bypass): with the OLD single-segment glob,
    // a deny on `users.*` could be dodged by choosing a map name at a different
    // depth (`users`, `users.a.b`). A `users.**` deny must catch every such
    // crafted name so the namespace lock cannot be escaped.
    #[test]
    fn glob_double_star_blocks_crafted_key_bypass() {
        for crafted in [
            "users",
            "users.public",
            "users.private.secret",
            "users.a.b.c.d",
        ] {
            assert!(
                glob_matches("users.**", crafted),
                "namespace lock users.** must match crafted name {crafted}"
            );
        }
    }

    // F6: `**` alone matches everything (recursive equivalent of lone `*`).
    #[test]
    fn glob_double_star_alone_matches_all() {
        assert!(glob_matches("**", "users"));
        assert!(glob_matches("**", "a.b.c.d"));
    }

    // -- InMemoryPolicyStore --

    #[tokio::test]
    async fn upsert_then_list_returns_policy() {
        let store = InMemoryPolicyStore::new();
        let policy = PermissionPolicy {
            id: "p1".to_string(),
            map_pattern: "users.*".to_string(),
            key_pattern: None,
            action: PermissionAction::Read,
            effect: PolicyEffect::Allow,
            condition: None,
        };
        store.upsert_policy(policy.clone()).await.unwrap();
        let all = store.list_policies().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, "p1");
    }

    #[tokio::test]
    async fn delete_removes_policy() {
        let store = InMemoryPolicyStore::new();
        let policy = PermissionPolicy {
            id: "p2".to_string(),
            map_pattern: "*".to_string(),
            key_pattern: None,
            action: PermissionAction::Write,
            effect: PolicyEffect::Deny,
            condition: None,
        };
        store.upsert_policy(policy).await.unwrap();
        store.delete_policy("p2").await.unwrap();
        let matching = store.get_policies("anything").await.unwrap();
        assert!(matching.is_empty());
    }

    #[tokio::test]
    async fn delete_nonexistent_returns_ok() {
        let store = InMemoryPolicyStore::new();
        let result = store.delete_policy("nonexistent").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn get_policies_filters_by_pattern() {
        let store = InMemoryPolicyStore::new();
        store
            .upsert_policy(PermissionPolicy {
                id: "p1".to_string(),
                map_pattern: "users.*".to_string(),
                key_pattern: None,
                action: PermissionAction::Read,
                effect: PolicyEffect::Allow,
                condition: None,
            })
            .await
            .unwrap();
        store
            .upsert_policy(PermissionPolicy {
                id: "p2".to_string(),
                map_pattern: "posts.*".to_string(),
                key_pattern: None,
                action: PermissionAction::Read,
                effect: PolicyEffect::Allow,
                condition: None,
            })
            .await
            .unwrap();

        let matching = store.get_policies("users.profiles").await.unwrap();
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].id, "p1");
    }

    // -- PolicyEvaluator --

    fn make_store_with(policies: Vec<PermissionPolicy>) -> Arc<InMemoryPolicyStore> {
        let store = Arc::new(InMemoryPolicyStore::new());
        let store_clone = store.clone();
        // Use block_on only in tests; runtime is provided by #[tokio::test].
        for p in policies {
            store_clone.policies.insert(p.id.clone(), p);
        }
        store
    }

    fn admin_principal() -> topgun_core::Principal {
        topgun_core::Principal {
            id: "admin1".to_string(),
            roles: vec!["admin".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        }
    }

    fn user_principal() -> topgun_core::Principal {
        topgun_core::Principal {
            id: "user1".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        }
    }

    fn admin_subjects(subs: &[&str]) -> Arc<HashSet<String>> {
        Arc::new(subs.iter().map(|s| (*s).to_string()).collect())
    }

    // A subject on the server-trusted allow-list bypasses all policy checks,
    // even with no matching policies (which would otherwise default-deny).
    #[tokio::test]
    async fn allow_listed_subject_bypasses_policies() {
        let store = make_store_with(vec![]);
        let eval = PolicyEvaluator::with_admin_subjects(store, admin_subjects(&["admin1"]));
        let data = rmpv::Value::Nil;
        let principal = admin_principal(); // id == "admin1"
        let decision = eval
            .evaluate(
                Some(&principal),
                PermissionAction::Write,
                "users.profiles",
                &data,
            )
            .await;
        assert_eq!(decision, PolicyDecision::Allow);
    }

    // F5 negative control / regression: a principal carrying `roles: ["admin"]`
    // whose subject is NOT on the server allow-list must NOT receive the bypass.
    // This is the self-grant vector (token-exchange / app-minted claims) — it
    // must default-deny, not escalate.
    #[tokio::test]
    async fn admin_role_claim_alone_does_not_bypass() {
        // Empty allow-list: even via `new` (no admin subjects), an admin-role
        // claim cannot escalate.
        let store = make_store_with(vec![]);
        let eval = PolicyEvaluator::new(store);
        let data = rmpv::Value::Nil;
        let principal = admin_principal(); // roles: ["admin"], id "admin1"
        let decision = eval
            .evaluate(
                Some(&principal),
                PermissionAction::Write,
                "users.profiles",
                &data,
            )
            .await;
        assert_eq!(
            decision,
            PolicyDecision::Deny,
            "a roles:[\"admin\"] claim must not grant the RBAC bypass; only server-configured \
             admin subjects do"
        );
    }

    // F5: the allow-list is keyed on subject, not role. A different subject that
    // also happens to claim the admin role is still denied.
    #[tokio::test]
    async fn admin_subject_match_is_by_id_not_role() {
        let store = make_store_with(vec![]);
        let eval = PolicyEvaluator::with_admin_subjects(store, admin_subjects(&["ops-root"]));
        let data = rmpv::Value::Nil;
        // user1 with roles:["user"] is not "ops-root" -> denied.
        let principal = user_principal();
        let decision = eval
            .evaluate(Some(&principal), PermissionAction::Read, "users.x", &data)
            .await;
        assert_eq!(decision, PolicyDecision::Deny);
    }

    #[tokio::test]
    async fn default_deny_when_no_policies() {
        let store = make_store_with(vec![]);
        let eval = PolicyEvaluator::new(store);
        let data = rmpv::Value::Nil;
        let principal = user_principal();
        let decision = eval
            .evaluate(
                Some(&principal),
                PermissionAction::Read,
                "users.profiles",
                &data,
            )
            .await;
        assert_eq!(decision, PolicyDecision::Deny);
    }

    #[tokio::test]
    async fn allow_when_matching_allow_policy() {
        let store = make_store_with(vec![PermissionPolicy {
            id: "p1".to_string(),
            map_pattern: "users.*".to_string(),
            key_pattern: None,
            action: PermissionAction::Read,
            effect: PolicyEffect::Allow,
            condition: None,
        }]);
        let eval = PolicyEvaluator::new(store);
        let data = rmpv::Value::Nil;
        let principal = user_principal();
        let decision = eval
            .evaluate(
                Some(&principal),
                PermissionAction::Read,
                "users.profiles",
                &data,
            )
            .await;
        assert_eq!(decision, PolicyDecision::Allow);
    }

    #[tokio::test]
    async fn deny_wins_over_allow() {
        let store = make_store_with(vec![
            PermissionPolicy {
                id: "allow".to_string(),
                map_pattern: "users.*".to_string(),
                key_pattern: None,
                action: PermissionAction::Read,
                effect: PolicyEffect::Allow,
                condition: None,
            },
            PermissionPolicy {
                id: "deny".to_string(),
                map_pattern: "*".to_string(),
                key_pattern: None,
                action: PermissionAction::All,
                effect: PolicyEffect::Deny,
                condition: None,
            },
        ]);
        let eval = PolicyEvaluator::new(store);
        let data = rmpv::Value::Nil;
        let principal = user_principal();
        let decision = eval
            .evaluate(
                Some(&principal),
                PermissionAction::Read,
                "users.profiles",
                &data,
            )
            .await;
        assert_eq!(decision, PolicyDecision::Deny);
    }

    #[tokio::test]
    async fn condition_false_skips_policy() {
        use topgun_core::messages::base::{PredicateNode, PredicateOp};

        // Condition that always evaluates to false: attribute "never" == "true",
        // but data has no "never" field so the predicate fails.
        let false_condition = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("never".to_string()),
            value: Some(rmpv::Value::String("true".into())),
            value_ref: None,
            children: None,
        };

        let store = make_store_with(vec![PermissionPolicy {
            id: "conditional".to_string(),
            map_pattern: "*".to_string(),
            key_pattern: None,
            action: PermissionAction::Read,
            effect: PolicyEffect::Allow,
            condition: Some(false_condition),
        }]);
        let eval = PolicyEvaluator::new(store);
        // data has no "never" field, so condition evaluates to false — policy is skipped
        let data = rmpv::Value::Map(vec![]);
        let principal = user_principal();
        let decision = eval
            .evaluate(Some(&principal), PermissionAction::Read, "anything", &data)
            .await;
        // No effective policies -> default deny
        assert_eq!(decision, PolicyDecision::Deny);
    }

    fn principal(id: &str, roles: &[&str]) -> topgun_core::Principal {
        topgun_core::Principal {
            id: id.to_string(),
            roles: roles.iter().map(|r| (*r).to_string()).collect(),
            tenant: None,
            kind: PrincipalKind::User,
        }
    }

    fn rec(pairs: Vec<(&str, rmpv::Value)>) -> rmpv::Value {
        rmpv::Value::Map(
            pairs
                .into_iter()
                .map(|(k, v)| (rmpv::Value::String(k.into()), v))
                .collect(),
        )
    }

    fn forged(field: &str, value: rmpv::Value) -> rmpv::Value {
        rec(vec![("auth", rec(vec![(field, value)]))])
    }

    fn s(v: &str) -> rmpv::Value {
        rmpv::Value::String(v.into())
    }

    /// Policies from `(effect, condition expression)`; `None` is unconditional.
    fn evaluator(
        action: PermissionAction,
        policies: &[(PolicyEffect, Option<&str>)],
    ) -> PolicyEvaluator {
        let store = make_store_with(
            policies
                .iter()
                .enumerate()
                .map(|(i, (effect, expr))| PermissionPolicy {
                    id: format!("p{i}"),
                    map_pattern: "*".to_string(),
                    key_pattern: None,
                    action,
                    effect: *effect,
                    condition: expr.map(|e| {
                        expr_parser::parse_permission_expr(e)
                            .unwrap_or_else(|err| panic!("'{e}': {err}"))
                    }),
                })
                .collect(),
        );
        // Configured, as a server that has written a policy is, so the gate
        // evaluates instead of allowing every read.
        store
            .configured
            .store(true, std::sync::atomic::Ordering::SeqCst);
        PolicyEvaluator::new(store)
    }

    async fn write(
        eval: &PolicyEvaluator,
        who: Option<&topgun_core::Principal>,
        data: &rmpv::Value,
    ) -> PolicyDecision {
        eval.evaluate(who, PermissionAction::Write, "m", data).await
    }

    #[tokio::test]
    async fn stored_auth_literal_condition_reads_the_principal() {
        use topgun_core::messages::base::PredicateOp;
        let stored = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("auth.id".to_string()),
            value: Some(s("bob")),
            value_ref: None,
            children: None,
        };
        assert_eq!(
            expr_parser::parse_permission_expr("auth.id == 'bob'").unwrap(),
            stored
        );
        let store = make_store_with(vec![PermissionPolicy {
            id: "stored".to_string(),
            map_pattern: "m".to_string(),
            key_pattern: None,
            action: PermissionAction::Write,
            effect: PolicyEffect::Allow,
            condition: Some(stored),
        }]);
        let eval = PolicyEvaluator::new(store);
        let alice = principal("alice", &[]);
        let bob = principal("bob", &[]);
        assert_eq!(
            write(&eval, Some(&alice), &forged("id", s("bob"))).await,
            PolicyDecision::Deny
        );
        assert_eq!(
            write(&eval, Some(&bob), &rec(vec![])).await,
            PolicyDecision::Allow
        );
    }

    #[tokio::test]
    async fn a_condition_needing_a_missing_principal_fails_closed() {
        // (policies, caller, record, decision)
        type Case<'a> = (
            &'a [(PolicyEffect, Option<&'a str>)],
            Option<&'a topgun_core::Principal>,
            rmpv::Value,
            PolicyDecision,
        );
        use PolicyEffect::{Allow, Deny};
        let empty = rec(vec![]);
        let alice = principal("alice", &[]);
        let not_admin_subject = principal("admin", &["admin"]);
        let cases: Vec<Case> = vec![
            (
                &[(Allow, Some("auth.id == 'bob'"))],
                None,
                empty.clone(),
                PolicyDecision::Deny,
            ),
            (
                &[(Allow, None), (Deny, Some("auth.id != 'admin'"))],
                None,
                empty.clone(),
                PolicyDecision::Deny,
            ),
            (
                &[(Allow, None), (Deny, Some("!(auth.id == 'admin')"))],
                None,
                empty.clone(),
                PolicyDecision::Deny,
            ),
            (
                &[(Allow, None), (Deny, Some("data.ownerId != auth.id"))],
                None,
                rec(vec![("ownerId", s("x"))]),
                PolicyDecision::Deny,
            ),
            (
                &[(Allow, Some("data.public == true && auth == null"))],
                None,
                rec(vec![("public", rmpv::Value::Boolean(true))]),
                PolicyDecision::Allow,
            ),
            (
                &[(Allow, Some("auth == null || auth.id == 'bob'"))],
                None,
                empty.clone(),
                PolicyDecision::Allow,
            ),
            (
                &[
                    (Allow, None),
                    (Deny, Some("auth != null && auth.id == 'mallory'")),
                ],
                None,
                empty.clone(),
                PolicyDecision::Allow,
            ),
            (
                &[(Allow, None), (Deny, Some("auth.id != 'admin'"))],
                Some(&alice),
                empty.clone(),
                PolicyDecision::Deny,
            ),
            (
                &[(Allow, None), (Deny, Some("auth.id != 'admin'"))],
                Some(&not_admin_subject),
                empty.clone(),
                PolicyDecision::Allow,
            ),
            (
                &[(Allow, None), (Deny, Some("auth.tenant != 'x'"))],
                Some(&alice),
                empty.clone(),
                PolicyDecision::Deny,
            ),
            (
                &[(Allow, Some("auth.tenant == 'x'"))],
                Some(&alice),
                forged("tenant", s("x")),
                PolicyDecision::Deny,
            ),
        ];
        for (i, (policies, who, data, expected)) in cases.into_iter().enumerate() {
            let eval = evaluator(PermissionAction::Write, policies);
            assert_eq!(
                write(&eval, who, &data).await,
                expected,
                "case {i}: {policies:?}"
            );
        }
    }

    #[tokio::test]
    async fn auth_only_conditions_without_a_record_decide_from_the_principal() {
        let bob = principal("bob", &[]);
        let alice = principal("alice", &[]);
        let mallory = principal("mallory", &[]);

        let reads = evaluator(
            PermissionAction::Read,
            &[(PolicyEffect::Allow, Some("auth.id == 'bob'"))],
        );
        assert!(reads.may_read_now(Some(&bob), "m"));
        assert!(!reads.may_read_now(Some(&alice), "m"));
        assert!(!reads.may_read_now(None, "m"));

        let nil = rmpv::Value::Nil;
        let writes = evaluator(
            PermissionAction::Write,
            &[(PolicyEffect::Allow, Some("auth.id == 'bob'"))],
        );
        assert_eq!(
            write(&writes, Some(&bob), &nil).await,
            PolicyDecision::Allow
        );
        assert_eq!(
            write(&writes, Some(&alice), &nil).await,
            PolicyDecision::Deny
        );

        let denied = evaluator(
            PermissionAction::Write,
            &[
                (PolicyEffect::Allow, None),
                (PolicyEffect::Deny, Some("auth.id == 'mallory'")),
            ],
        );
        assert_eq!(
            write(&denied, Some(&mallory), &nil).await,
            PolicyDecision::Deny
        );
        assert_eq!(
            write(&denied, Some(&bob), &nil).await,
            PolicyDecision::Allow
        );
    }

    #[tokio::test]
    async fn documented_forms_read_record_and_principal_from_their_own_sides() {
        let u1 = principal("u1", &[]);
        let owner = evaluator(
            PermissionAction::Write,
            &[(PolicyEffect::Allow, Some("auth.id == data.ownerId"))],
        );
        let mine = rec(vec![
            ("ownerId", s("u1")),
            ("auth", rec(vec![("id", s("x"))])),
        ]);
        let theirs = rec(vec![
            ("ownerId", s("x")),
            ("auth", rec(vec![("id", s("u1"))])),
        ]);
        assert_eq!(write(&owner, Some(&u1), &mine).await, PolicyDecision::Allow);
        assert_eq!(
            write(&owner, Some(&u1), &theirs).await,
            PolicyDecision::Deny
        );

        let editor = principal("e", &["editor"]);
        let role = evaluator(
            PermissionAction::Write,
            &[(PolicyEffect::Allow, Some("data.role in auth.roles"))],
        );
        assert_eq!(
            write(&role, Some(&editor), &rec(vec![("role", s("editor"))])).await,
            PolicyDecision::Allow
        );
        let forged_admin = rec(vec![
            ("role", s("admin")),
            (
                "auth",
                rec(vec![("roles", rmpv::Value::Array(vec![s("admin")]))]),
            ),
        ]);
        assert_eq!(
            write(&role, Some(&editor), &forged_admin).await,
            PolicyDecision::Deny
        );
    }

    // -- Templated patterns, keyPattern and condition namespaces --

    fn tenanted(id: &str, tenant: Option<&str>) -> topgun_core::Principal {
        topgun_core::Principal {
            id: id.to_string(),
            roles: Vec::new(),
            tenant: tenant.map(str::to_string),
            kind: PrincipalKind::User,
        }
    }

    fn rule(
        id: &str,
        map_pattern: &str,
        key_pattern: Option<&str>,
        action: PermissionAction,
        effect: PolicyEffect,
        condition: Option<&str>,
    ) -> PermissionPolicy {
        PermissionPolicy {
            id: id.to_string(),
            map_pattern: map_pattern.to_string(),
            key_pattern: key_pattern.map(str::to_string),
            action,
            effect,
            condition: condition.map(|e| {
                expr_parser::parse_permission_expr(e).unwrap_or_else(|err| panic!("'{e}': {err}"))
            }),
        }
    }

    fn allow_all() -> PermissionPolicy {
        rule(
            "allow-all",
            "*",
            None,
            PermissionAction::All,
            PolicyEffect::Allow,
            None,
        )
    }

    fn configured(policies: Vec<PermissionPolicy>) -> PolicyEvaluator {
        let store = make_store_with(policies);
        store
            .configured
            .store(true, std::sync::atomic::Ordering::SeqCst);
        PolicyEvaluator::new(store)
    }

    async fn read(
        eval: &PolicyEvaluator,
        who: Option<&topgun_core::Principal>,
        map: &str,
    ) -> PolicyDecision {
        eval.evaluate(who, PermissionAction::Read, map, &rmpv::Value::Nil)
            .await
    }

    async fn write_key(
        eval: &PolicyEvaluator,
        who: Option<&topgun_core::Principal>,
        map: &str,
        key: Option<&str>,
    ) -> PolicyDecision {
        eval.evaluate_key(who, PermissionAction::Write, map, key, &rmpv::Value::Nil)
            .await
    }

    use PolicyDecision::{Allow as Allowed, Deny as Denied};

    #[tokio::test]
    async fn placeholder_segment_matches_only_the_principals_own_whole_segment() {
        let eval = configured(vec![rule(
            "conv",
            "t.conv.{auth.id}",
            None,
            PermissionAction::Read,
            PolicyEffect::Allow,
            None,
        )]);
        let alice = tenanted("alice", None);
        assert_eq!(read(&eval, Some(&alice), "t.conv.alice").await, Allowed);
        assert_eq!(read(&eval, Some(&alice), "t.conv.bob").await, Denied);
        assert_eq!(read(&eval, Some(&alice), "t.conv.alice.x").await, Denied);
        let dotted = tenanted("a.b", None);
        assert_eq!(read(&eval, Some(&dotted), "t.conv.a.b").await, Denied);
        let star = tenanted("*", None);
        assert_eq!(read(&eval, Some(&star), "t.conv.*").await, Allowed);
        assert_eq!(read(&eval, Some(&star), "t.conv.bob").await, Denied);
    }

    #[tokio::test]
    async fn unfilled_placeholder_never_widens_an_allow_and_narrows_no_deny() {
        // An allow with a placeholder admits no missing principal and no empty id.
        let allow = configured(vec![rule(
            "conv",
            "t.conv.{auth.id}",
            None,
            PermissionAction::Read,
            PolicyEffect::Allow,
            None,
        )]);
        assert_eq!(read(&allow, None, "t.conv.x").await, Denied);
        let empty = tenanted("", None);
        assert_eq!(read(&allow, Some(&empty), "t.conv.").await, Denied);

        // A deny's unfilled segment matches as exactly one segment.
        let deny = configured(vec![
            allow_all(),
            rule(
                "secret",
                "t.{auth.id}.secret",
                None,
                PermissionAction::All,
                PolicyEffect::Deny,
                None,
            ),
        ]);
        let dotted = tenanted("a.b", None);
        assert_eq!(read(&deny, Some(&dotted), "t.x.secret").await, Denied);
        assert_eq!(read(&deny, Some(&dotted), "t.x.y.secret").await, Allowed);
        assert_eq!(read(&deny, None, "t.x.secret").await, Denied);
        assert_eq!(read(&deny, None, "t.x.public").await, Allowed);
    }

    #[tokio::test]
    async fn unfilled_key_pattern_in_a_deny_denies_every_key() {
        let deny = configured(vec![
            allow_all(),
            rule(
                "presence",
                "t.presence",
                Some("{auth.id}:*"),
                PermissionAction::Write,
                PolicyEffect::Deny,
                None,
            ),
        ]);
        let colon = tenanted("a:b", None);
        for key in ["a:b:1", "a:1", "x", "b:1"] {
            assert_eq!(
                write_key(&deny, Some(&colon), "t.presence", Some(key)).await,
                Denied,
                "{key}"
            );
        }
        assert_eq!(
            write_key(&deny, Some(&colon), "t.other", Some("x")).await,
            Allowed
        );
        // A filled deny reaches only the principal's own keys.
        let alice = tenanted("alice", None);
        assert_eq!(
            write_key(&deny, Some(&alice), "t.presence", Some("alice:1")).await,
            Denied
        );
        assert_eq!(
            write_key(&deny, Some(&alice), "t.presence", Some("bob:1")).await,
            Allowed
        );

        // The matching allow never matches for that principal.
        let allow = configured(vec![rule(
            "presence",
            "t.presence",
            Some("{auth.id}:*"),
            PermissionAction::Write,
            PolicyEffect::Allow,
            None,
        )]);
        for key in ["a:b:1", "a:1", "a:b"] {
            assert_eq!(
                write_key(&allow, Some(&colon), "t.presence", Some(key)).await,
                Denied,
                "{key}"
            );
        }
        assert_eq!(
            write_key(&allow, Some(&alice), "t.presence", Some("alice:tab1")).await,
            Allowed
        );
    }

    /// What `run` logs on this thread.
    fn logged_by(run: impl FnOnce()) -> String {
        use std::sync::{Mutex, PoisonError};

        #[derive(Clone)]
        struct CapturedLog(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let captured: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = CapturedLog(Arc::clone(&captured));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        // Scoped, never global; a second live dispatcher makes every thread ask
        // all subscribers, so another test reaching the same `warn!` first
        // cannot settle its interest as "nobody listens".
        let dispatch = tracing::Dispatch::new(subscriber);
        let _second_dispatcher = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        tracing::dispatcher::with_default(&dispatch, run);
        let log = captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(log).expect("utf-8 log")
    }

    #[test]
    fn unfilled_placeholder_logs_once_per_policy() {
        use futures_util::FutureExt;

        // The ids are used by no other test: the logged set is process-wide.
        let store = make_store_with(vec![
            rule(
                "log-once",
                "t.conv.{auth.id}",
                None,
                PermissionAction::Read,
                PolicyEffect::Allow,
                None,
            ),
            rule(
                "log-once-key",
                "t.cart",
                Some("{auth.id}"),
                PermissionAction::Write,
                PolicyEffect::Allow,
                None,
            ),
        ]);
        store
            .configured
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Two evaluators over one store, as two HTTP `/sync` requests build them.
        let evaluators = [
            PolicyEvaluator::new(store.clone()),
            PolicyEvaluator::new(store),
        ];
        let colon = tenanted("a.b", None);
        let keyed = tenanted("a:b", None);
        let log = logged_by(|| {
            for eval in &evaluators {
                for _ in 0..2 {
                    let decision = read(eval, Some(&colon), "t.conv.a")
                        .now_or_never()
                        .expect("an in-memory store answers at once");
                    assert_eq!(decision, Denied);
                    let decision = write_key(eval, Some(&keyed), "t.cart", Some("a:b"))
                        .now_or_never()
                        .expect("an in-memory store answers at once");
                    assert_eq!(decision, Denied);
                }
            }
        });
        for id in ["log-once", "log-once-key"] {
            let text = format!("policy {id}: {{auth.id}} has no single-segment value");
            let warnings = log.lines().filter(|l| l.contains(&text)).count();
            assert_eq!(warnings, 1, "{id}: {log}");
        }
    }

    #[tokio::test]
    async fn auth_value_carries_tenant() {
        let acme = tenanted("v1", Some("acme"));
        let globex = tenanted("v1", Some("globex"));
        let none = tenanted("v1", None);
        let allow = configured(vec![rule(
            "tenant",
            "*",
            None,
            PermissionAction::Write,
            PolicyEffect::Allow,
            Some("auth.tenant == 'acme'"),
        )]);
        assert_eq!(write_key(&allow, Some(&acme), "m", None).await, Allowed);
        assert_eq!(write_key(&allow, Some(&globex), "m", None).await, Denied);
        assert_eq!(write_key(&allow, Some(&none), "m", None).await, Denied);
        let forged_tenant = forged("tenant", s("acme"));
        assert_eq!(
            allow
                .evaluate(Some(&none), PermissionAction::Write, "m", &forged_tenant)
                .await,
            Denied
        );

        let deny = configured(vec![
            allow_all(),
            rule(
                "not-acme",
                "*",
                None,
                PermissionAction::Write,
                PolicyEffect::Deny,
                Some("auth.tenant != 'acme'"),
            ),
        ]);
        assert_eq!(write_key(&deny, Some(&acme), "m", None).await, Allowed);
        assert_eq!(write_key(&deny, Some(&globex), "m", None).await, Denied);
        assert_eq!(write_key(&deny, Some(&none), "m", None).await, Denied);
    }

    fn guest(id: &str) -> topgun_core::Principal {
        topgun_core::Principal {
            kind: PrincipalKind::Guest,
            ..tenanted(id, Some("acme"))
        }
    }

    #[tokio::test]
    async fn guest_kind_reaches_policy_conditions() {
        let alice = tenanted("alice", Some("acme"));
        let visitor = guest("v1");
        let deny = configured(vec![
            allow_all(),
            rule(
                "no-guest-writes",
                "**",
                None,
                PermissionAction::Write,
                PolicyEffect::Deny,
                Some("auth.kind == 'guest'"),
            ),
        ]);
        // The record cannot speak for the caller's kind.
        let forged_user = forged("kind", s("user"));
        assert_eq!(
            deny.evaluate(
                Some(&visitor),
                PermissionAction::Write,
                "acme.m",
                &forged_user
            )
            .await,
            Denied
        );
        assert_eq!(
            write_key(&deny, Some(&visitor), "acme.m", Some("k")).await,
            Denied
        );
        assert_eq!(
            write_key(&deny, Some(&alice), "acme.m", Some("k")).await,
            Allowed
        );
        // Without a principal `auth.kind` stays unknown, so the deny applies.
        assert_eq!(write_key(&deny, None, "acme.m", None).await, Denied);

        let allow = configured(vec![rule(
            "guest-only",
            "*",
            None,
            PermissionAction::Write,
            PolicyEffect::Allow,
            Some("auth.kind == 'guest'"),
        )]);
        let forged_guest = forged("kind", s("guest"));
        assert_eq!(
            allow
                .evaluate(Some(&alice), PermissionAction::Write, "m", &forged_guest)
                .await,
            Denied
        );
        assert_eq!(write_key(&allow, Some(&visitor), "m", None).await, Allowed);
    }

    #[tokio::test]
    async fn admin_bypass_applies_only_to_users() {
        let admin_user = tenanted("ops", None);
        let admin_guest = topgun_core::Principal {
            kind: PrincipalKind::Guest,
            ..tenanted("ops", None)
        };
        let actions = [
            PermissionAction::Read,
            PermissionAction::Write,
            PermissionAction::Remove,
            PermissionAction::All,
        ];
        // No policy at all: only the bypass can allow.
        let eval =
            PolicyEvaluator::with_admin_subjects(make_store_with(vec![]), admin_subjects(&["ops"]));
        for action in actions {
            assert_eq!(
                eval.evaluate(Some(&admin_user), action, "any.map", &rmpv::Value::Nil)
                    .await,
                Allowed,
                "{action:?}: an admin user bypasses"
            );
            assert_eq!(
                eval.evaluate(Some(&admin_guest), action, "any.map", &rmpv::Value::Nil)
                    .await,
                Denied,
                "{action:?}: a guest with an admin subject is held to the policies"
            );
        }
        // With a policy that matches, the guest gets exactly what it grants.
        let store = make_store_with(vec![rule(
            "read-only",
            "*",
            None,
            PermissionAction::Read,
            PolicyEffect::Allow,
            None,
        )]);
        let eval = PolicyEvaluator::with_admin_subjects(store, admin_subjects(&["ops"]));
        assert_eq!(read(&eval, Some(&admin_guest), "m").await, Allowed);
        assert_eq!(
            write_key(&eval, Some(&admin_guest), "m", None).await,
            Denied
        );
        assert_eq!(
            write_key(&eval, Some(&admin_user), "m", None).await,
            Allowed
        );
    }

    #[tokio::test]
    async fn a_condition_on_an_unknown_namespace_fails_closed() {
        let alice = tenanted("alice", None);
        let x = rec(vec![("x", rmpv::Value::Integer(1.into()))]);
        let cases: Vec<(Vec<PermissionPolicy>, rmpv::Value, PolicyDecision)> = vec![
            (
                vec![
                    allow_all(),
                    rule(
                        "d",
                        "*",
                        None,
                        PermissionAction::Write,
                        PolicyEffect::Deny,
                        Some("data.x == foo.y"),
                    ),
                ],
                x.clone(),
                Denied,
            ),
            (
                vec![rule(
                    "a",
                    "*",
                    None,
                    PermissionAction::Write,
                    PolicyEffect::Allow,
                    Some("data.x == foo.y"),
                )],
                x.clone(),
                Denied,
            ),
            (
                vec![rule(
                    "a",
                    "*",
                    None,
                    PermissionAction::Write,
                    PolicyEffect::Allow,
                    Some("!(resource.to == 'x')"),
                )],
                x.clone(),
                Denied,
            ),
            (
                vec![
                    allow_all(),
                    rule(
                        "d",
                        "*",
                        None,
                        PermissionAction::Write,
                        PolicyEffect::Deny,
                        Some("data.a == 1 && data.b == foo.y"),
                    ),
                ],
                rec(vec![("a", rmpv::Value::Integer(2.into()))]),
                Allowed,
            ),
        ];
        for (i, (policies, data, expected)) in cases.into_iter().enumerate() {
            let eval = configured(policies);
            assert_eq!(
                eval.evaluate(Some(&alice), PermissionAction::Write, "m", &data)
                    .await,
                expected,
                "case {i}"
            );
        }
    }

    #[tokio::test]
    async fn tenant_placeholder_is_filled_from_the_principal_not_the_name() {
        let eval = configured(vec![rule(
            "visitor",
            "{auth.tenant}.visitor.{auth.id}.**",
            None,
            PermissionAction::All,
            PolicyEffect::Allow,
            None,
        )]);
        let acme_v1 = tenanted("v1", Some("acme"));
        let no_tenant = tenanted("v1", None);
        for (who, map, expected) in [
            (&acme_v1, "acme.visitor.v1.cart", Allowed),
            (&acme_v1, "globex.visitor.v1.cart", Denied),
            (&acme_v1, "acme.visitor.v2.cart", Denied),
            (&no_tenant, "acme.visitor.v1.cart", Denied),
        ] {
            assert_eq!(read(&eval, Some(who), map).await, expected, "read {map}");
            assert_eq!(
                write_key(&eval, Some(who), map, Some("k")).await,
                expected,
                "write {map}"
            );
        }
    }

    /// One read of the rules decides each of many keys on its own, with a
    /// template in the map pattern as in the `keyPattern`, and for a principal
    /// that lacks the field either names.
    #[tokio::test]
    async fn rules_read_once_decide_every_key_on_its_own() {
        const KEYS: [Option<&str>; 4] = [Some("v1:a"), Some("v2:a"), Some("v1:b"), None];

        let templated = |effect| {
            rule(
                "own-notes",
                "{auth.tenant}.notes",
                Some("{auth.id}:*"),
                PermissionAction::Write,
                effect,
                None,
            )
        };
        let allow = configured(vec![templated(PolicyEffect::Allow)]);
        let deny = configured(vec![allow_all(), templated(PolicyEffect::Deny)]);
        let own = tenanted("v1", Some("acme"));
        let no_tenant = tenanted("v1", None);
        let unfit_id = tenanted("v:1", Some("acme"));
        for (who, map, allowed, spared) in [
            (
                Some(&own),
                "acme.notes",
                [Allowed, Denied, Allowed, Denied],
                [Denied, Allowed, Denied, Denied],
            ),
            // Another tenant's map: neither rule is about it.
            (Some(&own), "globex.notes", [Denied; 4], [Allowed; 4]),
            // No tenant: the allow is about no map, the deny about every one.
            (
                Some(&no_tenant),
                "acme.notes",
                [Denied; 4],
                [Denied, Allowed, Denied, Denied],
            ),
            (Some(&no_tenant), "acme.other", [Denied; 4], [Allowed; 4]),
            // An id no key segment can hold: the deny covers every key.
            (Some(&unfit_id), "acme.notes", [Denied; 4], [Denied; 4]),
            (None, "acme.notes", [Denied; 4], [Denied; 4]),
        ] {
            for (eval, expected) in [(&allow, allowed), (&deny, spared)] {
                let rules = eval.rules_for(who, PermissionAction::Write, map).await;
                assert_eq!(
                    KEYS.map(|key| rules.decide(key, &rmpv::Value::Nil)),
                    expected,
                    "{who:?} on {map}"
                );
            }
        }
    }

    /// The persisted shape of a policy before placeholders existed.
    #[derive(Debug, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct EarlierPolicy {
        id: String,
        map_pattern: String,
        action: PermissionAction,
        effect: PolicyEffect,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        condition: Option<PredicateNode>,
    }

    fn decode(bytes: &[u8]) -> Result<PermissionPolicy, String> {
        rmp_serde::from_slice::<PermissionPolicy>(bytes).map_err(|e| e.to_string())
    }

    #[test]
    fn scoped_policies_are_unreadable_to_older_binaries_and_plain_ones_unchanged() {
        // (a) A plain policy encodes exactly as before.
        for condition in [None, Some("data.ownerId == auth.id")] {
            let plain = rule(
                "plain",
                "users.**",
                None,
                PermissionAction::Write,
                PolicyEffect::Allow,
                condition,
            );
            let earlier = EarlierPolicy {
                id: plain.id.clone(),
                map_pattern: plain.map_pattern.clone(),
                action: plain.action,
                effect: plain.effect,
                condition: plain.condition.clone(),
            };
            assert_eq!(
                rmp_serde::to_vec_named(&plain).unwrap(),
                rmp_serde::to_vec_named(&earlier).unwrap()
            );
        }

        // (b) A scoped row does not decode into the earlier shape.
        for scoped in [
            rule(
                "s1",
                "t.{auth.id}",
                None,
                PermissionAction::Read,
                PolicyEffect::Allow,
                None,
            ),
            rule(
                "s2",
                "t.presence",
                Some("{auth.id}:*"),
                PermissionAction::Write,
                PolicyEffect::Deny,
                None,
            ),
        ] {
            let bytes = rmp_serde::to_vec_named(&scoped).unwrap();
            let err = rmp_serde::from_slice::<EarlierPolicy>(&bytes).unwrap_err();
            assert!(err.to_string().contains("mapPattern"), "{err}");

            // (d) It round-trips through this version.
            let back = decode(&bytes).unwrap();
            assert_eq!(format!("{back:?}"), format!("{scoped:?}"));
        }

        // (c) A plain row with a brace is refused, not read as a template.
        let legacy = rmp_serde::to_vec_named(&EarlierPolicy {
            id: "legacy".to_string(),
            map_pattern: "t.{auth.id}".to_string(),
            action: PermissionAction::Read,
            effect: PolicyEffect::Allow,
            condition: None,
        })
        .unwrap();
        assert!(decode(&legacy).is_err());

        // (e) A scoped row with a keyPattern on a read rule is refused.
        let read_key = rmp_serde::to_vec_named(&StoredPolicy {
            id: "rk".to_string(),
            map_pattern: None,
            scoped_map_pattern: Some("t.presence".to_string()),
            action: PermissionAction::Read,
            effect: PolicyEffect::Allow,
            condition: None,
            key_pattern: Some("{auth.id}:*".to_string()),
        })
        .unwrap();
        assert!(decode(&read_key).is_err());

        // (f) A scoped {auth.tenant} row loads whatever the tenancy setting.
        let tenant = rule(
            "tenant",
            "{auth.tenant}.visitor.**",
            None,
            PermissionAction::Read,
            PolicyEffect::Allow,
            None,
        );
        assert!(decode(&rmp_serde::to_vec_named(&tenant).unwrap()).is_ok());
    }

    #[test]
    fn stored_conditions_on_unknown_namespaces_load_with_one_warning() {
        let stored = |id: &str, expr: &str| {
            let bytes = rmp_serde::to_vec_named(&EarlierPolicy {
                id: id.to_string(),
                map_pattern: "m".to_string(),
                action: PermissionAction::Write,
                effect: PolicyEffect::Deny,
                condition: Some(expr_parser::parse_permission_expr(expr).unwrap()),
            })
            .unwrap();
            decode(&bytes).unwrap_or_else(|e| panic!("{id} must load: {e}"))
        };
        for (id, expr, reference) in [
            ("ns", "data.x == foo.y", "foo.y"),
            ("rx", "resource.x == 'v'", "resource.x"),
            ("rmap", "resource.map == 'm'", "resource.map"),
            ("bare", "resource == 'x'", "resource"),
        ] {
            let warning = condition_meaning_change(&stored(id, expr))
                .unwrap_or_else(|| panic!("{id} must warn"));
            assert!(
                warning.starts_with(&format!("policy {id}: {reference} ")),
                "{warning}"
            );
        }
        assert_eq!(
            condition_meaning_change(&stored("plain", "data.x == auth.id")),
            None
        );
    }

    // -- Malformed conditions (TG-AUTHZ-003) --

    use crate::service::domain::predicate::agreement_tests::{
        malformed_examples, wrong_kind_examples,
    };
    use crate::service::domain::predicate::COMPILATIONS;
    use topgun_core::messages::base::PredicateOp as Op;

    fn leaf(op: Op, attribute: &str, value: rmpv::Value) -> PredicateNode {
        PredicateNode {
            op,
            attribute: Some(attribute.to_string()),
            value: Some(value),
            ..Default::default()
        }
    }

    fn combined(op: Op, children: Vec<PredicateNode>) -> PredicateNode {
        PredicateNode {
            op,
            children: Some(children),
            ..Default::default()
        }
    }

    fn on_condition(id: &str, effect: PolicyEffect, condition: PredicateNode) -> PermissionPolicy {
        PermissionPolicy {
            condition: Some(condition),
            ..rule(id, "m", None, PermissionAction::All, effect, None)
        }
    }

    /// A shape of a condition around `p`: its name, the condition, and what it says
    /// when `p` is true or false.
    type Shape = (&'static str, PredicateNode, fn(bool) -> bool);

    fn shapes(p: &PredicateNode) -> [Shape; 5] {
        let not = |child| combined(Op::Not, vec![child]);
        let p = || p.clone();
        [
            ("p", p(), |p| p),
            ("not p", not(p()), |p| !p),
            ("not not p", not(not(p())), |p| p),
            (
                "not (p or false)",
                not(combined(Op::Or, vec![p(), combined(Op::Or, vec![])])),
                |p| !p,
            ),
            (
                "true and not p",
                combined(Op::And, vec![combined(Op::And, vec![]), not(p())]),
                |p| !p,
            ),
        ]
    }

    /// The decisions of `condition` on a write of `record`, and then on what has
    /// no record or no field: a write without it, a read, an entry of a push. For
    /// an allow alone, and for a deny beside an allow of everything.
    async fn decisions(
        condition: &PredicateNode,
        who: Option<&topgun_core::Principal>,
        record: &rmpv::Value,
    ) -> [[PolicyDecision; 4]; 2] {
        let allow = on_condition("allow", PolicyEffect::Allow, condition.clone());
        let deny = on_condition("deny", PolicyEffect::Deny, condition.clone());
        let mut out = [[Allowed; 4]; 2];
        for (policies, out) in [vec![allow], vec![allow_all(), deny]]
            .into_iter()
            .zip(&mut out)
        {
            let eval = configured(policies);
            let rules = eval.rules_for(who, PermissionAction::Write, "m").await;
            *out = [
                write(&eval, who, record).await,
                write(&eval, who, &rec(vec![])).await,
                read(&eval, who, "m").await,
                rules.decide(Some("k"), &rmpv::Value::Nil),
            ];
        }
        out
    }

    #[tokio::test]
    async fn a_malformed_condition_opens_nothing() {
        let list = |items: &[&str]| rmpv::Value::Array(items.iter().map(|i| s(i)).collect());
        let record = rec(vec![("f", s("abc")), ("l", list(&["a", "b"]))]);

        let malformed = malformed_examples();
        assert_eq!(malformed.len(), 16);
        for (name, p) in malformed {
            for (shape, condition, _) in shapes(&p) {
                assert_eq!(
                    decisions(&condition, None, &record).await,
                    [[Denied; 4]; 2],
                    "{name}, as {shape}"
                );
            }
        }

        // A comparison of the caller or the resource with another kind, whoever asks.
        let with_tenant = topgun_core::Principal {
            roles: vec!["user".to_string()],
            ..tenanted("alice", Some("acme"))
        };
        let without = principal("alice", &["user"]);
        let mut opened = Vec::new();
        for p in wrong_kind_examples() {
            for (shape, condition, _) in shapes(&p) {
                for who in [Some(&with_tenant), Some(&without), None] {
                    if decisions(&condition, who, &record).await != [[Denied; 4]; 2] {
                        let tenant = who.map(|who| &who.tenant);
                        opened.push(format!("{p:?}, as {shape}, for {tenant:?}"));
                    }
                }
            }
        }
        assert!(
            opened.is_empty(),
            "{}:\n{}",
            opened.len(),
            opened.join("\n")
        );

        // The same shapes of well-formed nodes: (node, with the field, without).
        let is_abc = || leaf(Op::Eq, "f", s("abc"));
        for (p, with, without) in [
            (is_abc(), true, false),
            (leaf(Op::Neq, "f", s("abc")), false, false),
            (leaf(Op::Gt, "f", s("a")), true, false),
            (leaf(Op::Gte, "f", s("b")), false, false),
            (leaf(Op::Lt, "f", s("b")), true, false),
            (leaf(Op::Lte, "f", s("")), false, false),
            (leaf(Op::In, "f", list(&["abc"])), true, false),
            (leaf(Op::In, "f", list(&[])), false, false),
            (leaf(Op::Between, "f", list(&["a", "b"])), true, false),
            (leaf(Op::ContainsAll, "l", list(&["a"])), true, false),
            (leaf(Op::ContainsAny, "l", list(&[])), false, false),
            (leaf(Op::StartsWith, "f", s("a")), true, false),
            (leaf(Op::EndsWith, "f", s("a")), false, false),
            (leaf(Op::Regex, "f", s("^a")), true, false),
            (leaf(Op::Regex, "f", s("a^b")), false, false),
            (leaf(Op::Like, "f", s("A%")), true, false),
            (leaf(Op::IsNull, "f", rmpv::Value::Nil), false, true),
            (leaf(Op::IsNotNull, "f", rmpv::Value::Nil), true, false),
            (combined(Op::And, vec![is_abc()]), true, false),
            (combined(Op::Or, vec![is_abc()]), true, false),
            (combined(Op::Not, vec![is_abc()]), false, true),
        ] {
            for (shape, condition, says) in shapes(&p) {
                // A read and an entry of a push show no record.
                let [allow, deny] = [true, false].map(|when| {
                    let decide = |holds| if holds == when { Allowed } else { Denied };
                    [decide(says(with)), decide(says(without)), Denied, Denied]
                });
                assert_eq!(
                    decisions(&condition, None, &record).await,
                    [allow, deny],
                    "{p:?}, as {shape}"
                );
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn a_stored_malformed_condition_loads_with_a_warning() {
        /// Id, effect, condition, and its lines as path and text.
        type Row<'a> = (
            &'a str,
            PolicyEffect,
            PredicateNode,
            Vec<(&'a str, &'a str)>,
        );

        let not = |child| combined(Op::Not, vec![child]);
        let bad = || leaf(Op::Regex, "f", s("("));
        let unknown_reference = PredicateNode {
            value: None,
            value_ref: Some("foo.y".to_string()),
            ..leaf(Op::Eq, "f", s(""))
        };
        let good = leaf(Op::Regex, "f", s("^a"));
        let good_too = leaf(Op::Eq, "f", s("other"));
        let malformed =
            "it is now unknown: it cannot make an allow match, nor keep a deny from applying";
        let everybody = "`and` without children holds for everybody";
        let nobody = "`or` without children holds for nobody";
        let unknown = "foo.y is not a known condition namespace";
        let rows: Vec<Row> = vec![
            (
                "deny-bad",
                PolicyEffect::Deny,
                bad(),
                vec![("condition: ", malformed)],
            ),
            (
                "two-bad",
                PolicyEffect::Allow,
                combined(Op::And, vec![good.clone(), not(bad()), bad()]),
                vec![("condition.children[1].children[0]: ", malformed)],
            ),
            (
                "no-children",
                PolicyEffect::Allow,
                PredicateNode {
                    op: Op::And,
                    ..Default::default()
                },
                vec![("condition: ", malformed)],
            ),
            (
                "allow-and-of-nothing",
                PolicyEffect::Allow,
                combined(Op::And, vec![]),
                vec![("condition: ", everybody)],
            ),
            (
                "or-of-nothing",
                PolicyEffect::Allow,
                not(combined(Op::Or, vec![])),
                vec![("condition.children[0]: ", nobody)],
            ),
            (
                "both",
                PolicyEffect::Allow,
                combined(Op::Or, vec![unknown_reference, bad()]),
                vec![("", unknown), ("condition.children[1]: ", malformed)],
            ),
            ("good", PolicyEffect::Allow, good.clone(), vec![]),
            (
                "children-nobody-reads",
                PolicyEffect::Allow,
                PredicateNode {
                    children: Some(vec![bad(), combined(Op::And, vec![])]),
                    ..good
                },
                vec![],
            ),
            (
                "long-name",
                PolicyEffect::Allow,
                leaf(Op::Regex, &"x".repeat(1000), s("(")),
                vec![("condition: ", malformed)],
            ),
            (
                "role-compared",
                PolicyEffect::Allow,
                combined(
                    Op::Or,
                    vec![good_too, leaf(Op::Neq, "auth.roles", s("banned"))],
                ),
                vec![(
                    "condition.children[1]: `neq` on `auth.roles` with `\"banned\"`: ",
                    "`auth.roles` is a list of texts; for one role write \
                     `auth.roles contains '…'` or \
                     `{\"op\":\"in\",\"attribute\":\"auth.roles\",\"value\":\"…\"}`, for one of several, in \
                     JSON, `containsAny`; it is now unknown: ",
                )],
            ),
        ];
        let mut loaded = std::collections::HashMap::new();
        let log = logged_by(|| {
            for (id, effect, condition, _) in &rows {
                let bytes = rmp_serde::to_vec_named(&EarlierPolicy {
                    id: (*id).to_string(),
                    map_pattern: "m".to_string(),
                    action: PermissionAction::Write,
                    effect: *effect,
                    condition: Some(condition.clone()),
                })
                .unwrap();
                let policy = decode(&bytes).unwrap_or_else(|e| panic!("{id} must load: {e}"));
                loaded.insert(*id, policy);
            }
        });
        for (id, _, _, expected) in &rows {
            let lines: Vec<&str> = (log.lines())
                .filter(|line| line.contains(&format!("policy {id}: ")))
                .collect();
            assert_eq!(lines.len(), expected.len(), "{id}: {log}");
            for (line, (path, text)) in lines.iter().zip(expected) {
                assert!(line.contains(" WARN "), "{line}");
                assert!(line.contains(&format!("policy {id}: {path}")), "{line}");
                assert!(line.contains(text), "{line}");
            }
        }
        assert!(!log.contains(&"x".repeat(81)), "{log}");

        let record = rec(vec![("f", s("abc"))]);
        let deny = configured(vec![allow_all(), loaded.remove("deny-bad").unwrap()]);
        assert_eq!(write(&deny, None, &record).await, Denied);
        let member = principal("alice", &["user"]);
        let role = configured(vec![loaded.remove("role-compared").unwrap()]);
        assert_eq!(write(&role, Some(&member), &record).await, Denied);
        let allow = configured(vec![loaded.remove("allow-and-of-nothing").unwrap()]);
        assert_eq!(write(&allow, None, &record).await, Allowed);
    }

    // -- Conditions on record fields (TG-AUTHZ-003) --

    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn a_stored_condition_on_a_record_field_loads_with_a_warning() {
        use PermissionAction::{All, Read, Remove, Write};
        use PolicyEffect::{Allow, Deny};

        /// Id, action, effect, condition, and its lines as place and text.
        type Row<'a> = (
            &'a str,
            PermissionAction,
            PolicyEffect,
            PredicateNode,
            Vec<(&'a str, &'a str)>,
        );

        const READS: &str = "names a record field, and the policy is for `read`: ";
        const ALL: &str = "names a record field, and the policy is for `all`: ";
        const REMOVES: &str = "names a record field, and the policy is for `remove`: ";
        const RULE: &str = "where an operation shows no record this is unknown; it cannot make \
             an allow match, nor keep a deny from applying. ";
        const ADVICE: [(&str, &str); 3] = [
            (
                READS,
                "A read condition can ask about the caller and the map only. Do not just drop the \
                 record field from an allow: it would then open every record of the map",
            ),
            (
                ALL,
                "For writes, send it with the action `write`. A deny then no longer refuses reads: \
                 to keep that, first store a deny for `read` under another id. A policy for `read` \
                 can ask about the caller and the map only; an allow without a condition opens \
                 every record of the map to every caller",
            ),
            (
                REMOVES,
                "No operation is judged as `remove`: this policy has no effect and can be deleted",
            ),
        ];
        let secret = || leaf(Op::Eq, "secret", true.into());
        let by_reference = PredicateNode {
            value: None,
            value_ref: Some("data.owner".to_string()),
            ..leaf(Op::Eq, "auth.id", s(""))
        };
        let nested = |node| {
            let by_role = leaf(Op::In, "auth.roles", s("admin"));
            combined(Op::Or, vec![by_role, combined(Op::Not, vec![node])])
        };
        let on_secret = "condition: `eq` on `secret` with `true`: ";
        let inside = "condition.children[1].children[0]: `eq` on `secret` with `true`: ";
        let rows: Vec<Row> = vec![
            ("f-read", Read, Deny, secret(), vec![(on_secret, READS)]),
            ("f-all", All, Deny, secret(), vec![(on_secret, ALL)]),
            (
                "f-remove",
                Remove,
                Allow,
                secret(),
                vec![(on_secret, REMOVES)],
            ),
            (
                "f-nested",
                All,
                Allow,
                nested(secret()),
                vec![(inside, ALL)],
            ),
            (
                "f-ref",
                Read,
                Allow,
                by_reference.clone(),
                vec![("condition: `eq` on `auth.id`: ", READS)],
            ),
            (
                "f-malformed",
                All,
                Allow,
                combined(Op::And, vec![secret(), leaf(Op::Regex, "auth.id", s("("))]),
                vec![
                    (
                        "condition.children[1]: `regex` on `auth.id` with `\"(\"`: ",
                        "unclosed group",
                    ),
                    ("condition.children[0]: `eq` on `secret` with `true`: ", ALL),
                ],
            ),
            ("f-write", Write, Deny, secret(), vec![]),
            ("f-write-ref", Write, Allow, by_reference, vec![]),
            (
                "f-caller",
                All,
                Allow,
                leaf(Op::Eq, "auth.id", s("alice")),
                vec![],
            ),
        ];
        let mut loaded = std::collections::HashMap::new();
        let log = logged_by(|| {
            for (id, action, effect, condition, _) in &rows {
                let bytes = rmp_serde::to_vec_named(&EarlierPolicy {
                    id: (*id).to_string(),
                    map_pattern: "m".to_string(),
                    action: *action,
                    effect: *effect,
                    condition: Some(condition.clone()),
                })
                .unwrap();
                let policy = decode(&bytes).unwrap_or_else(|e| panic!("{id} must load: {e}"));
                loaded.insert(*id, policy);
            }
        });

        let shut = configured(vec![allow_all(), loaded.remove("f-all").unwrap()]);
        let secret = rec(vec![("secret", true.into())]);
        let open = rec(vec![("secret", false.into())]);
        assert_eq!(read(&shut, None, "m").await, Denied);
        assert_eq!(write(&shut, None, &secret).await, Denied);
        assert_eq!(write(&shut, None, &open).await, Allowed);
        let writes = configured(vec![allow_all(), loaded.remove("f-write").unwrap()]);
        assert_eq!(read(&writes, None, "m").await, Allowed);
        assert_eq!(write(&writes, None, &secret).await, Denied);

        for (id, _, _, _, expected) in &rows {
            let lines: Vec<&str> = (log.lines())
                .filter(|line| line.contains(&format!("policy {id}: ")))
                .collect();
            assert_eq!(lines.len(), expected.len(), "{id}: {log}");
            for (line, (place, reason)) in lines.iter().zip(expected) {
                assert!(line.contains(" WARN "), "{line}");
                assert!(line.contains(&format!("policy {id}: {place}")), "{line}");
                let advice = ADVICE.iter().find(|(action, _)| action == reason);
                let text = advice.map_or((*reason).to_string(), |(action, advice)| {
                    format!("{action}{RULE}{advice}")
                });
                assert!(line.contains(&text), "{line}");
                assert_eq!(line.contains(RULE), advice.is_some(), "{line}");
            }
        }
    }

    #[test]
    fn a_deny_that_cannot_see_the_record_says_so_once() {
        use futures_util::FutureExt;
        use PermissionAction::{All, Read, Write};
        use PolicyEffect::Deny;

        // The ids are used by no other test: the logged set is process-wide.
        let on = |id: &str, map: &str, action, condition: &str| {
            rule(id, map, None, action, Deny, Some(condition))
        };
        let secret = "data.secret == true";
        let eval = configured(vec![
            allow_all(),
            on("blind-one", "*", Write, secret),
            on("blind-two", "c.two", Write, secret),
            on("blind-sees", "o.sees", Write, secret),
            on("blind-empty", "o.empty", Write, "!(data.secret == false)"),
            on("blind-null", "o.empty", Write, "data.secret == null"),
            on("blind-caller", "o.caller", Write, "auth.tenant == 'acme'"),
            on("blind-all", "o.all", All, secret),
            on("blind-read", "o.read", Read, secret),
        ]);
        let alice = principal("alice", &[]);
        let now = |decision: PolicyDecision, expected| assert_eq!(decision, expected);
        let ask = |action, map: &str, key: Option<&str>, data: &rmpv::Value| {
            eval.evaluate_key(Some(&alice), action, map, key, data)
                .now_or_never()
                .expect("an in-memory store answers at once")
        };
        let nil = rmpv::Value::Nil;
        let [put, open, remove] = [
            rec(vec![("secret", true.into())]),
            rec(vec![("secret", false.into())]),
            rec(vec![]),
        ];

        let quiet = logged_by(|| {
            now(ask(Write, "o.sees", Some("k"), &put), Denied);
            now(ask(Write, "o.sees", Some("k"), &open), Allowed);
            now(ask(Write, "o.sees", Some("k"), &remove), Allowed);
            now(ask(Read, "o.read", None, &nil), Denied);
            now(ask(Read, "o.sees", None, &nil), Allowed);
        });
        assert_eq!(quiet.lines().count(), 0, "{quiet}");

        let log = logged_by(|| {
            // A topic message, an OR-Map add and a push of three entries.
            now(ask(Write, "news\nforged", None, &nil), Denied);
            now(ask(Write, "tags", Some("k"), &nil), Denied);
            let rules = eval
                .rules_for(Some(&alice), Write, "tags")
                .now_or_never()
                .expect("an in-memory store answers at once");
            for key in ["a", "b", "c"] {
                now(rules.decide(Some(key), &nil), Denied);
            }
            now(ask(Write, "c.two", None, &nil), Denied);
            for map in ["o.empty", "o.caller", "o.all", "o.read"] {
                now(ask(Write, map, Some("k"), &nil), Denied);
            }
        });
        let line = |id: &str, map: &str| {
            format!(
                "policy {id}: refused a write on {map} that shows no record: a condition on a \
                 record field cannot judge OR-Map values, topic messages and counters. Name the \
                 maps it is meant for in `mapPattern`"
            )
        };
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(lines.iter().all(|line| line.contains(" WARN ")), "{log}");
        assert!(
            lines[0].ends_with(&line("blind-one", "news\\nforged")),
            "{log}"
        );
        assert!(lines[1].ends_with(&line("blind-two", "c.two")), "{log}");
    }

    /// The store of patterns is seen through what is compiled here again: a
    /// pattern it holds is not.
    #[tokio::test]
    async fn a_literal_pattern_of_a_policy_is_compiled_once() {
        /// How many patterns `times` decisions without a record compile.
        async fn compiled(condition: PredicateNode, times: usize, data: &rmpv::Value) -> u64 {
            let eval = configured(vec![on_condition("p", PolicyEffect::Allow, condition)]);
            let rules = eval.rules_for(None, PermissionAction::Write, "m").await;
            let before = COMPILATIONS.get();
            for _ in 0..times {
                let _ = rules.decide(Some("k"), data);
            }
            COMPILATIONS.get() - before
        }
        let nil = rmpv::Value::Nil;

        // The patterns are used by no other test: the store is process-wide.
        for (op, pattern) in [
            (Op::Regex, "^once-[a-z]+$"),
            (Op::Regex, "(once"),
            (Op::Like, "once-%"),
        ] {
            assert_eq!(compiled(leaf(op, "x", s(pattern)), 1_000, &nil).await, 1);
        }

        // One that a reference names is compiled each time and not kept.
        let pattern = "^from-a-reference$";
        let data = rec(vec![("x", s("a")), ("pattern", s(pattern))]);
        let referred = PredicateNode {
            value: None,
            value_ref: Some("data.pattern".to_string()),
            ..leaf(Op::Regex, "x", nil.clone())
        };
        assert_eq!(compiled(referred, 3, &data).await, 3);
        assert_eq!(compiled(leaf(Op::Regex, "x", s(pattern)), 1, &nil).await, 1);

        // Nor is one of an upsert, which is refused here for its second child.
        let literal = || leaf(Op::Regex, "x", s("^from-an-upsert$"));
        let refused = combined(Op::And, vec![literal(), combined(Op::Or, vec![])]);
        let policy = on_condition("refused", PolicyEffect::Allow, refused);
        assert!(validate_policy(&policy, false).is_err());
        assert_eq!(compiled(literal(), 1, &nil).await, 1);
    }

    // -- Generated placeholder matching against a segment-wise reference --

    use proptest::strategy::{BoxedStrategy, Just, Strategy, Union};

    /// One segment of a generated pattern. Kept structured, so the reference
    /// below never re-parses the rendered pattern string.
    #[derive(Debug, Clone)]
    enum GenSeg {
        Lit(String),
        Star,
        StarStar,
        Id,
        Tenant,
    }

    impl GenSeg {
        fn render(&self) -> &str {
            match self {
                Self::Lit(literal) => literal,
                Self::Star => "*",
                Self::StarStar => "**",
                Self::Id => "{auth.id}",
                Self::Tenant => "{auth.tenant}",
            }
        }

        /// The principal's value a placeholder names, raw: `None` for a
        /// segment that is no placeholder or a value the principal lacks.
        fn value<'a>(&self, who: Option<&'a topgun_core::Principal>) -> Option<&'a str> {
            match self {
                Self::Id => who.map(|p| p.id.as_str()),
                Self::Tenant => who.and_then(|p| p.tenant.as_deref()),
                _ => None,
            }
        }

        fn is_placeholder(&self) -> bool {
            matches!(self, Self::Id | Self::Tenant)
        }
    }

    fn render_segments(segments: &[GenSeg], sep: char) -> String {
        segments
            .iter()
            .map(GenSeg::render)
            .collect::<Vec<_>>()
            .join(&sep.to_string())
    }

    #[derive(Debug, Clone, Copy)]
    enum RefSeg<'a> {
        Lit(&'a str),
        One,
        Any,
    }

    /// TG-AUTHZ-003 clauses (1)-(2), read from the statement rather than from
    /// `resolve_pattern`: a placeholder takes the principal's value when the
    /// principal is present and the value is present, non-empty and free of
    /// `sep`, and is then compared byte for byte, whatever it contains. The
    /// flag reports an unfillable placeholder, resolved here as one segment.
    fn reference_segments<'a>(
        segments: &'a [GenSeg],
        who: Option<&'a topgun_core::Principal>,
        sep: char,
    ) -> (Vec<RefSeg<'a>>, bool) {
        let mut unfilled = false;
        let resolved = segments
            .iter()
            .map(|segment| match segment {
                GenSeg::Lit(literal) => RefSeg::Lit(literal),
                GenSeg::Star => RefSeg::One,
                GenSeg::StarStar => RefSeg::Any,
                GenSeg::Id | GenSeg::Tenant => match segment.value(who) {
                    Some(value) if who.is_some() && !value.is_empty() && !value.contains(sep) => {
                        RefSeg::Lit(value)
                    }
                    _ => {
                        unfilled = true;
                        RefSeg::One
                    }
                },
            })
            .collect();
        (resolved, unfilled)
    }

    /// Whether `pattern` matches `name` split at `sep`, by a boolean table
    /// over (pattern position, input position) instead of the recursion
    /// `match_segments` uses, so the two cannot share a mistake.
    fn reference_match(pattern: &[RefSeg], name: &str, sep: char) -> bool {
        let input: Vec<&str> = name.split(sep).collect();
        let (n, m) = (pattern.len(), input.len());
        // matches[i][j]: pattern[i..] matches input[j..].
        let mut matches = vec![vec![false; m + 1]; n + 1];
        matches[n][m] = true;
        for i in (0..n).rev() {
            for j in (0..=m).rev() {
                matches[i][j] = match pattern[i] {
                    RefSeg::Any => matches[i + 1][j] || (j < m && matches[i][j + 1]),
                    RefSeg::One => j < m && matches[i + 1][j + 1],
                    RefSeg::Lit(literal) => j < m && literal == input[j] && matches[i + 1][j + 1],
                };
            }
        }
        matches[0][0]
    }

    #[derive(Debug, Clone)]
    struct PlaceholderCase {
        map_pattern: Vec<GenSeg>,
        key_pattern: Option<Vec<GenSeg>>,
        who: Option<topgun_core::Principal>,
        map: String,
        key: Option<String>,
        /// Some segment of the map or key was derived as a near miss.
        near_miss: bool,
        allow_id: usize,
        deny_id: usize,
    }

    /// Whether a write policy with the case's patterns applies, per
    /// TG-AUTHZ-003 and TG-AUTHZ-004: an unfilled placeholder makes an allow
    /// not apply and a deny's map segment one `*`; a deny's `keyPattern` with
    /// an unfilled placeholder, or on an operation with no key, applies to
    /// every key; a pattern that is a lone `*` matches every name.
    fn reference_applies(case: &PlaceholderCase, deny: bool) -> bool {
        let who = case.who.as_ref();
        let map_applies = render_segments(&case.map_pattern, '.') == "*" || {
            let (segments, unfilled) = reference_segments(&case.map_pattern, who, '.');
            (deny || !unfilled) && reference_match(&segments, &case.map, '.')
        };
        let key_applies = match (&case.key_pattern, &case.key) {
            (None, _) => true,
            (Some(_), None) => deny,
            (Some(key_pattern), Some(key)) => {
                render_segments(key_pattern, ':') == "*" || {
                    let (segments, unfilled) = reference_segments(key_pattern, who, ':');
                    if unfilled {
                        deny
                    } else {
                        reference_match(&segments, key, ':')
                    }
                }
            }
        };
        map_applies && key_applies
    }

    const LITERAL_CHARS: [char; 6] = ['a', 'b', 'A', 'é', 'İ', 'ß'];

    /// A literal of 1-3 characters; `other_sep`, the other pattern's
    /// separator, is an ordinary character here.
    fn gen_literal(other_sep: char) -> impl Strategy<Value = String> {
        let mut chars = LITERAL_CHARS.to_vec();
        chars.push(other_sep);
        proptest::collection::vec(proptest::sample::select(chars), 1..=3)
            .prop_map(|chars| chars.into_iter().collect())
    }

    fn gen_segment(other_sep: char) -> impl Strategy<Value = GenSeg> {
        proptest::prop_oneof![
            3 => gen_literal(other_sep).prop_map(GenSeg::Lit),
            1 => Just(GenSeg::Star),
            1 => Just(GenSeg::StarStar),
            4 => Just(GenSeg::Id),
            4 => Just(GenSeg::Tenant),
        ]
    }

    /// Ids and tenants an operator would not expect: empty, glob-like,
    /// placeholder-like, holding either separator, case variants, non-ASCII
    /// and a NUL.
    fn gen_principal_value() -> impl Strategy<Value = String> {
        let raw = proptest::collection::vec(
            proptest::sample::select(vec!['a', 'A', '.', ':', '*', '{', '}', 'é', 'İ', '\u{0}']),
            1..=4,
        )
        .prop_map(|chars| chars.into_iter().collect::<String>());
        proptest::prop_oneof![
            Just(String::new()),
            Just("*".to_string()),
            Just("**".to_string()),
            Just("{auth.id}".to_string()),
            Just("a.b".to_string()),
            Just("a:b".to_string()),
            Just("A".to_string()),
            raw,
        ]
    }

    fn gen_principal() -> impl Strategy<Value = Option<topgun_core::Principal>> {
        let tenant = proptest::prop_oneof![
            1 => Just(None),
            2 => gen_principal_value().prop_map(Some),
        ];
        proptest::prop_oneof![
            1 => Just(None),
            7 => (gen_principal_value(), tenant).prop_map(|(id, tenant)| Some(topgun_core::Principal {
                id,
                roles: Vec::new(),
                tenant,
                kind: PrincipalKind::User,
            })),
        ]
    }

    /// `value` changed slightly: every character's case flipped, one
    /// character appended or the last one dropped; never `value` itself.
    fn near_miss(value: String) -> impl Strategy<Value = String> {
        (0..3_u8, proptest::sample::select(LITERAL_CHARS.to_vec())).prop_map(move |(how, extra)| {
            let flipped: String = value
                .chars()
                .map(|c| {
                    if c.is_uppercase() {
                        c.to_lowercase().to_string()
                    } else {
                        c.to_uppercase().to_string()
                    }
                })
                .collect();
            match how {
                0 if flipped != value => flipped,
                2 if !value.is_empty() => {
                    let mut shorter = value.clone();
                    shorter.pop();
                    shorter
                }
                _ => format!("{value}{extra}"),
            }
        })
    }

    /// The input segments one pattern segment is matched against, and
    /// whether they are a near miss.
    fn derived_segments(
        segment: &GenSeg,
        who: Option<&topgun_core::Principal>,
        other_sep: char,
    ) -> BoxedStrategy<(Vec<String>, bool)> {
        let exact_or_near = |value: String| -> BoxedStrategy<(Vec<String>, bool)> {
            proptest::prop_oneof![
                8 => Just((vec![value.clone()], false)),
                1 => near_miss(value).prop_map(|near| (vec![near], true)),
            ]
            .boxed()
        };
        match segment {
            GenSeg::Lit(literal) => exact_or_near(literal.clone()),
            GenSeg::Star => gen_literal(other_sep)
                .prop_map(|one| (vec![one], false))
                .boxed(),
            GenSeg::StarStar => proptest::collection::vec(gen_literal(other_sep), 0..=2)
                .prop_map(|many| (many, false))
                .boxed(),
            GenSeg::Id | GenSeg::Tenant => {
                // The placeholder's own raw value, separators and all, and
                // sometimes the other placeholder's, so a value read from the
                // wrong principal field lands on the segment too.
                let other = if matches!(segment, GenSeg::Id) {
                    GenSeg::Tenant
                } else {
                    GenSeg::Id
                };
                let mut options = Vec::new();
                if let Some(own) = segment.value(who) {
                    options.push((3, exact_or_near(own.to_string())));
                }
                if let Some(theirs) = other.value(who) {
                    options.push((1, exact_or_near(theirs.to_string())));
                }
                if options.is_empty() {
                    return gen_literal(other_sep)
                        .prop_map(|one| (vec![one], false))
                        .boxed();
                }
                Union::new_weighted(options).boxed()
            }
        }
    }

    /// A map name or key: half the time random segments, half derived
    /// segment by segment from `pattern`.
    fn gen_name(
        pattern: &[GenSeg],
        who: Option<&topgun_core::Principal>,
        sep: char,
    ) -> BoxedStrategy<(String, bool)> {
        let other_sep = if sep == '.' { ':' } else { '.' };
        let joiner = sep.to_string();
        let random = proptest::collection::vec(gen_literal(other_sep), 1..=5)
            .prop_map(move |segments| (segments.join(&joiner), false));
        let joiner = sep.to_string();
        let derived = pattern
            .iter()
            .map(|segment| derived_segments(segment, who, other_sep))
            .collect::<Vec<_>>()
            .prop_map(move |parts| {
                let near = parts.iter().any(|(_, near)| *near);
                let segments: Vec<String> = parts.into_iter().flat_map(|(s, _)| s).collect();
                (segments.join(&joiner), near)
            });
        proptest::prop_oneof![random, derived].boxed()
    }

    fn gen_placeholder_case() -> impl Strategy<Value = PlaceholderCase> {
        (
            proptest::collection::vec(gen_segment(':'), 1..=4),
            proptest::option::of(proptest::collection::vec(gen_segment('.'), 1..=3)),
            gen_principal(),
            0..8_usize,
            0..8_usize,
        )
            .prop_flat_map(|(map_pattern, key_pattern, who, allow_id, deny_id)| {
                let map = gen_name(&map_pattern, who.as_ref(), '.');
                // A key pattern absent still meets random keys.
                let key_source = key_pattern.clone().unwrap_or_else(|| vec![GenSeg::Star]);
                let key = proptest::prop_oneof![
                    1 => Just(None),
                    5 => gen_name(&key_source, who.as_ref(), ':').prop_map(Some),
                ];
                (
                    Just(map_pattern),
                    Just(key_pattern),
                    Just(who),
                    map,
                    key,
                    Just(allow_id),
                    Just(deny_id),
                )
            })
            .prop_map(
                |(map_pattern, key_pattern, who, (map, map_near), key, allow_id, deny_id)| {
                    let key_near = key.as_ref().is_some_and(|(_, near)| *near);
                    PlaceholderCase {
                        map_pattern,
                        key_pattern,
                        who,
                        map,
                        key: key.map(|(key, _)| key),
                        near_miss: map_near || key_near,
                        allow_id,
                        deny_id,
                    }
                },
            )
    }

    /// The case's patterns as a write allow and a write deny, checked against
    /// the grammar upsert admits, and the case as a failure message shows it.
    fn case_policies(case: &PlaceholderCase) -> (PermissionPolicy, PermissionPolicy, String) {
        let map_pattern = render_segments(&case.map_pattern, '.');
        let key_pattern = case
            .key_pattern
            .as_ref()
            .map(|segments| render_segments(segments, ':'));
        validate_pattern(&map_pattern, '.', "mapPattern", Some(true))
            .unwrap_or_else(|refusal| panic!("{map_pattern:?}: {refusal:?}"));
        if let Some(key_pattern) = &key_pattern {
            validate_pattern(key_pattern, ':', "keyPattern", Some(true))
                .unwrap_or_else(|refusal| panic!("{key_pattern:?}: {refusal:?}"));
        }
        let policy = |id: String, effect| PermissionPolicy {
            id,
            map_pattern: map_pattern.clone(),
            key_pattern: key_pattern.clone(),
            action: PermissionAction::Write,
            effect,
            condition: None,
        };
        let shown = format!(
            "mapPattern {map_pattern:?}, keyPattern {key_pattern:?}, principal {:?}, \
             map {:?}, key {:?}",
            case.who, case.map, case.key
        );
        (
            policy(format!("gen-allow-{}", case.allow_id), PolicyEffect::Allow),
            policy(format!("gen-deny-{}", case.deny_id), PolicyEffect::Deny),
            shown,
        )
    }

    /// TG-AUTHZ-003 over generated patterns, principals and names: through
    /// `evaluate_key` (so the store pre-filter is on the path) an allow
    /// applies exactly where the segment reference says, a deny applies
    /// exactly where it says, and a deny never narrows what its allow twin
    /// admits.
    #[test]
    fn placeholder_matching_agrees_with_a_segment_reference() {
        use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
        use std::cell::Cell;

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let filled_allows = Cell::new(0_u32);
        let unfilled_denies = Cell::new(0_u32);
        let near_misses_denied = Cell::new(0_u32);
        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 4096,
                failure_persistence: None,
                ..Config::default()
            },
            TestRng::deterministic_rng(RngAlgorithm::ChaCha),
        );
        runner
            .run(&gen_placeholder_case(), |case| {
                let (allow_policy, deny_policy, shown) = case_policies(&case);
                let decide = |policies| {
                    rt.block_on(configured(policies).evaluate_key(
                        case.who.as_ref(),
                        PermissionAction::Write,
                        &case.map,
                        case.key.as_deref(),
                        &rmpv::Value::Nil,
                    ))
                };
                let allow = decide(vec![allow_policy]);
                let deny = decide(vec![allow_all(), deny_policy]);
                proptest::prop_assert_eq!(
                    allow == Allowed,
                    reference_applies(&case, false),
                    "allow: {}",
                    shown
                );
                proptest::prop_assert_eq!(
                    deny == Denied,
                    reference_applies(&case, true),
                    "deny: {}",
                    shown
                );
                proptest::prop_assert!(
                    allow != Allowed || deny == Denied,
                    "a deny narrowed its allow twin: {}",
                    shown
                );

                let has_placeholder =
                    |segments: &[GenSeg]| segments.iter().any(GenSeg::is_placeholder);
                let has_unfilled = |segments: &[GenSeg], sep| {
                    reference_segments(segments, case.who.as_ref(), sep).1
                };
                if allow == Allowed
                    && (has_placeholder(&case.map_pattern)
                        || case.key_pattern.as_deref().is_some_and(has_placeholder))
                {
                    filled_allows.set(filled_allows.get() + 1);
                }
                if deny == Denied
                    && (has_unfilled(&case.map_pattern, '.')
                        || case
                            .key_pattern
                            .as_deref()
                            .is_some_and(|segments| has_unfilled(segments, ':')))
                {
                    unfilled_denies.set(unfilled_denies.get() + 1);
                }
                if case.near_miss && allow == Denied {
                    near_misses_denied.set(near_misses_denied.get() + 1);
                }
                Ok(())
            })
            .unwrap_or_else(|failure| panic!("{failure}"));

        // Read only after a green run, in which nothing was shrunk, so each
        // counts generated cases.
        let counts = (
            filled_allows.get(),
            unfilled_denies.get(),
            near_misses_denied.get(),
        );
        eprintln!("filled allows, unfilled denies, near misses denied: {counts:?}");
        assert!(
            counts.0 >= 200,
            "allows through a filled placeholder: {counts:?}"
        );
        assert!(
            counts.1 >= 200,
            "denies through an unfilled placeholder: {counts:?}"
        );
        assert!(counts.2 >= 200, "near misses an allow refused: {counts:?}");
    }

    // -- Pinned inputs of the generated placeholder property --

    #[tokio::test]
    async fn a_filled_placeholder_matches_its_value_case_sensitively() {
        // TG-AUTHZ-003: a filled value is compared byte for byte, so an id
        // that differs from the map name only in case does not match it.
        let eval = configured(vec![rule(
            "own-map",
            "{auth.id}",
            None,
            PermissionAction::Write,
            PolicyEffect::Allow,
            None,
        )]);
        let who = tenanted("a:b", None);
        assert_eq!(write_key(&eval, Some(&who), "A:B", None).await, Denied);
    }

    #[tokio::test]
    async fn a_filled_double_star_tenant_is_a_literal_segment() {
        // TG-AUTHZ-003: a filled `**` is the literal text `**`, never the
        // zero-or-more glob it would be if it were interpolated and re-read.
        let eval = configured(vec![rule(
            "own-tenant",
            "{auth.tenant}",
            None,
            PermissionAction::Write,
            PolicyEffect::Allow,
            None,
        )]);
        let who = tenanted("", Some("**"));
        assert_eq!(write_key(&eval, Some(&who), "a", None).await, Denied);
    }

    #[tokio::test]
    async fn a_missing_tenant_is_not_filled_from_the_principal_id() {
        // TG-AUTHZ-003: `{auth.tenant}` reads only the tenant; with none, the
        // deny's segment is one `*` and applies, whatever the id is.
        let eval = configured(vec![
            allow_all(),
            rule(
                "tenant-deny",
                "{auth.tenant}",
                None,
                PermissionAction::Write,
                PolicyEffect::Deny,
                None,
            ),
        ]);
        let who = tenanted("a:b", None);
        assert_eq!(write_key(&eval, Some(&who), "a", None).await, Denied);
    }

    #[tokio::test]
    async fn lone_star_key_pattern_matches_every_key_of_an_operation_with_a_key() {
        // TG-AUTHZ-003: a `keyPattern` that is a lone `*` matches every key,
        // whatever its segments; TG-AUTHZ-004: an operation with no key is
        // not admitted by such an allow, and such a deny applies to it.
        let allow = configured(vec![rule(
            "any-key",
            "m",
            Some("*"),
            PermissionAction::Write,
            PolicyEffect::Allow,
            None,
        )]);
        for key in ["a", "a:b", "a.b", ""] {
            assert_eq!(
                write_key(&allow, None, "m", Some(key)).await,
                Allowed,
                "key {key:?}"
            );
        }
        assert_eq!(write_key(&allow, None, "m", None).await, Denied);

        let deny = configured(vec![
            allow_all(),
            rule(
                "any-key-deny",
                "m",
                Some("*"),
                PermissionAction::Write,
                PolicyEffect::Deny,
                None,
            ),
        ]);
        assert_eq!(write_key(&deny, None, "m", Some("a:b")).await, Denied);
        assert_eq!(write_key(&deny, None, "m", None).await, Denied);
    }
}
