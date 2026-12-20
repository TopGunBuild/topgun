//! Query domain message types for subscription lifecycle and responses.
//!
//! These types correspond to the TypeScript Zod schemas in
//! `packages/core/src/schemas/query-schemas.ts`. All structs use
//! `#[serde(rename_all = "camelCase")]` to produce wire-compatible
//! `MsgPack` output via `rmp_serde::to_vec_named()`.

use serde::{Deserialize, Serialize};

use super::base::Query;
use crate::hlc::{serde_number, Timestamp};

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

/// Status of a query cursor.
///
/// Maps to `CursorStatusSchema` in `query-schemas.ts`.
/// Lowercase variant names match the TS enum values exactly.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CursorStatus {
    /// Cursor is valid and can be used for pagination.
    Valid,
    /// Cursor has expired and must be re-created.
    Expired,
    /// Cursor is invalid (e.g., malformed).
    Invalid,
    /// No cursor available.
    None,
}

// ---------------------------------------------------------------------------
// Query subscription messages
// ---------------------------------------------------------------------------

/// Payload for a query subscription request.
///
/// Maps to the `payload` of `QuerySubMessageSchema` in `query-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuerySubPayload {
    /// Unique identifier for this subscription.
    pub query_id: String,
    /// Name of the map to query.
    pub map_name: String,
    /// The query parameters (filter, sort, pagination).
    pub query: Query,
    /// Optional list of field names to include in each result (projection).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub fields: Option<Vec<String>>,
    /// `true` for a one-shot query: the server answers the snapshot and registers
    /// no live subscription. Absent means live, which every earlier client sends,
    /// so `false` is omitted and existing `QUERY_SUB` bytes stay unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snapshot_only: bool,
}

/// Query subscription request message.
///
/// Maps to `QuerySubMessageSchema` in `query-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuerySubMessage {
    /// The subscription payload.
    pub payload: QuerySubPayload,
}

/// Payload for a query unsubscription request.
///
/// Maps to the `payload` of `QueryUnsubMessageSchema` in `query-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryUnsubPayload {
    /// Unique identifier of the subscription to cancel.
    pub query_id: String,
}

/// Query unsubscription request message.
///
/// Maps to `QueryUnsubMessageSchema` in `query-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryUnsubMessage {
    /// The unsubscription payload.
    pub payload: QueryUnsubPayload,
}

// ---------------------------------------------------------------------------
// Query response messages
// ---------------------------------------------------------------------------

/// A single key-value entry in a query response result set.
///
/// Inline type in `QueryRespPayloadSchema` results array.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResultEntry {
    /// The key of the matching record.
    pub key: String,
    /// The record value (dynamic type).
    pub value: rmpv::Value,
}

/// Payload for a query response message.
///
/// Maps to `QueryRespPayloadSchema` in `query-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryRespPayload {
    /// Identifier of the subscription this response is for.
    pub query_id: String,
    /// The matching records.
    pub results: Vec<QueryResultEntry>,
    /// Optional cursor for fetching the next page.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_cursor: Option<String>,
    /// Optional flag indicating whether more results are available.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub has_more: Option<bool>,
    /// Optional status of the cursor.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub cursor_status: Option<CursorStatus>,
    /// Optional Merkle root hash for delta sync reconnect.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub merkle_root_hash: Option<u32>,
    /// Human-readable error message when the query could not be fulfilled; `None` on success.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    /// Machine-distinguishable error class when `error` is set; `None` on success.
    ///
    /// Allows clients to distinguish bounded-sort refusal (`"QUERY_UNBOUNDED_SORT"`) from
    /// snapshot overflow (`"QUERY_SNAPSHOT_OVERFLOW"`) without string-matching the
    /// human-readable message.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub code: Option<String>,
    /// Snapshot watermark of a successful live snapshot: a stamp minted from
    /// the node clock before the snapshot's lane fence, so the snapshot
    /// contains every write whose server-minted stamp is below it
    /// (TG-LIVE-008). Absent on one-shot answers and on every answer that sets
    /// `code`; `None` is not written, so a frame without it is byte-identical
    /// to one encoded before the field existed, and a frame of an older sender
    /// decodes to `None`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub watermark: Option<Timestamp>,
    /// The connection's own writes the snapshot captured while it was being
    /// built, one entry per key with the highest own stamp captured, sorted by
    /// key (TG-LIVE-008). Absent when there is none; not written when `None`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub own_stamps: Option<Vec<KeyStamp>>,
}

