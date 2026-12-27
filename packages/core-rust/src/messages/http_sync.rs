//! HTTP sync domain types for the POST `/sync` transport.
//!
//! These types correspond to the TypeScript Zod schemas in
//! `packages/core/src/schemas/http-sync-schemas.ts`. They are standalone
//! structs used as HTTP request/response bodies, NOT `Message` enum variants.
//! All structs use `#[serde(rename_all = "camelCase")]` to produce wire-compatible
//! `MsgPack` output via `rmp_serde::to_vec_named()`.

use serde::{Deserialize, Serialize};

use crate::hlc::Timestamp;

use super::base::{deserialize_op_origin_floors, ClientOp, OpOriginFloors};
use super::query::QueryRespPayload;
use super::sync::OpResult;

// ---------------------------------------------------------------------------
// Request types
// ---------------------------------------------------------------------------

/// HTTP sync request body sent by the client as POST `/sync`.
///
/// Maps to `HttpSyncRequestSchema` in `http-sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpSyncRequest {
    /// Client's unique identifier.
    pub client_id: String,
    /// Client's current hybrid logical clock timestamp.
    pub client_hlc: Timestamp,
    /// Optional batch of client operations to apply.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub operations: Option<Vec<ClientOp>>,
    /// Optional queries to answer once each: every item is the payload of a
    /// `QUERY_SUB` ([`super::query::QuerySubPayload`]). Left undecoded here, so
    /// that an item the server cannot read fails alone and not with the request.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub queries: Option<Vec<rmpv::Value>>,
    /// Per-origin floors the client reports (TG-SYNC-004 (e)); absent when the
    /// client sent none or a value that is not a map.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_op_origin_floors"
    )]
    pub op_origin_floors: Option<OpOriginFloors>,
}

impl Default for HttpSyncRequest {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_hlc: Timestamp {
                millis: 0,
                counter: 0,
                node_id: String::new(),
            },
            operations: None,
            queries: None,
            op_origin_floors: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Response types
// ---------------------------------------------------------------------------

/// Error entry for individual operation failures in an HTTP sync response.
///
/// Maps to `HttpSyncErrorSchema` in `http-sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpSyncError {
    /// Numeric error code.
    pub code: u32,
    /// Human-readable error message.
    pub message: String,
    /// Optional context for the error: the id of the **operation** this entry is
    /// attributed to. A query's error is never here: it stands in the query's own
    /// item of `query_results`.
    ///
    /// **Contract every HTTP caller must uphold:**
    ///
    /// - `Some` is a per-operation **permanent** verdict naming that operation:
    ///   the server refused it and retrying it cannot help. The fold attributes
    ///   nothing else to a single operation.
    /// - `None` ⇔ a batch-level error attributed to no operation. Nothing is said
    ///   about any individual operation, so no operation may be retired on it.
    ///   Two kinds arrive here and `code` (from `OperationError::wire_code`) is
    ///   what separates them: a **transient** failure, where retrying the batch is
    ///   the correct response; and a **non-attributed permanent** failure —
    ///   `UnknownService` / `WrongService` (501), or an operation carrying no id —
    ///   where retrying fails identically and the caller must correct the batch
    ///   instead.
    ///
    /// A caller retires **only ids it sent as operations in this same request**:
    /// a server before this contract also put query ids here.
    ///
    /// Reading a `None` entry as a per-operation refusal retires operations the
    /// server never refused; reading an operation-attributed entry as batch-level
    /// retries a write that will never be accepted (TG-SYNC-001).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub context: Option<String>,
}

/// Acknowledgment of received operations in an HTTP sync response.
///
/// Corresponds to the inline `z.object({ lastId, results? })` inside
/// `HttpSyncResponseSchema.ack`. Inline TS objects become named structs in Rust.
///
/// `Eq` is correct: `OpResult` contains `WriteConcern` (enum, `Eq`) and
/// `Option<String>` (`Eq`), so the transitive `Eq` derivation is sound.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpSyncAck {
    /// Identifier of the last acknowledged operation.
    pub last_id: String,
    /// Optional per-operation results.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub results: Option<Vec<OpResult>>,
}

/// HTTP sync response returned by the server for POST `/sync`.
///
/// Maps to `HttpSyncResponseSchema` in `http-sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpSyncResponse {
    /// Server's current hybrid logical clock timestamp.
    pub server_hlc: Timestamp,
    /// Optional acknowledgment of received operations.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ack: Option<HttpSyncAck>,
    /// One answer for each query that has a readable `queryId`, in the order
    /// asked: the payload a `QUERY_RESP` carries, with `error` and `code` for a
    /// query that failed (TG-LIVE-006).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub query_results: Option<Vec<QueryRespPayload>>,
    /// Optional errors for failed operations.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub errors: Option<Vec<HttpSyncError>>,
}

