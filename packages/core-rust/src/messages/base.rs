//! Base message types shared across all message domains.
//!
//! These types correspond to the TypeScript Zod schemas in
//! `packages/core/src/schemas/base-schemas.ts`. All structs use
//! `#[serde(rename_all = "camelCase")]` to produce wire-compatible
//! `MsgPack` output via `rmp_serde::to_vec_named()`.

use std::collections::HashMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::hlc::{serde_number, LWWRecord, ORMapRecord};

// ---------------------------------------------------------------------------
// Double-Option helper for nullable + optional fields
// ---------------------------------------------------------------------------

/// Deserializes a field that is both optional (can be absent) and nullable (can be null).
///
/// This maps to the TS pattern `.nullable().optional()`:
/// - Absent field -> `None` (outer Option)
/// - Present field with null -> `Some(None)` (inner Option)
/// - Present field with value -> `Some(Some(value))`
///
/// Without this, serde collapses `null` into the outer `None`, losing the
/// distinction between "field absent" and "field explicitly null".
#[allow(clippy::option_option)]
fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Some(Option::deserialize(deserializer)?))
}

// ---------------------------------------------------------------------------
// Op origin (TG-SYNC-004 (e))
// ---------------------------------------------------------------------------

/// The largest floor kept: every id a client issues is a JS safe integer, so a
/// larger value names no op and is dropped rather than kept as a bound.
const MAX_OP_ORIGIN_FLOOR: u64 = (1 << 53) - 1;

/// An engine tracks at most this many of its own origins (TG-SYNC-004 (e)), so a
/// floors map never needs more.
const MAX_OP_ORIGIN_FLOORS: usize = 64;

/// The engine that wrote an op's row: 16 bytes, 32 lowercase hex on the wire.
///
/// `Debug` prints `OpOrigin(..)`: the value identifies a client engine, so it is
/// kept out of every debug print of the messages that carry it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpOrigin([u8; 16]);

impl OpOrigin {
    /// Parses exactly 32 characters of `[0-9a-f]`; anything else is `None`.
    #[must_use]
    pub fn from_hex(hex: &str) -> Option<Self> {
        fn nibble(c: u8) -> Option<u8> {
            match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                _ => None,
            }
        }
        let hex = hex.as_bytes();
        if hex.len() != 32 {
            return None;
        }
        let mut bytes = [0u8; 16];
        for (byte, pair) in bytes.iter_mut().zip(hex.chunks_exact(2)) {
            *byte = (nibble(pair[0])? << 4) | nibble(pair[1])?;
        }
        Some(Self(bytes))
    }

    fn hex(self) -> [u8; 32] {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut hex = [0u8; 32];
        for (pair, byte) in hex.chunks_exact_mut(2).zip(self.0) {
            pair[0] = DIGITS[usize::from(byte >> 4)];
            pair[1] = DIGITS[usize::from(byte & 0x0f)];
        }
        hex
    }
}

impl std::fmt::Debug for OpOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OpOrigin(..)")
    }
}

impl Serialize for OpOrigin {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let hex = self.hex();
        // Only ASCII hex digits are written into the buffer.
        serializer.serialize_str(std::str::from_utf8(&hex).expect("ASCII hex"))
    }
}

/// Per-origin floors a client reports (TG-SYNC-004 (e)): at most 64 distinct
/// origins, each with a value of at most 2^53 - 1, in the order first seen.
///
/// The storage is private, and the decoder and [`OpOriginFloors::from_pairs`]
/// build it through one insert routine, so every value that exists re-decodes to
/// itself. `Debug` prints the entry count only.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct OpOriginFloors(Vec<(OpOrigin, u64)>);

impl OpOriginFloors {
    /// Builds floors by the decoder's rules: a value above 2^53 - 1 is dropped, a
    /// repeated origin keeps the larger value wherever it appears, and a new origin
    /// beyond the 64th distinct one is dropped.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (OpOrigin, u64)>) -> Self {
        let mut floors = Self::default();
        for (origin, floor) in pairs {
            floors.insert(origin, floor);
        }
        floors
    }

    fn insert(&mut self, origin: OpOrigin, floor: u64) {
        if floor > MAX_OP_ORIGIN_FLOOR {
            return;
        }
        if let Some(kept) = self.0.iter_mut().find(|(kept, _)| *kept == origin) {
            kept.1 = kept.1.max(floor);
        } else if self.0.len() < MAX_OP_ORIGIN_FLOORS {
            self.0.push((origin, floor));
        }
    }

    /// The kept entries, in the order their origins were first seen.
    pub fn iter(&self) -> impl Iterator<Item = (OpOrigin, u64)> + '_ {
        self.0.iter().copied()
    }

    /// The number of kept origins.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether no origin is kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The floor kept for `origin`, if any.
    #[must_use]
    pub fn get(&self, origin: &OpOrigin) -> Option<u64> {
        self.0
            .iter()
            .find(|(kept, _)| kept == origin)
            .map(|(_, floor)| *floor)
    }
}