/// The highest own write stamp a live snapshot captured for one key.
///
/// Flat like `OpStamp`, keyed by the record key instead of the op id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyStamp {
    /// The record key the own write wrote.
    pub key: String,
    /// Physical milliseconds of the stamp.
    #[serde(deserialize_with = "serde_number::deserialize_u64")]
    pub millis: u64,
    /// Logical counter of the stamp.
    #[serde(deserialize_with = "serde_number::deserialize_u32")]
    pub counter: u32,
    /// Node that minted the stamp.
    pub node_id: String,
}

impl KeyStamp {
    /// The entry for `key` stamped `ts`.
    #[must_use]
    pub fn new(key: String, ts: Timestamp) -> Self {
        Self {
            key,
            millis: ts.millis,
            counter: ts.counter,
            node_id: ts.node_id,
        }
    }
}

/// Query response message containing matching records.
///
/// Maps to `QueryRespMessageSchema` in `query-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryRespMessage {
    /// The query response payload.
    pub payload: QueryRespPayload,
}

// ---------------------------------------------------------------------------
// Query sync init messages (Merkle delta reconnect)
// ---------------------------------------------------------------------------

/// Payload for a query Merkle delta sync reconnect request.
///
/// Maps to `QuerySyncInitPayloadSchema` in `query-schemas.ts`.
/// Sent by the client when reconnecting to resume from a known Merkle root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuerySyncInitPayload {
    /// The query subscription identifier to resume.
    pub query_id: String,
    /// The client's current Merkle root hash.
    pub root_hash: u32,
}

/// Query Merkle delta sync init message.
///
/// Maps to `QuerySyncInitMessageSchema` in `query-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuerySyncInitMessage {
    /// The sync init payload.
    pub payload: QuerySyncInitPayload,
}

// ---------------------------------------------------------------------------
// SQL query messages
// ---------------------------------------------------------------------------

/// Payload for a SQL query request from client to server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlQueryPayload {
    /// SQL query string to execute.
    pub sql: String,
    /// Unique identifier for correlating request/response.
    pub query_id: String,
}