impl Default for HttpSyncResponse {
    fn default() -> Self {
        Self {
            server_hlc: Timestamp {
                millis: 0,
                counter: 0,
                node_id: String::new(),
            },
            ack: None,
            query_results: None,
            errors: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hlc::{LWWRecord, Timestamp};
    use crate::messages::base::OpOrigin;
    use crate::messages::query::QueryResultEntry;

    fn test_timestamp() -> Timestamp {
        Timestamp {
            millis: 1_700_000_000_000,
            counter: 1,
            node_id: "node-1".into(),
        }
    }

    // ---- HttpSyncRequest ----

    #[test]
    fn http_sync_request_roundtrip_full() {
        let req = HttpSyncRequest {
            client_id: "client-1".into(),
            client_hlc: test_timestamp(),
            operations: Some(vec![ClientOp {
                id: Some("op-1".into()),
                map_name: "users".into(),
                key: "user-1".into(),
                record: Some(Some(LWWRecord {
                    value: Some(rmpv::Value::String("Alice".into())),
                    timestamp: test_timestamp(),
                    ttl_ms: None,
                })),
                op_origin: OpOrigin::from_hex("ffffffffffffffffffffffffffffffff"),
                ..Default::default()
            }]),
            // One that decodes as a `QUERY_SUB` payload and one that does not:
            // the request carries both as they came.
            queries: Some(vec![
                rmpv::Value::Map(vec![
                    ("queryId".into(), "q-1".into()),
                    ("mapName".into(), "users".into()),
                    ("query".into(), rmpv::Value::Map(vec![])),
                ]),
                "no query".into(),
            ]),
            op_origin_floors: Some(OpOriginFloors::from_pairs(
                OpOrigin::from_hex("0123456789abcdef0123456789abcdef").map(|o| (o, 7)),
            )),
        };
        let bytes = rmp_serde::to_vec_named(&req).expect("serialize");
        let decoded: HttpSyncRequest = rmp_serde::from_slice(&bytes).expect("deserialize");
        assert_eq!(req, decoded);
    }

    #[test]
    fn http_sync_request_roundtrip_minimal() {
        let req = HttpSyncRequest {
            client_id: "client-2".into(),
            client_hlc: test_timestamp(),
            ..Default::default()
        };
        let bytes = rmp_serde::to_vec_named(&req).expect("serialize");
        let decoded: HttpSyncRequest = rmp_serde::from_slice(&bytes).expect("deserialize");
        assert_eq!(req, decoded);
    }

    // ---- HttpSyncError ----

    #[test]
    fn http_sync_error_roundtrip_with_context() {
        let err = HttpSyncError {
            code: 400,
            message: "invalid operation".into(),
            context: Some("op-42".into()),
        };
        let bytes = rmp_serde::to_vec_named(&err).expect("serialize");
        let decoded: HttpSyncError = rmp_serde::from_slice(&bytes).expect("deserialize");
        assert_eq!(err, decoded);
    }

    #[test]
    fn http_sync_error_roundtrip_no_context() {
        let err = HttpSyncError {
            code: 500,
            message: "internal error".into(),
            context: None,
        };
        let bytes = rmp_serde::to_vec_named(&err).expect("serialize");
        let decoded: HttpSyncError = rmp_serde::from_slice(&bytes).expect("deserialize");
        assert_eq!(err, decoded);
    }

    // ---- HttpSyncAck ----

    #[test]
    fn http_sync_ack_roundtrip_with_results() {
        use super::super::base::WriteConcern;

        let ack = HttpSyncAck {
            last_id: "op-99".into(),
            results: Some(vec![OpResult {
                op_id: "op-99".into(),
                success: true,
                achieved_level: WriteConcern::MEMORY,
                error: None,
            }]),
        };
        let bytes = rmp_serde::to_vec_named(&ack).expect("serialize");
        let decoded: HttpSyncAck = rmp_serde::from_slice(&bytes).expect("deserialize");
        assert_eq!(ack, decoded);
    }

    #[test]
    fn http_sync_ack_roundtrip_no_results() {
        let ack = HttpSyncAck {
            last_id: "op-50".into(),
            results: None,
        };
        let bytes = rmp_serde::to_vec_named(&ack).expect("serialize");
        let decoded: HttpSyncAck = rmp_serde::from_slice(&bytes).expect("deserialize");
        assert_eq!(ack, decoded);
    }

    // ---- HttpSyncResponse ----

    #[test]
    fn http_sync_response_roundtrip_full() {
        let resp = HttpSyncResponse {
            server_hlc: test_timestamp(),
            ack: Some(HttpSyncAck {
                last_id: "op-1".into(),
                results: None,
            }),
            query_results: Some(vec![QueryRespPayload {
                query_id: "q-1".into(),
                results: vec![QueryResultEntry {
                    key: "user-1".into(),
                    value: "Alice".into(),
                }],
                ..Default::default()
            }]),
            errors: None,
        };
        let bytes = rmp_serde::to_vec_named(&resp).expect("serialize");
        let decoded: HttpSyncResponse = rmp_serde::from_slice(&bytes).expect("deserialize");
        assert_eq!(resp, decoded);
    }

    #[test]
    fn http_sync_response_roundtrip_minimal() {
        let resp = HttpSyncResponse {
            server_hlc: test_timestamp(),
            ..Default::default()
        };
        let bytes = rmp_serde::to_vec_named(&resp).expect("serialize");
        let decoded: HttpSyncResponse = rmp_serde::from_slice(&bytes).expect("deserialize");
        assert_eq!(resp, decoded);
    }

    #[test]
    fn http_sync_response_roundtrip_with_errors() {
        let resp = HttpSyncResponse {
            server_hlc: test_timestamp(),
            errors: Some(vec![HttpSyncError {
                code: 409,
                message: "conflict".into(),
                context: Some("op-5".into()),
            }]),
            ..Default::default()
        };
        let bytes = rmp_serde::to_vec_named(&resp).expect("serialize");
        let decoded: HttpSyncResponse = rmp_serde::from_slice(&bytes).expect("deserialize");
        assert_eq!(resp, decoded);
    }
}