impl std::fmt::Debug for OpOriginFloors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpOriginFloors")
            .field("len", &self.0.len())
            .finish()
    }
}

impl Serialize for OpOriginFloors {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (origin, floor) in &self.0 {
            map.serialize_entry(origin, floor)?;
        }
        map.end()
    }
}

/// What a lenient visitor accepts; every other value is skipped as `None`.
///
/// A value these fields cannot use must never fail the frame that carries it
/// (an S2 client sends them to servers that ignore them), so the visitor reads
/// every msgpack family and drains what it does not accept with `IgnoredAny`,
/// without building a value.
trait Accept<'de>: Sized {
    type Value;

    fn str(self, _v: &str) -> Option<Self::Value> {
        None
    }

    fn u64(self, _v: u64) -> Option<Self::Value> {
        None
    }

    fn i64(self, v: i64) -> Option<Self::Value> {
        u64::try_from(v).ok().and_then(|v| self.u64(v))
    }

    fn f64(self, _v: f64) -> Option<Self::Value> {
        None
    }

    fn map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Option<Self::Value>, A::Error> {
        serde::de::Visitor::visit_map(serde::de::IgnoredAny, map)?;
        Ok(None)
    }
}

struct Lenient<K>(K);

impl<'de, K: Accept<'de>> serde::de::DeserializeSeed<'de> for Lenient<K> {
    type Value = Option<K::Value>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de, K: Accept<'de>> serde::de::Visitor<'de> for Lenient<K> {
    type Value = Option<K::Value>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any msgpack value")
    }

    fn visit_bool<E: serde::de::Error>(self, _v: bool) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(self.0.i64(v))
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(self.0.u64(v))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Ok(self.0.f64(v))
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(self.0.str(v))
    }

    // A msgpack str whose bytes are not UTF-8 arrives here, as does a bin.
    fn visit_bytes<E: serde::de::Error>(self, _v: &[u8]) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }

    // A msgpack ext arrives as a newtype around its (tag, data) pair.
    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer)?;
        Ok(None)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        serde::de::Visitor::visit_seq(serde::de::IgnoredAny, seq)?;
        Ok(None)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        self.0.map(map)
    }

    fn visit_enum<A: serde::de::EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
        serde::de::Visitor::visit_enum(serde::de::IgnoredAny, data)?;
        Ok(None)
    }
}

struct AcceptOrigin;

impl Accept<'_> for AcceptOrigin {
    type Value = OpOrigin;

    fn str(self, v: &str) -> Option<OpOrigin> {
        OpOrigin::from_hex(v)
    }
}

/// A floor in any msgpack number family. The range check is the insert
/// routine's alone, so this only turns an accepted number into a `u64`.
struct AcceptFloor;

impl Accept<'_> for AcceptFloor {
    type Value = u64;

    fn u64(self, v: u64) -> Option<u64> {
        Some(v)
    }

    // Excludes NaN and both infinities (their `fract` is NaN); a value past
    // `u64::MAX` saturates and is then dropped by the insert routine.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn f64(self, v: f64) -> Option<u64> {
        (v >= 0.0 && v.fract() == 0.0).then_some(v as u64)
    }
}

struct AcceptFloors;

impl<'de> Accept<'de> for AcceptFloors {
    type Value = OpOriginFloors;

    fn map<A: serde::de::MapAccess<'de>>(
        self,
        mut map: A,
    ) -> Result<Option<OpOriginFloors>, A::Error> {
        let mut floors = OpOriginFloors::default();
        // Every entry is read, so the decoder stays positioned for what follows.
        while let Some(origin) = map.next_key_seed(Lenient(AcceptOrigin))? {
            let floor = map.next_value_seed(Lenient(AcceptFloor))?;
            if let (Some(origin), Some(floor)) = (origin, floor) {
                floors.insert(origin, floor);
            }
        }
        Ok(Some(floors))
    }
}

/// Decodes `opOrigin`: a value that is not a valid origin, `nil` included, is
/// absent rather than an error.
fn deserialize_op_origin<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OpOrigin>, D::Error> {
    deserializer.deserialize_any(Lenient(AcceptOrigin))
}

/// Decodes `opOriginFloors`: a value that is not a map is absent and a bad entry
/// is dropped, rather than an error.
pub(crate) fn deserialize_op_origin_floors<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OpOriginFloors>, D::Error> {
    deserializer.deserialize_any(Lenient(AcceptFloors))
}

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