/// Payload for a SQL query response from server to client.
///
/// Results are serialized as rows of `rmpv::Value` (not Arrow IPC)
/// for cross-language client compatibility.
/// On error, `rows` and `columns` are empty and `error` contains a description.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlQueryRespPayload {
    /// Identifier correlating to the request.
    pub query_id: String,
    /// Column names in result order.
    pub columns: Vec<String>,
    /// Row data: each inner Vec corresponds to one row, values ordered by `columns`.
    pub rows: Vec<Vec<rmpv::Value>>,
    /// Error message if the query failed; `None` on success.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
    /// Machine-distinguishable error class when `error` is set; `None` on success.
    ///
    /// Lets a client tell apart, e.g., a disabled server feature
    /// (`"FEATURE_DISABLED"`) from a query/execution failure (no code) without
    /// string-matching the human-readable `error` message.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub code: Option<String>,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::messages::base::{PredicateNode, PredicateOp, SortDirection, SortField};

    /// Helper: round-trip a value through named `MsgPack` serialization.
    fn roundtrip_named<T>(val: &T) -> T
    where
        T: Serialize + serde::de::DeserializeOwned + std::fmt::Debug,
    {
        let bytes = rmp_serde::to_vec_named(val).expect("serialize");
        rmp_serde::from_slice(&bytes).expect("deserialize")
    }

    #[test]
    fn cursor_status_roundtrip() {
        let variants = vec![
            CursorStatus::Valid,
            CursorStatus::Expired,
            CursorStatus::Invalid,
            CursorStatus::None,
        ];
        for v in &variants {
            assert_eq!(&roundtrip_named(v), v);
        }
    }

    #[test]
    fn cursor_status_serializes_lowercase() {
        let bytes = rmp_serde::to_vec_named(&CursorStatus::Valid).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "valid");

        let bytes = rmp_serde::to_vec_named(&CursorStatus::Expired).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "expired");

        let bytes = rmp_serde::to_vec_named(&CursorStatus::None).unwrap();
        let s: String = rmp_serde::from_slice(&bytes).unwrap();
        assert_eq!(s, "none");
    }

    #[test]
    fn query_sub_message_roundtrip() {
        let mut where_clause = HashMap::new();
        where_clause.insert("status".to_string(), rmpv::Value::String("active".into()));

        let msg = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "q-1".to_string(),
                map_name: "users".to_string(),
                query: Query {
                    r#where: Some(where_clause),
                    predicate: Some(PredicateNode {
                        op: PredicateOp::Gt,
                        attribute: Some("age".to_string()),
                        value: Some(rmpv::Value::Integer(18.into())),
                        ..Default::default()
                    }),
                    sort: Some(vec![SortField {
                        field: "name".to_string(),
                        direction: SortDirection::Asc,
                    }]),
                    limit: Some(100),
                    cursor: None,
                    group_by: None,
                    aggregations: None,
                },
                fields: None,
                snapshot_only: false,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn query_unsub_message_roundtrip() {
        let msg = QueryUnsubMessage {
            payload: QueryUnsubPayload {
                query_id: "q-1".to_string(),
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn query_resp_message_full_roundtrip() {
        let msg = QueryRespMessage {
            payload: QueryRespPayload {
                query_id: "q-1".to_string(),
                results: vec![
                    QueryResultEntry {
                        key: "user-1".to_string(),
                        value: rmpv::Value::Map(vec![(
                            rmpv::Value::String("name".into()),
                            rmpv::Value::String("Alice".into()),
                        )]),
                    },
                    QueryResultEntry {
                        key: "user-2".to_string(),
                        value: rmpv::Value::Map(vec![(
                            rmpv::Value::String("name".into()),
                            rmpv::Value::String("Bob".into()),
                        )]),
                    },
                ],
                next_cursor: Some("cursor-abc".to_string()),
                has_more: Some(true),
                cursor_status: Some(CursorStatus::Valid),
                merkle_root_hash: None,
                ..Default::default()
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn query_resp_message_minimal_roundtrip() {
        let msg = QueryRespMessage {
            payload: QueryRespPayload {
                query_id: "q-2".to_string(),
                results: vec![],
                next_cursor: None,
                has_more: None,
                cursor_status: None,
                merkle_root_hash: None,
                ..Default::default()
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    /// A snapshot's watermark and own stamps round-trip under their
    /// camelCase names, each own stamp as a flat `{key, millis, counter,
    /// nodeId}` map.
    #[test]
    fn query_resp_with_watermark_and_own_stamps_roundtrip() {
        let stamp = |millis, counter| Timestamp {
            millis,
            counter,
            node_id: "node-1".to_string(),
        };
        let msg = QueryRespMessage {
            payload: QueryRespPayload {
                query_id: "q-3".to_string(),
                watermark: Some(stamp(1_700_000_000_000, 7)),
                own_stamps: Some(vec![KeyStamp::new(
                    "k".to_string(),
                    stamp(1_700_000_000_001, 0),
                )]),
                ..Default::default()
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);

        let bytes = rmp_serde::to_vec_named(&msg.payload).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let field = |name: &str| {
            val.as_map()
                .expect("payload is a map")
                .iter()
                .find(|(k, _)| k.as_str() == Some(name))
                .map(|(_, v)| v.clone())
        };
        assert!(field("watermark").is_some());
        let own = field("ownStamps").expect("ownStamps is written");
        let entry = own.as_array().expect("an array")[0]
            .as_map()
            .expect("a map")
            .iter()
            .filter_map(|(k, _)| k.as_str())
            .collect::<Vec<_>>();
        assert_eq!(entry, ["key", "millis", "counter", "nodeId"]);
    }

    // ---- Optional field omission (byte inspection) ----

    #[test]
    fn query_resp_optional_fields_omitted_when_none() {
        let msg = QueryRespMessage {
            payload: QueryRespPayload {
                query_id: "q-1".to_string(),
                results: vec![],
                next_cursor: None,
                has_more: None,
                cursor_status: None,
                merkle_root_hash: None,
                ..Default::default()
            },
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");

        let payload = map
            .iter()
            .find(|(k, _)| k.as_str() == Some("payload"))
            .map(|(_, v)| v)
            .expect("should have payload");
        let payload_map = payload.as_map().expect("payload should be a map");

        let has_next_cursor = payload_map
            .iter()
            .any(|(k, _)| k.as_str() == Some("nextCursor"));
        assert!(!has_next_cursor, "nextCursor should be omitted when None");

        let has_has_more = payload_map
            .iter()
            .any(|(k, _)| k.as_str() == Some("hasMore"));
        assert!(!has_has_more, "hasMore should be omitted when None");

        let has_cursor_status = payload_map
            .iter()
            .any(|(k, _)| k.as_str() == Some("cursorStatus"));
        assert!(
            !has_cursor_status,
            "cursorStatus should be omitted when None"
        );
    }

    // ---- camelCase verification ----

    #[test]
    fn query_sub_camel_case_field_names() {
        let msg = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "q-1".to_string(),
                map_name: "test".to_string(),
                query: Query {
                    r#where: None,
                    predicate: None,
                    sort: None,
                    limit: None,
                    cursor: None,
                    group_by: None,
                    aggregations: None,
                },
                fields: None,
                snapshot_only: false,
            },
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");

        let payload = map
            .iter()
            .find(|(k, _)| k.as_str() == Some("payload"))
            .map(|(_, v)| v)
            .expect("should have payload");
        let payload_map = payload.as_map().expect("payload should be a map");

        let keys: Vec<&str> = payload_map.iter().filter_map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"queryId"), "expected camelCase 'queryId'");
        assert!(keys.contains(&"mapName"), "expected camelCase 'mapName'");
    }

    // ---- Default derive tests ----

    #[test]
    fn query_resp_payload_default_constructs() {
        let p = QueryRespPayload::default();
        assert_eq!(p.query_id, "");
        assert!(p.results.is_empty());
        assert_eq!(p.next_cursor, None);
        assert_eq!(p.has_more, None);
        assert_eq!(p.cursor_status, None);
        assert_eq!(p.merkle_root_hash, None);
    }

    /// A `QUERY_RESP` without a watermark or own stamps encodes byte for byte
    /// as before the fields existed — a live snapshot with its optional fields
    /// and a coded overflow, against frames encoded by the release before them
    /// — and those frames decode with both fields `None`.
    #[test]
    fn query_resp_without_the_new_fields_is_byte_identical_to_the_older_encoding() {
        use crate::messages::Message;

        let hex = |s: &str| -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
                .collect()
        };
        let snapshot = Message::QueryResp(QueryRespMessage {
            payload: QueryRespPayload {
                query_id: "q-1".to_string(),
                results: vec![QueryResultEntry {
                    key: "k".to_string(),
                    value: rmpv::Value::Map(vec![(rmpv::Value::from("v"), rmpv::Value::from(1))]),
                }],
                next_cursor: Some("c".to_string()),
                has_more: Some(true),
                merkle_root_hash: Some(7),
                ..Default::default()
            },
        });
        let coded = Message::QueryResp(QueryRespMessage {
            payload: QueryRespPayload {
                query_id: "q-2".to_string(),
                error: Some("overflow".to_string()),
                code: Some("QUERY_SNAPSHOT_OVERFLOW".to_string()),
                ..Default::default()
            },
        });
        let older = [
            "82a474797065aa51554552595f52455350a77061796c6f616485a771756572794964a3712d31a772\
             6573756c74739182a36b6579a16ba576616c756581a17601aa6e657874437572736f72a163a76861\
             734d6f7265c3ae6d65726b6c65526f6f744861736807",
            "82a474797065aa51554552595f52455350a77061796c6f616484a771756572794964a3712d32a772\
             6573756c747390a56572726f72a86f766572666c6f77a4636f6465b751554552595f534e41505348\
             4f545f4f564552464c4f57",
        ];
        for (msg, older) in [snapshot, coded].into_iter().zip(older) {
            let older = hex(older);
            assert_eq!(rmp_serde::to_vec_named(&msg).expect("serialize"), older);
            let decoded: Message = rmp_serde::from_slice(&older).expect("deserialize");
            let Message::QueryResp(resp) = &decoded else {
                panic!("a QUERY_RESP: {decoded:?}");
            };
            assert_eq!(resp.payload.watermark, None);
            assert_eq!(resp.payload.own_stamps, None);
            assert_eq!(decoded, msg);
        }
    }

    /// The default payload carries no watermark and no own stamps: the
    /// WebSocket handler builds the leading empty frame of a shed live
    /// subscribe from it, and that frame covers no write (TG-LIVE-008).
    #[test]
    fn query_resp_payload_default_has_no_watermark_and_no_own_stamps() {
        let p = QueryRespPayload::default();
        assert_eq!(p.watermark, None);
        assert_eq!(p.own_stamps, None);
    }

    // ---- QuerySubPayload fields extension tests ----

    #[test]
    fn query_sub_with_fields_roundtrip() {
        let msg = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "q-fields".to_string(),
                map_name: "users".to_string(),
                query: Query {
                    r#where: None,
                    predicate: None,
                    sort: None,
                    limit: None,
                    cursor: None,
                    group_by: None,
                    aggregations: None,
                },
                fields: Some(vec!["name".to_string(), "email".to_string()]),
                snapshot_only: false,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn query_sub_snapshot_only_wire_key() {
        // The payload's wire value of `snapshotOnly`, `None` when the key is absent.
        fn wire_flag(payload: &QuerySubPayload) -> Option<rmpv::Value> {
            let bytes = rmp_serde::to_vec_named(payload).expect("serialize");
            let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("decode");
            val.as_map()
                .expect("map")
                .iter()
                .find(|(k, _)| k.as_str() == Some("snapshotOnly"))
                .map(|(_, v)| v.clone())
        }

        // `Default` is derived, so a payload can be built from it; absent means live.
        let live = QuerySubPayload {
            query_id: "q-live".to_string(),
            map_name: "users".to_string(),
            ..QuerySubPayload::default()
        };
        assert_eq!(
            wire_flag(&live),
            None,
            "false must be omitted from the wire"
        );
        assert!(!roundtrip_named(&live).snapshot_only);

        let one_shot = QuerySubPayload {
            snapshot_only: true,
            ..live
        };
        assert_eq!(wire_flag(&one_shot), Some(rmpv::Value::Boolean(true)));
        assert!(roundtrip_named(&one_shot).snapshot_only);
    }

    #[test]
    fn query_sub_fields_omitted_when_none() {
        let msg = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "q-no-fields".to_string(),
                map_name: "users".to_string(),
                query: Query {
                    r#where: None,
                    predicate: None,
                    sort: None,
                    limit: None,
                    cursor: None,
                    group_by: None,
                    aggregations: None,
                },
                fields: None,
                snapshot_only: false,
            },
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");
        let payload = map
            .iter()
            .find(|(k, _)| k.as_str() == Some("payload"))
            .map(|(_, v)| v)
            .expect("should have payload");
        let payload_map = payload.as_map().expect("payload should be a map");
        let has_fields = payload_map
            .iter()
            .any(|(k, _)| k.as_str() == Some("fields"));
        assert!(!has_fields, "fields should be omitted when None");
    }

    #[test]
    fn query_resp_with_merkle_root_hash_roundtrip() {
        let msg = QueryRespMessage {
            payload: QueryRespPayload {
                query_id: "q-merkle".to_string(),
                results: vec![],
                next_cursor: None,
                has_more: None,
                cursor_status: None,
                merkle_root_hash: Some(12345),
                ..Default::default()
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn query_resp_merkle_root_hash_omitted_when_none() {
        let msg = QueryRespMessage {
            payload: QueryRespPayload {
                query_id: "q-no-merkle".to_string(),
                results: vec![],
                next_cursor: None,
                has_more: None,
                cursor_status: None,
                merkle_root_hash: None,
                ..Default::default()
            },
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");
        let payload = map
            .iter()
            .find(|(k, _)| k.as_str() == Some("payload"))
            .map(|(_, v)| v)
            .expect("should have payload");
        let payload_map = payload.as_map().expect("payload should be a map");
        let has_merkle = payload_map
            .iter()
            .any(|(k, _)| k.as_str() == Some("merkleRootHash"));
        assert!(!has_merkle, "merkleRootHash should be omitted when None");
    }

    #[test]
    fn query_sync_init_roundtrip() {
        let msg = QuerySyncInitMessage {
            payload: QuerySyncInitPayload {
                query_id: "q-sync".to_string(),
                root_hash: 98765,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn query_sync_init_camel_case() {
        let msg = QuerySyncInitMessage {
            payload: QuerySyncInitPayload {
                query_id: "q-cc".to_string(),
                root_hash: 42,
            },
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");
        let payload = map
            .iter()
            .find(|(k, _)| k.as_str() == Some("payload"))
            .map(|(_, v)| v)
            .expect("should have payload");
        let payload_map = payload.as_map().expect("payload should be a map");
        let keys: Vec<&str> = payload_map.iter().filter_map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"queryId"), "expected camelCase 'queryId'");
        assert!(keys.contains(&"rootHash"), "expected camelCase 'rootHash'");
    }

    // ---- SQL query message tests ----

    #[test]
    fn sql_query_payload_roundtrip() {
        let payload = SqlQueryPayload {
            sql: "SELECT * FROM users WHERE age > 18".to_string(),
            query_id: "sq-1".to_string(),
        };
        assert_eq!(roundtrip_named(&payload), payload);
    }

    #[test]
    fn sql_query_payload_camel_case() {
        let payload = SqlQueryPayload {
            sql: "SELECT 1".to_string(),
            query_id: "sq-2".to_string(),
        };
        let bytes = rmp_serde::to_vec_named(&payload).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");
        let keys: Vec<&str> = map.iter().filter_map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"sql"), "expected 'sql' key");
        assert!(keys.contains(&"queryId"), "expected camelCase 'queryId'");
    }

    #[test]
    fn sql_query_resp_payload_success_roundtrip() {
        let payload = SqlQueryRespPayload {
            query_id: "sq-1".to_string(),
            columns: vec!["name".to_string(), "age".to_string()],
            rows: vec![
                vec![
                    rmpv::Value::String("Alice".into()),
                    rmpv::Value::Integer(30.into()),
                ],
                vec![
                    rmpv::Value::String("Bob".into()),
                    rmpv::Value::Integer(25.into()),
                ],
            ],
            error: None,
            code: None,
        };
        assert_eq!(roundtrip_named(&payload), payload);
    }

    #[test]
    fn sql_query_resp_payload_error_roundtrip() {
        let payload = SqlQueryRespPayload {
            query_id: "sq-err".to_string(),
            columns: vec![],
            rows: vec![],
            error: Some("syntax error near 'SELCT'".to_string()),
            code: None,
        };
        assert_eq!(roundtrip_named(&payload), payload);
    }

    #[test]
    fn sql_query_resp_payload_code_roundtrip() {
        let payload = SqlQueryRespPayload {
            query_id: "sq-disabled".to_string(),
            columns: vec![],
            rows: vec![],
            error: Some("SQL is not available on this server".to_string()),
            code: Some("FEATURE_DISABLED".to_string()),
        };
        assert_eq!(roundtrip_named(&payload), payload);
    }

    #[test]
    fn sql_query_resp_error_field_omitted_when_none() {
        let payload = SqlQueryRespPayload {
            query_id: "sq-ok".to_string(),
            columns: vec!["id".to_string()],
            rows: vec![vec![rmpv::Value::Integer(1.into())]],
            error: None,
            code: None,
        };
        let bytes = rmp_serde::to_vec_named(&payload).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");
        let has_error = map.iter().any(|(k, _)| k.as_str() == Some("error"));
        assert!(!has_error, "error field should be omitted when None");
        let has_code = map.iter().any(|(k, _)| k.as_str() == Some("code"));
        assert!(!has_code, "code field should be omitted when None");
    }

    #[test]
    fn sql_query_resp_payload_camel_case() {
        let payload = SqlQueryRespPayload {
            query_id: "sq-cc".to_string(),
            columns: vec![],
            rows: vec![],
            error: None,
            code: None,
        };
        let bytes = rmp_serde::to_vec_named(&payload).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");
        let keys: Vec<&str> = map.iter().filter_map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"queryId"), "expected camelCase 'queryId'");
        assert!(keys.contains(&"columns"), "expected 'columns' key");
        assert!(keys.contains(&"rows"), "expected 'rows' key");
    }
}
