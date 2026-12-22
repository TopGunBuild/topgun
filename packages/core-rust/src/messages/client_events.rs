//! Client event domain payload structs for server-to-client push messages.
//!
//! These types correspond to the TypeScript Zod schemas in
//! `packages/core/src/schemas/client-message-schemas.ts`. All structs use
//! `#[serde(rename_all = "camelCase")]` to produce wire-compatible
//! `MsgPack` output via `rmp_serde::to_vec_named()`.

use serde::{Deserialize, Serialize};

use super::base::ChangeEventType;
use crate::hlc::{serde_number, LWWRecord, ORMapRecord, Timestamp};

// ---------------------------------------------------------------------------
// Server Event
// ---------------------------------------------------------------------------

/// CRDT operation event type for server-to-client push events.
///
/// DISTINCT from `ChangeEventType` (ENTER/UPDATE/LEAVE), which tracks
/// subscription-level changes. `ServerEventType` tracks CRDT-level operations.
///
/// Maps to the inline `z.enum(...)` in `ServerEventPayloadSchema` in
/// `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[allow(non_camel_case_types)]
pub enum ServerEventType {
    /// A key was written (LWW put).
    #[default]
    PUT,
    /// A key was removed (LWW delete).
    REMOVE,
    /// An entry was added to an OR-Map.
    OR_ADD,
    /// An entry was removed from an OR-Map.
    OR_REMOVE,
}

/// Payload for `SERVER_EVENT` (payload-wrapped).
///
/// Maps to `ServerEventPayloadSchema` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerEventPayload {
    /// Map that was affected.
    pub map_name: String,

    /// The kind of CRDT operation.
    pub event_type: ServerEventType,

    /// Key that was affected.
    pub key: String,

    /// LWW record for PUT/REMOVE events, if applicable.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub record: Option<LWWRecord<rmpv::Value>>,

    /// OR-Map record for `OR_ADD`/`OR_REMOVE` events, if applicable.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub or_record: Option<ORMapRecord<rmpv::Value>>,

    /// OR-Map tag for `OR_ADD`/`OR_REMOVE` events, if applicable.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub or_tag: Option<String>,
}

/// Payload for `SERVER_BATCH_EVENT` (payload-wrapped).
///
/// Maps to `ServerBatchEventMessageSchema.payload` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerBatchEventPayload {
    /// Batch of server events.
    pub events: Vec<ServerEventPayload>,
}

// ---------------------------------------------------------------------------
// Query Update
// ---------------------------------------------------------------------------

/// Payload for `QUERY_UPDATE` (payload-wrapped).
///
/// Maps to `QueryUpdatePayloadSchema` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryUpdatePayload {
    /// Query identifier.
    pub query_id: String,

    /// Key that changed.
    pub key: String,

    /// Current value.
    pub value: rmpv::Value,

    /// Type of subscription change (ENTER/UPDATE/LEAVE).
    pub change_type: ChangeEventType,

    /// Stamp of the LWW write that produced this delta, on the deltas of the
    /// written key only (TG-LIVE-001): the value `OP_ACK.stamps` carries for
    /// that op (TG-LWW-002), an own REMOVE's included on the queries of its
    /// writer. For a replayed op it is the cover stamp `OP_ACK.replayStamps`
    /// carries, which is no record's timestamp (TG-LIVE-008). When writes of
    /// the key fold into one delta (TG-LIVE-004) it carries the highest of
    /// their stamps, so a client confirms its write once a frame's stamp is
    /// at or above its ack's stamp, not only on equality. Absent on
    /// every other delta; a frame without it decodes to `None`, so older
    /// senders stay readable, and `None` is not written, so an unstamped
    /// frame is byte-identical to one encoded before the field existed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub stamp: Option<Timestamp>,
}

// ---------------------------------------------------------------------------
// GC Prune
// ---------------------------------------------------------------------------

/// Payload for `GC_PRUNE` (payload-wrapped).
///
/// Maps to `GcPrunePayloadSchema` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GcPrunePayload {
    /// HLC timestamp threshold: prune entries older than this.
    pub older_than: Timestamp,
}

// ---------------------------------------------------------------------------
// Auth (Flat)
// ---------------------------------------------------------------------------

/// Flat fields for `AUTH_ACK` message (minus the `type` discriminant).
///
/// Maps to `AuthAckMessageSchema` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthAckData {
    /// Optional protocol version negotiated.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub protocol_version: Option<u32>,
    /// Authenticated user identifier from JWT claims.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub user_id: Option<String>,
    /// Server-issued device identity bound to this connection.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub device_id: Option<String>,
    /// Freshly minted/rotated device credential — present ONLY when a new credential
    /// was issued; absent on a plain re-bind of an already-valid presented token.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub device_token: Option<String>,
}