/// Write concern level defining when an operation is considered acknowledged.
///
/// Maps to `WriteConcernSchema` in `base-schemas.ts`.
/// Variant names use `SCREAMING_CASE` to match TS wire format exactly.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[allow(non_camel_case_types)]
pub enum WriteConcern {
    FIRE_AND_FORGET,
    MEMORY,
    APPLIED,
    REPLICATED,
    PERSISTED,
}

/// Unified change event type for query, search, and cluster subscription updates.
///
/// Maps to `ChangeEventTypeSchema` in `base-schemas.ts`.
/// `SearchUpdateTypeSchema` in `search-schemas.ts` is an alias for this enum.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChangeEventType {
    ENTER,
    UPDATE,
    LEAVE,
}

/// Predicate operators for query filtering.
///
/// Maps to `PredicateOpSchema` in `base-schemas.ts`.
/// Lowercase variants match the TS enum values exactly.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PredicateOp {
    #[default]
    Eq,
    Neq,
    Gt,
    Gte,
    Lt,
    Lte,
    Like,
    Regex,
    And,
    Or,
    Not,
    In,
    Between,
    #[serde(rename = "isNull")]
    IsNull,
    #[serde(rename = "isNotNull")]
    IsNotNull,
    #[serde(rename = "containsAll")]
    ContainsAll,
    #[serde(rename = "containsAny")]
    ContainsAny,
    #[serde(rename = "startsWith")]
    StartsWith,
    #[serde(rename = "endsWith")]
    EndsWith,
}

/// Sort direction for query ordering.
///
/// Maps to `z.enum(['asc', 'desc'])` in `QuerySchema.sort` in `base-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortDirection {
    Asc,
    Desc,
}

/// Aggregation function for GROUP BY queries.
///
/// `Count` is the default because it applies to every group without a field argument.
/// `Default` is required here so that `Aggregation` (which has a non-Option `func` field)
/// can derive `Default` without a hand-written impl.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AggFunc {
    #[default]
    Count,
    Sum,
    Min,
    Max,
    Avg,
}

/// A single aggregation specification: which function to apply and, for non-COUNT
/// functions, over which field.
///
/// `field` is `None` for COUNT, which is group-level and requires no field argument.
/// `Default` is derived because this struct has 2+ effective fields (rule 3 in PROJECT.md).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Aggregation {
    pub func: AggFunc,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub field: Option<String>,
}

/// A single sort field with direction, used in the ordered sort list.
///
/// Named struct chosen over bare tuple because `rmp_serde::to_vec_named` encodes named
/// struct fields as a `MessagePack` map with string keys, which matches the
/// `{ field, direction }` object format that `msgpackr` (TS) produces for array
/// elements. Bare tuples serialize as `MessagePack` arrays, producing a different
/// wire shape that msgpackr would decode as a two-element array rather than an object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SortField {
    pub field: String,
    pub direction: SortDirection,
}

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

/// A recursive predicate node for query filtering.
///
/// Maps to `PredicateNodeSchema` in `base-schemas.ts`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PredicateNode {
    pub op: PredicateOp,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub attribute: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub value: Option<rmpv::Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub children: Option<Vec<PredicateNode>>,
    /// Variable reference for predicate value resolution against an [`EvalContext`].
    ///
    /// Holds a dot-path string like `"auth.id"` or `"data.ownerId"`. When both
    /// `value` and `value_ref` are `Some`, `value_ref` takes precedence.
    /// Wire-compatible: absent in old clients deserializes as `None`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub value_ref: Option<String>,
}

/// Query parameters for filtering, sorting, pagination, and grouping.
///
/// Maps to `QuerySchema` in `base-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Query {
    /// Key-value filter conditions. `where` is a Rust keyword, so we use raw identifier syntax.
    #[serde(rename = "where")]
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub r#where: Option<HashMap<String, rmpv::Value>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub predicate: Option<PredicateNode>,
    /// Ordered sort fields. Order is caller-specified and preserved end-to-end.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub sort: Option<Vec<SortField>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cursor: Option<String>,
    /// GROUP BY columns for non-SQL query paths. Absent on existing TS clients deserializes to `None`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub group_by: Option<Vec<String>>,
    /// Field aggregation specifications for GROUP BY queries.
    ///
    /// Each entry names a function (SUM/MIN/MAX/AVG) and the field to aggregate.
    /// COUNT is always emitted unconditionally; an explicit `Count` entry is accepted but redundant.
    /// Absent when the client sends a groupBy-only query (COUNT-only mode, back-compat).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub aggregations: Option<Vec<Aggregation>>,
}