/// Flat fields for `DEVICE_ACK` message (minus the `type` discriminant).
///
/// The server's reply to `DEVICE_HELLO`: carries the bound `deviceId` and, when a
/// credential was freshly minted/rotated, the new opaque `deviceToken`. Orthogonal to
/// `AUTH_ACK` — a `NO_AUTH` connection stays `principal = None` while still receiving a
/// server-issued device identity here.
///
/// Maps to `DeviceAckMessageSchema` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAckData {
    /// Server-issued device identity bound to this connection.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub device_id: Option<String>,
    /// Freshly minted/rotated device credential — present ONLY when a new credential
    /// was issued; absent on a plain re-bind of an already-valid presented token.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub device_token: Option<String>,
}

/// Flat fields for `AUTH_FAIL` message (minus the `type` discriminant).
///
/// Maps to `AuthFailMessageSchema` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthFailData {
    /// Optional error description.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,

    /// Optional error code.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub code: Option<u32>,
}

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

/// Payload for `ERROR` message (payload-wrapped).
///
/// Maps to `ErrorMessageSchema.payload` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorPayload {
    /// Error code.
    pub code: u32,

    /// Error description.
    pub message: String,

    /// Optional additional details.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub details: Option<rmpv::Value>,
}

// ---------------------------------------------------------------------------
// Lock Events
// ---------------------------------------------------------------------------

/// Payload for `LOCK_GRANTED` (payload-wrapped).
///
/// Maps to `LockGrantedPayloadSchema` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockGrantedPayload {
    /// Request identifier that initiated the lock.
    pub request_id: String,

    /// Lock name.
    pub name: String,

    /// Monotonic fencing token for the granted lock.
    #[serde(deserialize_with = "serde_number::deserialize_u64")]
    pub fencing_token: u64,
}

/// Payload for `LOCK_RELEASED` (payload-wrapped).
///
/// Maps to `LockReleasedPayloadSchema` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockReleasedPayload {
    /// Request identifier.
    pub request_id: String,

    /// Lock name.
    pub name: String,

    /// Whether the lock was successfully released.
    pub success: bool,
}

// ---------------------------------------------------------------------------
// Sync Reset
// ---------------------------------------------------------------------------

/// Payload for `SYNC_RESET_REQUIRED` (payload-wrapped).
///
/// Maps to `SyncResetRequiredPayloadSchema` in `client-message-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResetRequiredPayload {
    /// Map that requires a full re-sync.
    pub map_name: String,

    /// Human-readable reason for the reset.
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::Message;

    fn payload_map(stamp: Option<rmpv::Value>) -> rmpv::Value {
        let mut fields = vec![
            (rmpv::Value::from("queryId"), rmpv::Value::from("q")),
            (rmpv::Value::from("key"), rmpv::Value::from("k")),
            (rmpv::Value::from("value"), rmpv::Value::from(7)),
            (rmpv::Value::from("changeType"), rmpv::Value::from("ENTER")),
        ];
        fields.extend(stamp.map(|stamp| (rmpv::Value::from("stamp"), stamp)));
        rmpv::Value::Map(vec![
            (rmpv::Value::from("type"), rmpv::Value::from("QUERY_UPDATE")),
            (rmpv::Value::from("payload"), rmpv::Value::Map(fields)),
        ])
    }

    fn decode(frame: &rmpv::Value) -> QueryUpdatePayload {
        let bytes = rmp_serde::to_vec_named(frame).expect("encodes");
        match rmp_serde::from_slice(&bytes).expect("decodes") {
            Message::QueryUpdate { payload } => payload,
            other => panic!("not a QUERY_UPDATE: {other:?}"),
        }
    }

    /// A frame of a sender that writes no `stamp` decodes, to no stamp.
    #[test]
    fn a_query_update_without_a_stamp_decodes_to_none() {
        let payload = decode(&payload_map(None));
        assert_eq!(payload.stamp, None);
        assert_eq!(payload.key, "k");
        assert_eq!(payload.change_type, ChangeEventType::ENTER);
    }

    /// A stamped frame decodes to its stamp and round-trips; an unstamped
    /// one is written without the field.
    #[test]
    fn a_stamped_query_update_round_trips() {
        let stamp = Timestamp {
            millis: 1_700_000_000_000,
            counter: 3,
            node_id: "node-a".to_string(),
        };
        let wire_stamp = rmpv::Value::Map(vec![
            (rmpv::Value::from("millis"), rmpv::Value::from(stamp.millis)),
            (
                rmpv::Value::from("counter"),
                rmpv::Value::from(stamp.counter),
            ),
            (rmpv::Value::from("nodeId"), rmpv::Value::from("node-a")),
        ]);
        let payload = decode(&payload_map(Some(wire_stamp)));
        assert_eq!(payload.stamp.as_ref(), Some(&stamp));

        let message = Message::QueryUpdate {
            payload: payload.clone(),
        };
        let bytes = rmp_serde::to_vec_named(&message).expect("encodes");
        let back: Message = rmp_serde::from_slice(&bytes).expect("decodes");
        assert_eq!(back, message);

        let unstamped = Message::QueryUpdate {
            payload: QueryUpdatePayload {
                stamp: None,
                ..payload
            },
        };
        let bytes = rmp_serde::to_vec_named(&unstamped).expect("encodes");
        let value = rmpv::decode::read_value(&mut bytes.as_slice()).expect("decodes");
        assert_eq!(value, payload_map(None), "no stamp field is written");
    }
}