/// A client operation message containing CRDT data.
///
/// Maps to `ClientOpSchema` in `base-schemas.ts`.
///
/// Note: `Default` produces empty `map_name`/`key` -- for test convenience only.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::option_option)]
pub struct ClientOp {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub id: Option<String>,
    pub map_name: String,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub op_type: Option<String>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_double_option"
    )]
    pub record: Option<Option<LWWRecord<rmpv::Value>>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_double_option"
    )]
    pub or_record: Option<Option<ORMapRecord<rmpv::Value>>>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_double_option"
    )]
    pub or_tag: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub write_concern: Option<WriteConcern>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "serde_number::deserialize_option_u64"
    )]
    pub timeout: Option<u64>,
    /// The engine that wrote this op's row (TG-SYNC-004 (e)); absent when the
    /// client sent none or a value that is not an origin.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_op_origin"
    )]
    pub op_origin: Option<OpOrigin>,
}

/// Authentication message sent by client to server.
///
/// Maps to `AuthMessageSchema` in `base-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthMessage {
    pub token: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub protocol_version: Option<u32>,
    // Opaque server-issued device credential presented for present-or-mint device binding.
    // Additive/optional so old clients that never send it still authenticate.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub device_token: Option<String>,
}

/// Device-credential presentation, sent by a token-less client (`NO_AUTH`, or a
/// JWT client before it has a token) to obtain a server-issued device identity.
///
/// Kept ORTHOGONAL to `AUTH`: presenting device identity by overloading the `AUTH`
/// token field collides with JWT validation (a JWT server treats any `AUTH` as a JWT
/// attempt, fails an empty token, and tears the connection down). `DeviceHello` is a
/// distinct message the JWT Phase-1 loop silently drops (non-`AUTH`), so a token-less
/// client can present it without risking teardown; a `NO_AUTH` server handles it in
/// Phase 2 and replies `DEVICE_ACK`.
///
/// Maps to `DeviceHelloMessageSchema` in `base-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceHelloMessage {
    /// Opaque server-issued device credential presented for present-or-mint.
    /// Absent on a first-ever presentation (the server mints a fresh identity).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub device_token: Option<String>,
}

/// Authentication required message sent by server to client.
///
/// Maps to `AuthRequiredMessageSchema` in `base-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthRequiredMessage {}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hlc::Timestamp;

    /// Helper: round-trip a value through named `MsgPack` serialization.
    fn roundtrip_named<T>(val: &T) -> T
    where
        T: Serialize + serde::de::DeserializeOwned + std::fmt::Debug,
    {
        let bytes = rmp_serde::to_vec_named(val).expect("serialize");
        rmp_serde::from_slice(&bytes).expect("deserialize")
    }

    // ---- Enum round-trip tests ----

    #[test]
    fn write_concern_roundtrip() {
        let variants = vec![
            WriteConcern::FIRE_AND_FORGET,
            WriteConcern::MEMORY,
            WriteConcern::APPLIED,
            WriteConcern::REPLICATED,
            WriteConcern::PERSISTED,
        ];
        for v in &variants {
            assert_eq!(&roundtrip_named(v), v);
        }
    }

    #[test]
    fn write_concern_serializes_to_expected_strings() {
        let bytes = rmp_serde::to_vec_named(&WriteConcern::FIRE_AND_FORGET).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "FIRE_AND_FORGET");

        let bytes = rmp_serde::to_vec_named(&WriteConcern::PERSISTED).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "PERSISTED");
    }

    #[test]
    fn change_event_type_roundtrip() {
        let variants = vec![
            ChangeEventType::ENTER,
            ChangeEventType::UPDATE,
            ChangeEventType::LEAVE,
        ];
        for v in &variants {
            assert_eq!(&roundtrip_named(v), v);
        }
    }

    #[test]
    fn change_event_type_serializes_to_expected_strings() {
        let bytes = rmp_serde::to_vec_named(&ChangeEventType::ENTER).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "ENTER");
    }

    #[test]
    fn predicate_op_roundtrip() {
        let variants = vec![
            PredicateOp::Eq,
            PredicateOp::Neq,
            PredicateOp::Gt,
            PredicateOp::Gte,
            PredicateOp::Lt,
            PredicateOp::Lte,
            PredicateOp::Like,
            PredicateOp::Regex,
            PredicateOp::And,
            PredicateOp::Or,
            PredicateOp::Not,
            PredicateOp::In,
            PredicateOp::Between,
            PredicateOp::IsNull,
            PredicateOp::IsNotNull,
            PredicateOp::ContainsAll,
            PredicateOp::ContainsAny,
            PredicateOp::StartsWith,
            PredicateOp::EndsWith,
        ];
        for v in &variants {
            assert_eq!(&roundtrip_named(v), v);
        }
    }

    #[test]
    fn predicate_op_serializes_lowercase() {
        let bytes = rmp_serde::to_vec_named(&PredicateOp::Eq).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "eq");

        let bytes = rmp_serde::to_vec_named(&PredicateOp::Gte).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "gte");
    }

    #[test]
    fn sort_direction_roundtrip() {
        let variants = vec![SortDirection::Asc, SortDirection::Desc];
        for v in &variants {
            assert_eq!(&roundtrip_named(v), v);
        }
    }

    #[test]
    fn sort_direction_serializes_lowercase() {
        let bytes = rmp_serde::to_vec_named(&SortDirection::Asc).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "asc");

        let bytes = rmp_serde::to_vec_named(&SortDirection::Desc).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "desc");
    }

    #[test]
    fn agg_func_roundtrip() {
        let variants = vec![
            AggFunc::Count,
            AggFunc::Sum,
            AggFunc::Min,
            AggFunc::Max,
            AggFunc::Avg,
        ];
        for v in &variants {
            assert_eq!(&roundtrip_named(v), v);
        }
    }

    #[test]
    fn agg_func_serializes_camel_case() {
        let bytes = rmp_serde::to_vec_named(&AggFunc::Sum).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "sum");

        let bytes = rmp_serde::to_vec_named(&AggFunc::Count).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "count");
    }

    #[test]
    fn aggregation_roundtrip() {
        let agg = Aggregation {
            func: AggFunc::Sum,
            field: Some("price".to_string()),
        };
        assert_eq!(roundtrip_named(&agg), agg);

        let count_agg = Aggregation {
            func: AggFunc::Count,
            field: None,
        };
        assert_eq!(roundtrip_named(&count_agg), count_agg);
    }

    #[test]
    fn aggregation_field_omitted_when_none() {
        // When field is None, it must be absent from the serialized map (skip_serializing_if).
        let agg = Aggregation {
            func: AggFunc::Count,
            field: None,
        };
        let bytes = rmp_serde::to_vec_named(&agg).unwrap();
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        let map = val.as_map().expect("should be a map");
        let has_field_key = map.iter().any(|(k, _)| k.as_str() == Some("field"));
        assert!(
            !has_field_key,
            "field key must be absent when None (skip_serializing_if)"
        );
    }

    #[test]
    fn query_aggregations_key_present_when_some() {
        // When aggregations is Some, the camelCase key must appear in serialized output.
        let query = Query {
            r#where: None,
            predicate: None,
            sort: None,
            limit: None,
            cursor: None,
            group_by: Some(vec!["category".to_string()]),
            aggregations: Some(vec![Aggregation {
                func: AggFunc::Sum,
                field: Some("price".to_string()),
            }]),
        };
        let bytes = rmp_serde::to_vec_named(&query).unwrap();
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        let map = val.as_map().expect("should be a map");
        let has_agg_key = map.iter().any(|(k, _)| k.as_str() == Some("aggregations"));
        assert!(
            has_agg_key,
            "expected camelCase 'aggregations' key when Some"
        );
    }

    #[test]
    fn query_aggregations_absent_when_none() {
        // When aggregations is None, the key must be absent (skip_serializing_if).
        let query = Query {
            r#where: None,
            predicate: None,
            sort: None,
            limit: None,
            cursor: None,
            group_by: Some(vec!["category".to_string()]),
            aggregations: None,
        };
        let bytes = rmp_serde::to_vec_named(&query).unwrap();
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        let map = val.as_map().expect("should be a map");
        let has_agg_key = map.iter().any(|(k, _)| k.as_str() == Some("aggregations"));
        assert!(
            !has_agg_key,
            "aggregations key must be absent when None (skip_serializing_if)"
        );
    }

    // ---- Struct round-trip tests ----

    #[test]
    fn predicate_node_simple_roundtrip() {
        let node = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("name".to_string()),
            value: Some(rmpv::Value::String("Alice".into())),
            ..Default::default()
        };
        assert_eq!(roundtrip_named(&node), node);
    }

    #[test]
    fn predicate_node_value_ref_roundtrip() {
        let node = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("ownerId".to_string()),
            value_ref: Some("auth.id".to_string()),
            ..Default::default()
        };
        let rt = roundtrip_named(&node);
        assert_eq!(rt, node);
        assert_eq!(rt.value_ref, Some("auth.id".to_string()));
    }

    #[test]
    fn predicate_node_recursive_roundtrip() {
        let node = PredicateNode {
            op: PredicateOp::And,
            children: Some(vec![
                PredicateNode {
                    op: PredicateOp::Gt,
                    attribute: Some("age".to_string()),
                    value: Some(rmpv::Value::Integer(18.into())),
                    ..Default::default()
                },
                PredicateNode {
                    op: PredicateOp::Eq,
                    attribute: Some("active".to_string()),
                    value: Some(rmpv::Value::Boolean(true)),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        assert_eq!(roundtrip_named(&node), node);
    }

    #[test]
    fn query_full_roundtrip() {
        let mut where_clause = HashMap::new();
        where_clause.insert("status".to_string(), rmpv::Value::String("active".into()));

        let query = Query {
            r#where: Some(where_clause),
            predicate: Some(PredicateNode {
                op: PredicateOp::Eq,
                attribute: Some("type".to_string()),
                value: Some(rmpv::Value::String("user".into())),
                ..Default::default()
            }),
            sort: Some(vec![SortField {
                field: "createdAt".to_string(),
                direction: SortDirection::Desc,
            }]),
            limit: Some(50),
            cursor: Some("abc123".to_string()),
            group_by: None,
            aggregations: None,
        };
        assert_eq!(roundtrip_named(&query), query);
    }

    #[test]
    fn query_minimal_roundtrip() {
        let query = Query {
            r#where: None,
            predicate: None,
            sort: None,
            limit: None,
            cursor: None,
            group_by: None,
            aggregations: None,
        };
        assert_eq!(roundtrip_named(&query), query);
    }

    #[test]
    fn query_with_aggregations_roundtrip() {
        let query = Query {
            r#where: None,
            predicate: None,
            sort: None,
            limit: None,
            cursor: None,
            group_by: Some(vec!["category".to_string()]),
            aggregations: Some(vec![
                Aggregation {
                    func: AggFunc::Sum,
                    field: Some("price".to_string()),
                },
                Aggregation {
                    func: AggFunc::Count,
                    field: None,
                },
            ]),
        };
        assert_eq!(roundtrip_named(&query), query);
    }

    #[test]
    fn client_op_full_roundtrip() {
        let op = ClientOp {
            id: Some("op-1".to_string()),
            map_name: "users".to_string(),
            key: "user-1".to_string(),
            op_type: Some("set".to_string()),
            record: Some(Some(LWWRecord {
                value: Some(rmpv::Value::Map(vec![(
                    rmpv::Value::String("name".into()),
                    rmpv::Value::String("Alice".into()),
                )])),
                timestamp: Timestamp {
                    millis: 1_700_000_000_000,
                    counter: 1,
                    node_id: "node-1".to_string(),
                },
                ttl_ms: Some(60_000),
            })),
            or_record: None,
            or_tag: Some(Some("1700000000000:1:node-1".to_string())),
            write_concern: Some(WriteConcern::APPLIED),
            timeout: Some(5000),
            op_origin: OpOrigin::from_hex("0123456789abcdef0123456789abcdef"),
        };
        assert_eq!(roundtrip_named(&op), op);
    }

    #[test]
    fn client_op_minimal_roundtrip() {
        let op = ClientOp {
            id: None,
            map_name: "events".to_string(),
            key: "evt-1".to_string(),
            op_type: None,
            record: None,
            or_record: None,
            or_tag: None,
            write_concern: None,
            timeout: None,
            op_origin: None,
        };
        assert_eq!(roundtrip_named(&op), op);
    }

    #[test]
    fn client_op_nullable_record_null_roundtrip() {
        // record: nullable().optional() -- test the null case (Some(None))
        let op = ClientOp {
            id: None,
            map_name: "test".to_string(),
            key: "k".to_string(),
            op_type: None,
            record: Some(None),
            or_record: Some(None),
            or_tag: Some(None),
            write_concern: None,
            timeout: None,
            op_origin: None,
        };
        assert_eq!(roundtrip_named(&op), op);
    }

    #[test]
    fn auth_message_roundtrip() {
        let msg = AuthMessage {
            token: "jwt-token-here".to_string(),
            protocol_version: Some(1),
            device_token: None,
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn auth_message_without_version_roundtrip() {
        let msg = AuthMessage {
            token: "some-token".to_string(),
            protocol_version: None,
            device_token: None,
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn auth_required_message_roundtrip() {
        let msg = AuthRequiredMessage {};
        assert_eq!(roundtrip_named(&msg), msg);
    }

    // ---- camelCase field name verification ----

    #[test]
    fn auth_message_no_type_field() {
        // The type discriminator is owned by the Message enum, not by inner structs.
        // Verify AuthMessage no longer serializes a "type" key.
        let msg = AuthMessage {
            token: "t".to_string(),
            protocol_version: None,
            device_token: None,
        };
        let bytes = rmp_serde::to_vec_named(&msg).unwrap();
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        let map = val.as_map().expect("should be a map");

        let has_type_key = map.iter().any(|(k, _)| k.as_str() == Some("type"));
        assert!(!has_type_key, "inner struct must not have a 'type' field");
    }

    #[test]
    fn query_where_field_serializes_as_where() {
        let mut w = HashMap::new();
        w.insert("x".to_string(), rmpv::Value::Integer(1.into()));
        let query = Query {
            r#where: Some(w),
            predicate: None,
            sort: None,
            limit: None,
            cursor: None,
            group_by: None,
            aggregations: None,
        };
        let bytes = rmp_serde::to_vec_named(&query).unwrap();
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        let map = val.as_map().expect("should be a map");

        let has_where_key = map.iter().any(|(k, _)| k.as_str() == Some("where"));
        assert!(
            has_where_key,
            "expected 'where' field key in serialized output"
        );
    }

    #[test]
    fn client_op_camel_case_field_names() {
        let op = ClientOp {
            id: None,
            map_name: "test".to_string(),
            key: "k".to_string(),
            op_type: Some("set".to_string()),
            record: None,
            or_record: None,
            or_tag: None,
            write_concern: Some(WriteConcern::MEMORY),
            timeout: None,
            op_origin: None,
        };
        let bytes = rmp_serde::to_vec_named(&op).unwrap();
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        let map = val.as_map().expect("should be a map");

        let keys: Vec<&str> = map.iter().filter_map(|(k, _)| k.as_str()).collect();

        assert!(keys.contains(&"mapName"), "expected camelCase 'mapName'");
        assert!(keys.contains(&"opType"), "expected camelCase 'opType'");
        assert!(
            keys.contains(&"writeConcern"),
            "expected camelCase 'writeConcern'"
        );
    }

    // ---- Op origin (TG-SYNC-004 (e)) ----

    fn origin(n: u32) -> OpOrigin {
        OpOrigin::from_hex(&format!("{n:032x}")).expect("valid origin")
    }

    #[test]
    fn op_origin_parses_and_writes_32_lowercase_hex() {
        let hex = "0123456789abcdef0123456789abcdef";
        let parsed = OpOrigin::from_hex(hex).expect("valid origin");
        let bytes = rmp_serde::to_vec_named(&parsed).unwrap();
        let written: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(written.as_str(), Some(hex));
        for bad in [
            "",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789ABCDEF0123456789ABCDEF",
            "0123456789abcdef0123456789abcdeg",
            "0123456789abcdef0123456789abcd\u{e9}",
        ] {
            assert_eq!(OpOrigin::from_hex(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn client_op_debug_does_not_print_the_origin() {
        let op = ClientOp {
            map_name: "m".to_string(),
            key: "k".to_string(),
            op_origin: OpOrigin::from_hex("0123456789abcdef0123456789abcdef"),
            ..Default::default()
        };
        let printed = format!("{op:?} {op:#?}");
        assert!(printed.contains("OpOrigin(..)"), "{printed}");
        for leak in ["0123456789abcdef", "[1, 35, 69", "0x01"] {
            assert!(!printed.contains(leak), "{printed}");
        }
    }

    #[test]
    fn op_origin_floors_from_pairs_applies_the_decoder_rules() {
        let max = (1u64 << 53) - 1;
        let over = OpOrigin::from_hex(&"f".repeat(32)).unwrap();
        let mut pairs = vec![(over, max + 1)];
        pairs.extend((0..65).map(|n| (origin(n), u64::from(n))));
        // A kept origin repeated after the 64th distinct one keeps the larger value.
        pairs.push((origin(3), max));
        pairs.push((origin(5), 1));
        let floors = OpOriginFloors::from_pairs(pairs);

        assert_eq!(floors.len(), 64);
        assert_eq!(floors.get(&over), None, "a value above 2^53 - 1 is dropped");
        assert_eq!(
            floors.get(&origin(64)),
            None,
            "the 65th distinct origin is dropped"
        );
        assert_eq!(floors.get(&origin(3)), Some(max));
        assert_eq!(floors.get(&origin(5)), Some(5));
        let kept: Vec<OpOrigin> = floors.iter().map(|(o, _)| o).collect();
        assert_eq!(kept, (0..64).map(origin).collect::<Vec<_>>());

        for value in [floors, OpOriginFloors::default()] {
            let batch = crate::messages::sync::OpBatchPayload {
                op_origin_floors: Some(value),
                ..Default::default()
            };
            assert_eq!(roundtrip_named(&batch), batch);
        }
    }

    // ---- Timestamp camelCase verification (AC-5) ----

    #[test]
    fn timestamp_to_vec_named_camel_case() {
        let ts = Timestamp {
            millis: 1_700_000_000_000,
            counter: 42,
            node_id: "node-1".to_string(),
        };
        let bytes = rmp_serde::to_vec_named(&ts).unwrap();
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        let map = val.as_map().expect("should be a map");

        let keys: Vec<&str> = map.iter().filter_map(|(k, _)| k.as_str()).collect();

        assert!(
            keys.contains(&"nodeId"),
            "expected camelCase 'nodeId', got: {keys:?}"
        );
        assert!(keys.contains(&"millis"), "expected 'millis'");
        assert!(keys.contains(&"counter"), "expected 'counter'");
    }

    #[test]
    fn lww_record_to_vec_named_camel_case() {
        let record: LWWRecord<rmpv::Value> = LWWRecord {
            value: Some(rmpv::Value::String("test".into())),
            timestamp: Timestamp {
                millis: 100,
                counter: 0,
                node_id: "n".to_string(),
            },
            ttl_ms: Some(5000),
        };
        let bytes = rmp_serde::to_vec_named(&record).unwrap();
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        let map = val.as_map().expect("should be a map");

        let keys: Vec<&str> = map.iter().filter_map(|(k, _)| k.as_str()).collect();

        assert!(
            keys.contains(&"ttlMs"),
            "expected camelCase 'ttlMs', got: {keys:?}"
        );
    }

    #[test]
    fn or_map_record_to_vec_named_camel_case() {
        let record: ORMapRecord<rmpv::Value> = ORMapRecord {
            value: rmpv::Value::Integer(42.into()),
            timestamp: Timestamp {
                millis: 100,
                counter: 0,
                node_id: "n".to_string(),
            },
            tag: "100:0:n".to_string(),
            ttl_ms: Some(3000),
        };
        let bytes = rmp_serde::to_vec_named(&record).unwrap();
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).unwrap();
        let map = val.as_map().expect("should be a map");

        let keys: Vec<&str> = map.iter().filter_map(|(k, _)| k.as_str()).collect();

        assert!(
            keys.contains(&"ttlMs"),
            "expected camelCase 'ttlMs', got: {keys:?}"
        );
    }

    // ---- LWWRecord<rmpv::Value> round-trip (AC-lww-rmpv-roundtrip) ----

    #[test]
    fn lww_record_rmpv_value_roundtrip() {
        let record: LWWRecord<rmpv::Value> = LWWRecord {
            value: Some(rmpv::Value::Map(vec![
                (
                    rmpv::Value::String("name".into()),
                    rmpv::Value::String("Alice".into()),
                ),
                (
                    rmpv::Value::String("age".into()),
                    rmpv::Value::Integer(30.into()),
                ),
                (
                    rmpv::Value::String("tags".into()),
                    rmpv::Value::Array(vec![
                        rmpv::Value::String("admin".into()),
                        rmpv::Value::String("active".into()),
                    ]),
                ),
            ])),
            timestamp: Timestamp {
                millis: 1_700_000_000_000,
                counter: 7,
                node_id: "node-xyz".to_string(),
            },
            ttl_ms: Some(30_000),
        };
        let bytes = rmp_serde::to_vec_named(&record).unwrap();
        let decoded: LWWRecord<rmpv::Value> = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(record, decoded);
    }

    #[test]
    fn lww_record_rmpv_value_tombstone_roundtrip() {
        let record: LWWRecord<rmpv::Value> = LWWRecord {
            value: None,
            timestamp: Timestamp {
                millis: 1_700_000_000_000,
                counter: 0,
                node_id: "node-1".to_string(),
            },
            ttl_ms: None,
        };
        let bytes = rmp_serde::to_vec_named(&record).unwrap();
        let decoded: LWWRecord<rmpv::Value> = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(record, decoded);
    }

    // ---- Default derive tests ----

    #[test]
    fn query_default_constructs_all_none() {
        let q = Query::default();
        assert_eq!(q.r#where, None);
        assert_eq!(q.predicate, None);
        assert_eq!(q.sort, None);
        assert_eq!(q.limit, None);
        assert_eq!(q.cursor, None);
        assert_eq!(q.group_by, None);
        assert_eq!(q.aggregations, None);
    }

    #[test]
    fn client_op_default_constructs_with_empty_required_fields() {
        let op = ClientOp::default();
        assert_eq!(op.map_name, "");
        assert_eq!(op.key, "");
        assert_eq!(op.timeout, None);
        assert_eq!(op.write_concern, None);
    }
}
