//! Sync domain message types for LWW and `ORMap` synchronization.
//!
//! These types correspond to the TypeScript Zod schemas in
//! `packages/core/src/schemas/sync-schemas.ts`. All structs use
//! `#[serde(rename_all = "camelCase")]` to produce wire-compatible
//! `MsgPack` output via `rmp_serde::to_vec_named()`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::hlc::{serde_number, LWWRecord, ORMapRecord, Timestamp};

use super::base::{deserialize_op_origin_floors, ClientOp, OpOriginFloors, WriteConcern};

// ---------------------------------------------------------------------------
// Client operation messages
// ---------------------------------------------------------------------------

/// A single client operation wrapped in a typed message envelope.
///
/// Maps to `ClientOpMessageSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientOpMessage {
    /// The wrapped client operation.
    pub payload: ClientOp,
}

/// Payload for a batch of client operations.
///
/// Maps to the `payload` of `OpBatchMessageSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpBatchPayload {
    /// The batch of operations to apply.
    pub ops: Vec<ClientOp>,
    /// Optional write concern level for the entire batch.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub write_concern: Option<WriteConcern>,
    /// Optional timeout in milliseconds.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "serde_number::deserialize_option_u64"
    )]
    pub timeout: Option<u64>,
    /// Per-origin floors the client reports (TG-SYNC-004 (e)), sent in a batch
    /// with no ops; absent when the client sent none or a value that is not a map.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_op_origin_floors"
    )]
    pub op_origin_floors: Option<OpOriginFloors>,
}

/// A batch of client operations wrapped in a typed message envelope.
///
/// Maps to `OpBatchMessageSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpBatchMessage {
    /// The batch payload containing operations.
    pub payload: OpBatchPayload,
}

// ---------------------------------------------------------------------------
// LWW sync messages
// ---------------------------------------------------------------------------

/// Initiates LWW map synchronization.
///
/// Maps to `SyncInitMessageSchema` in `sync-schemas.ts`.
/// FLAT message -- fields are directly on the message, no payload wrapper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncInitMessage {
    /// Name of the map to synchronize.
    pub map_name: String,
    /// Optional timestamp of last successful sync for delta optimization.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "serde_number::deserialize_option_u64"
    )]
    pub last_sync_timestamp: Option<u64>,
}

/// Client → server confirmed-apply ACK.
///
/// A cumulative-monotonic cursor: `cursor` is the highest server epoch the client
/// has confirmed it has **received AND durably applied** (inclusive — "applied ≤
/// cursor"). It feeds the server's per-device causal frontier, whose fleet-wide
/// minimum licenses tombstone pruning.
///
/// The message carries **NO identity field** by design: the server derives the
/// authenticated `(principal, deviceId)` replica identity from the connection
/// state, never from the wire, so a client cannot advance another client's cursor
/// (nor even name which cursor its ACK advances). This is the load-bearing
/// spoofing-CLEAN property — there is simply no identity on the wire to forge.
///
/// FLAT message — `cursor` is directly on the message, no payload wrapper. Maps to
/// `ClientApplyAckMessageSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientApplyAckMessage {
    /// Highest server epoch the client has confirmed received-and-durably-applied
    /// (inclusive). An unsigned integer decoded via the `serde_number` integer
    /// helper so a TS `msgpackr` whole-number decodes directly as a `u64` (never
    /// coerced through `f64`).
    #[serde(deserialize_with = "serde_number::deserialize_u64")]
    pub cursor: u64,
}

/// Payload for sync root hash response.
///
/// Maps to the `payload` of `SyncRespRootMessageSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRespRootPayload {
    /// Name of the map being synchronized.
    pub map_name: String,
    /// Root hash of the merkle tree.
    pub root_hash: u32,
    /// Server timestamp at time of response.
    pub timestamp: Timestamp,
}

/// Sync response containing the root hash of the merkle tree.
///
/// Maps to `SyncRespRootMessageSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRespRootMessage {
    /// The root hash payload.
    pub payload: SyncRespRootPayload,
}

/// Payload for sync bucket hashes response.
///
/// Maps to the `payload` of `SyncRespBucketsMessageSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRespBucketsPayload {
    /// Name of the map being synchronized.
    pub map_name: String,
    /// Merkle tree path to this bucket level.
    pub path: String,
    /// Map of bucket index to bucket hash.
    pub buckets: HashMap<String, u32>,
}

/// Sync response containing bucket hashes at a specific tree level.
///
/// Maps to `SyncRespBucketsMessageSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRespBucketsMessage {
    /// The bucket hashes payload.
    pub payload: SyncRespBucketsPayload,
}

/// A single key-record pair in a sync leaf response.
///
/// Inline type in `SyncRespLeafMessageSchema` records array.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncLeafRecord {
    /// The key for this record.
    pub key: String,
    /// The LWW record value.
    pub record: LWWRecord<rmpv::Value>,
}

/// Payload for sync leaf records response.
///
/// Maps to the `payload` of `SyncRespLeafMessageSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRespLeafPayload {
    /// Name of the map being synchronized.
    pub map_name: String,
    /// Merkle tree path to this leaf bucket.
    pub path: String,
    /// The leaf records for this bucket.
    pub records: Vec<SyncLeafRecord>,
}

/// Sync response containing leaf-level records.
///
/// Maps to `SyncRespLeafMessageSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncRespLeafMessage {
    /// The leaf records payload.
    pub payload: SyncRespLeafPayload,
}

/// Payload for merkle bucket request.
///
/// Maps to the `payload` of `MerkleReqBucketMessageSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MerkleReqBucketPayload {
    /// Name of the map to query.
    pub map_name: String,
    /// Merkle tree path to the requested bucket.
    pub path: String,
}

/// Request for merkle bucket hashes at a specific path.
///
/// Maps to `MerkleReqBucketMessageSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MerkleReqBucketMessage {
    /// The bucket request payload.
    pub payload: MerkleReqBucketPayload,
}

// ---------------------------------------------------------------------------
// ORMap shared types
// ---------------------------------------------------------------------------

/// A single entry in an `ORMap` sync message containing records and tombstones.
///
/// Maps to `ORMapEntrySchema` in `sync-schemas.ts`.
/// Used across `ORMap` leaf responses, diff responses, and push diffs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapEntry {
    /// The key for this entry.
    pub key: String,
    /// Active records for this key.
    pub records: Vec<ORMapRecord<rmpv::Value>>,
    /// Tombstone tags identifying removed records.
    pub tombstones: Vec<String>,
}

// ---------------------------------------------------------------------------
// ORMap sync messages
// ---------------------------------------------------------------------------

/// Initiates `ORMap` synchronization.
///
/// Maps to `ORMapSyncInitSchema` in `sync-schemas.ts`.
/// FLAT message -- fields are directly on the message, no payload wrapper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapSyncInit {
    /// Name of the `ORMap` to synchronize.
    pub map_name: String,
    /// Root hash of the client's merkle tree.
    pub root_hash: u32,
    /// Map of bucket index to bucket hash for delta detection.
    pub bucket_hashes: HashMap<String, u32>,
    /// Optional timestamp of last successful sync for delta optimization.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "serde_number::deserialize_option_u64"
    )]
    pub last_sync_timestamp: Option<u64>,
    /// The client's locally-persisted confirmed-apply cursor (highest epoch it has
    /// durably applied), reported at sync-init so the server can detect a REGRESSED
    /// replica (a backup-restore clone whose claim is BELOW its server-stored
    /// cursor) and route it through the authoritative full-snapshot REPLACE resync.
    /// Additive, client → server only; `None`/omitted from a client that has never
    /// confirmed an epoch. An unsigned integer decoded via the `serde_number`
    /// helper so a TS `msgpackr` whole-number decodes directly as a `u64`.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "serde_number::deserialize_option_u64"
    )]
    pub claimed_epoch: Option<u64>,
}

/// Payload for `ORMap` sync root hash response.
///
/// Maps to the `payload` of `ORMapSyncRespRootSchema` in `sync-schemas.ts`.
/// Same shape as `SyncRespRootPayload`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapSyncRespRootPayload {
    /// Name of the `ORMap` being synchronized.
    pub map_name: String,
    /// Root hash of the merkle tree.
    pub root_hash: u32,
    /// Server timestamp at time of response.
    pub timestamp: Timestamp,
    /// The server's current max stamped tombstone epoch covered by this response
    /// (the "covering epoch"). Additive, server → client only: the client ACKs
    /// this via `ClientApplyAckMessage.cursor` after durably applying the sync
    /// data — INCLUDING on an empty diff (root hash already matches), so an
    /// up-to-date client still advances its cursor instead of pinning the
    /// low-water-mark forever. `None`/omitted when the server has stamped no
    /// tombstone yet (nothing to confirm). An unsigned integer decoded via the
    /// `serde_number` helper so a TS `msgpackr` whole-number decodes directly as
    /// a `u64`.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "serde_number::deserialize_option_u64"
    )]
    pub covering_epoch: Option<u64>,
    /// When `true`, this root response directs the client to perform an
    /// authoritative full-snapshot REPLACE resync: DISCARD its local OR-Map state
    /// for this map and adopt the server snapshot (NOT an additive CRDT merge). Set
    /// only for a FORGOTTEN / unknown / REGRESSED client — after tombstone pruning
    /// the server retains no per-tag→epoch knowledge, so an additive merge with a
    /// stale replica could not distinguish a genuine add from a resurrected pruned
    /// tag. Additive, server → client only, omitted (defaults `false`) for the
    /// normal incremental-sync path. See the client REPLACE + pending-oplog
    /// discard-preceding logic keyed off this flag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub full_resync: bool,
}

/// `ORMap` sync response containing the root hash.
///
/// Maps to `ORMapSyncRespRootSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapSyncRespRoot {
    /// The root hash payload.
    pub payload: ORMapSyncRespRootPayload,
}

/// Payload for `ORMap` sync bucket hashes response.
///
/// Maps to the `payload` of `ORMapSyncRespBucketsSchema` in `sync-schemas.ts`.
/// Same shape as `SyncRespBucketsPayload`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapSyncRespBucketsPayload {
    /// Name of the `ORMap` being synchronized.
    pub map_name: String,
    /// Merkle tree path to this bucket level.
    pub path: String,
    /// Map of bucket index to bucket hash.
    pub buckets: HashMap<String, u32>,
}

/// `ORMap` sync response containing bucket hashes.
///
/// Maps to `ORMapSyncRespBucketsSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapSyncRespBuckets {
    /// The bucket hashes payload.
    pub payload: ORMapSyncRespBucketsPayload,
}

/// Payload for `ORMap` merkle bucket request.
///
/// Maps to the `payload` of `ORMapMerkleReqBucketSchema` in `sync-schemas.ts`.
/// Same shape as `MerkleReqBucketPayload`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapMerkleReqBucketPayload {
    /// Name of the `ORMap` to query.
    pub map_name: String,
    /// Merkle tree path to the requested bucket.
    pub path: String,
}

/// `ORMap` merkle bucket request.
///
/// Maps to `ORMapMerkleReqBucketSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapMerkleReqBucket {
    /// The bucket request payload.
    pub payload: ORMapMerkleReqBucketPayload,
}

/// Payload for `ORMap` sync leaf response.
///
/// Maps to the `payload` of `ORMapSyncRespLeafSchema` in `sync-schemas.ts`.
/// Unlike LWW leaves, uses `ORMapEntry` instead of `SyncLeafRecord`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapSyncRespLeafPayload {
    /// Name of the `ORMap` being synchronized.
    pub map_name: String,
    /// Merkle tree path to this leaf bucket.
    pub path: String,
    /// The leaf entries for this bucket.
    pub entries: Vec<ORMapEntry>,
    /// The server's current max stamped tombstone epoch covered by this leaf
    /// (the "covering epoch"). The client ACKs it after durably applying the
    /// leaf entries. Additive, server → client only. See
    /// [`ORMapSyncRespRootPayload::covering_epoch`].
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "serde_number::deserialize_option_u64"
    )]
    pub covering_epoch: Option<u64>,
}

/// `ORMap` sync response containing leaf-level entries.
///
/// Maps to `ORMapSyncRespLeafSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapSyncRespLeaf {
    /// The leaf entries payload.
    pub payload: ORMapSyncRespLeafPayload,
}

/// Payload for `ORMap` diff request.
///
/// Maps to the `payload` of `ORMapDiffRequestSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapDiffRequestPayload {
    /// Name of the `ORMap` to query.
    pub map_name: String,
    /// Keys to request diffs for.
    pub keys: Vec<String>,
}

/// `ORMap` diff request for specific keys.
///
/// Maps to `ORMapDiffRequestSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapDiffRequest {
    /// The diff request payload.
    pub payload: ORMapDiffRequestPayload,
}

/// Payload for `ORMap` diff response.
///
/// Maps to the `payload` of `ORMapDiffResponseSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapDiffResponsePayload {
    /// Name of the `ORMap` being diffed.
    pub map_name: String,
    /// The diff entries.
    pub entries: Vec<ORMapEntry>,
    /// The server's current max stamped tombstone epoch covered by this diff
    /// (the "covering epoch"). The client ACKs it after durably applying the
    /// diff entries. Additive, server → client only. See
    /// [`ORMapSyncRespRootPayload::covering_epoch`].
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "serde_number::deserialize_option_u64"
    )]
    pub covering_epoch: Option<u64>,
}

/// `ORMap` diff response with entries for requested keys.
///
/// Maps to `ORMapDiffResponseSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapDiffResponse {
    /// The diff response payload.
    pub payload: ORMapDiffResponsePayload,
}

/// Payload for `ORMap` push diff.
///
/// Maps to the `payload` of `ORMapPushDiffSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapPushDiffPayload {
    /// Name of the `ORMap` being updated.
    pub map_name: String,
    /// The diff entries to push.
    pub entries: Vec<ORMapEntry>,
}

/// `ORMap` push diff message sent to propagate changes.
///
/// Maps to `ORMapPushDiffSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ORMapPushDiff {
    /// The push diff payload.
    pub payload: ORMapPushDiffPayload,
}

// ---------------------------------------------------------------------------
// Write concern response messages
// ---------------------------------------------------------------------------

/// Result of a single operation within a batch acknowledgement.
///
/// Maps to `OpResultSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpResult {
    /// Identifier of the operation this result refers to.
    pub op_id: String,
    /// Whether the operation succeeded.
    pub success: bool,
    /// The write concern level actually achieved.
    pub achieved_level: WriteConcern,
    /// Optional error message if the operation failed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
}

/// Payload for an operation acknowledgement message.
///
/// Maps to the `payload` of `OpAckMessageSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpAckPayload {
    /// Identifier of the last operation in the acknowledged batch.
    pub last_id: String,
    /// Optional achieved write concern level for the batch.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub achieved_level: Option<WriteConcern>,
    /// Optional per-operation results within the batch.
    ///
    /// **Contract — this field enumerates acceptances only.** When present, it is
    /// the authoritative set of operations the server accepted in this exchange;
    /// an operation absent from it was NOT accepted. It is never the refusal
    /// channel: a refusal is reported by exactly one `OP_REJECTED` frame, sent
    /// before this acknowledgement (TG-SYNC-002). Adding failure entries here
    /// would open a second per-operation verdict channel and let a client observe
    /// two different verdicts for the same operation.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub results: Option<Vec<OpResult>>,
    /// The stamp the server minted for each acknowledged write with an id that
    /// is a PUT carrying a record or a REMOVE; an explicit REMOVE is stamped
    /// whatever the map's kind.
    ///
    /// Minted under the key's writer, so for one key the stamps order the
    /// writes as the server applied them (TG-KEY-001); for a PUT it is the
    /// stamp stored and broadcast. The order of the entries in this list is
    /// unspecified: match them to operations by `op_id`. An op answered as a
    /// replay (TG-SYNC-005) was not applied again and has no entry here: its
    /// cover stamp, when it has one, is in `replay_stamps`. `OR_ADD`
    /// and `OR_REMOVE` have none either. When `results` is present, only
    /// operations it lists have an entry. Absent when no entry was produced.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub stamps: Option<Vec<OpStamp>>,
    /// The cover stamp the server minted for each op answered as a replay
    /// (TG-SYNC-005) that came over a WebSocket connection with an id and is a
    /// PUT carrying a record or a REMOVE (TG-LIVE-008 (c)).
    ///
    /// It is not a record stamp: the record keeps the stamp of the op's first
    /// application, so a client does not adopt it as the key's stamp
    /// (TG-LWW-002). The replaying connection's live queries of the map are
    /// each sent a frame of the key stamped with it. Matched to operations by
    /// `op_id`, as `stamps`. Absent when no entry was produced, so an
    /// acknowledgement without a replay encodes as it did before the field.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub replay_stamps: Option<Vec<OpStamp>>,
}

/// The stamp the server minted for one acknowledged operation.
///
/// Maps to `OpStampSchema` in `sync-schemas.ts`. Every entry carries its own
/// node id, so one acknowledgement can name stamps minted by different nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpStamp {
    /// Identifier of the operation the stamp was minted for.
    pub op_id: String,
    /// Physical milliseconds of the stamp.
    #[serde(deserialize_with = "serde_number::deserialize_u64")]
    pub millis: u64,
    /// Logical counter of the stamp.
    #[serde(deserialize_with = "serde_number::deserialize_u32")]
    pub counter: u32,
    /// Node that minted the stamp.
    pub node_id: String,
}

impl OpStamp {
    /// The entry for operation `op_id` stamped `ts`.
    #[must_use]
    pub fn new(op_id: String, ts: Timestamp) -> Self {
        Self {
            op_id,
            millis: ts.millis,
            counter: ts.counter,
            node_id: ts.node_id,
        }
    }
}

/// Operation acknowledgement message.
///
/// Maps to `OpAckMessageSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpAckMessage {
    /// The acknowledgement payload.
    pub payload: OpAckPayload,
}

/// Payload for an operation rejection message.
///
/// Maps to the `payload` of `OpRejectedMessageSchema` in `sync-schemas.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpRejectedPayload {
    /// Identifier of the rejected operation.
    pub op_id: String,
    /// Human-readable reason for the rejection.
    pub reason: String,
    /// Optional machine-readable error code.
    ///
    /// Optional on the wire for historical reasons; every rejection this server
    /// emits populates it.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub code: Option<u32>,
    /// Whether retrying this identical operation can ever succeed.
    ///
    /// `true` means the server refused the write and no retry can change that,
    /// so the client must retire the operation instead of re-sending it forever;
    /// `false` means the failure is transient and the operation stays queued.
    ///
    /// Deliberately NOT `skip_serializing_if`: the key always serializes, because
    /// an absent key would be indistinguishable from `false` and would silently
    /// turn a terminal refusal into an infinite retry loop.
    pub permanent: bool,
}

/// Operation rejection message.
///
/// Maps to `OpRejectedMessageSchema` in `sync-schemas.ts`.
/// Uses payload wrapper pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpRejectedMessage {
    /// The rejection payload.
    pub payload: OpRejectedPayload,
}

// ---------------------------------------------------------------------------
// Batched messages
// ---------------------------------------------------------------------------

/// A batch of messages packed into a single binary frame.
///
/// Maps to `BatchMessageSchema` in `sync-schemas.ts`.
/// FLAT message -- fields are directly on the message, no payload wrapper.
/// The `data` field carries length-prefixed binary messages as `Vec<u8>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchMessage {
    /// Number of individual messages in the batch.
    pub count: u32,
    /// Binary payload containing length-prefixed messages.
    #[serde(with = "serde_bytes")]
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hlc::Timestamp;
    use crate::messages::base::{OpOrigin, WriteConcern};

    /// Helper: round-trip a value through named `MsgPack` serialization.
    fn roundtrip_named<T>(val: &T) -> T
    where
        T: Serialize + serde::de::DeserializeOwned + std::fmt::Debug,
    {
        let bytes = rmp_serde::to_vec_named(val).expect("serialize");
        rmp_serde::from_slice(&bytes).expect("deserialize")
    }

    // ---- Client operation messages ----

    #[test]
    fn client_apply_ack_message_roundtrip() {
        let msg = ClientApplyAckMessage { cursor: 42 };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn client_apply_ack_cursor_is_msgpack_integer_not_float() {
        // The cursor MUST decode as a MsgPack integer (u64), never coerced through
        // f64 — a large value that loses precision in f64 proves the integer path.
        let msg = ClientApplyAckMessage {
            cursor: 9_007_199_254_740_993, // 2^53 + 1: not representable in f64
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let raw: rmpv::Value = rmpv::decode::read_value(&mut &bytes[..]).expect("decode");
        let map = raw.as_map().expect("map");
        let (_, cursor_val) = map
            .iter()
            .find(|(k, _)| k.as_str() == Some("cursor"))
            .expect("cursor key present");
        assert!(
            matches!(cursor_val, rmpv::Value::Integer(_)),
            "cursor must be MsgPack Integer, got {cursor_val:?}"
        );
        assert_eq!(
            roundtrip_named(&msg),
            msg,
            "value survives round-trip exactly"
        );
    }

    #[test]
    fn client_apply_ack_as_message_has_single_type_discriminant() {
        // The enum owns the `type` tag; the inner struct must NOT carry its own,
        // and the discriminant must be CLIENT_APPLY_ACK.
        let msg = crate::messages::Message::ClientApplyAck(ClientApplyAckMessage { cursor: 7 });
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let raw: rmpv::Value = rmpv::decode::read_value(&mut &bytes[..]).expect("decode");
        let map = raw.as_map().expect("map");
        let type_keys: Vec<_> = map
            .iter()
            .filter(|(k, _)| k.as_str() == Some("type"))
            .collect();
        assert_eq!(type_keys.len(), 1, "exactly one `type` key");
        assert_eq!(type_keys[0].1.as_str(), Some("CLIENT_APPLY_ACK"));
        let decoded: crate::messages::Message =
            rmp_serde::from_slice(&bytes).expect("dispatch by type");
        assert_eq!(decoded, msg);
    }

    #[test]
    fn client_op_message_roundtrip() {
        let msg = ClientOpMessage {
            payload: ClientOp {
                id: Some("op-1".to_string()),
                map_name: "users".to_string(),
                key: "user-1".to_string(),
                op_type: Some("set".to_string()),
                record: None,
                or_record: None,
                or_tag: None,
                write_concern: Some(WriteConcern::APPLIED),
                timeout: None,
                op_origin: None,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn op_batch_message_roundtrip() {
        let msg = OpBatchMessage {
            payload: OpBatchPayload {
                ops: vec![ClientOp {
                    id: Some("op-1".to_string()),
                    map_name: "events".to_string(),
                    key: "evt-1".to_string(),
                    op_type: None,
                    record: None,
                    or_record: None,
                    or_tag: None,
                    write_concern: None,
                    timeout: None,
                    op_origin: OpOrigin::from_hex("0123456789abcdef0123456789abcdef"),
                }],
                write_concern: Some(WriteConcern::PERSISTED),
                timeout: Some(5000),
                op_origin_floors: Some(OpOriginFloors::from_pairs(
                    OpOrigin::from_hex("0123456789abcdef0123456789abcdef").map(|o| (o, 7)),
                )),
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn op_batch_payload_debug_does_not_print_floors() {
        let origin = OpOrigin::from_hex("0123456789abcdef0123456789abcdef").unwrap();
        let batch = OpBatchPayload {
            op_origin_floors: Some(OpOriginFloors::from_pairs([(origin, 7)])),
            ..Default::default()
        };
        let printed = format!("{batch:?} {batch:#?}");
        assert!(printed.contains("OpOriginFloors"), "{printed}");
        assert!(!printed.contains("0123456789abcdef"), "{printed}");
    }

    // ---- LWW sync messages ----

    #[test]
    fn sync_init_message_roundtrip() {
        let msg = SyncInitMessage {
            map_name: "users".to_string(),
            last_sync_timestamp: Some(1_700_000_000_000),
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn sync_init_message_without_timestamp_roundtrip() {
        let msg = SyncInitMessage {
            map_name: "events".to_string(),
            last_sync_timestamp: None,
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn sync_resp_root_message_roundtrip() {
        let msg = SyncRespRootMessage {
            payload: SyncRespRootPayload {
                map_name: "users".to_string(),
                root_hash: 12345,
                timestamp: Timestamp {
                    millis: 1_700_000_000_000,
                    counter: 1,
                    node_id: "node-1".to_string(),
                },
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn sync_resp_buckets_message_roundtrip() {
        let mut buckets = HashMap::new();
        buckets.insert("0".to_string(), 111);
        buckets.insert("1".to_string(), 222);
        buckets.insert("2".to_string(), 333);

        let msg = SyncRespBucketsMessage {
            payload: SyncRespBucketsPayload {
                map_name: "users".to_string(),
                path: "0".to_string(),
                buckets,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn sync_resp_leaf_message_roundtrip() {
        let msg = SyncRespLeafMessage {
            payload: SyncRespLeafPayload {
                map_name: "users".to_string(),
                path: "0/1".to_string(),
                records: vec![SyncLeafRecord {
                    key: "user-1".to_string(),
                    record: LWWRecord {
                        value: Some(rmpv::Value::String("Alice".into())),
                        timestamp: Timestamp {
                            millis: 1_700_000_000_000,
                            counter: 1,
                            node_id: "node-1".to_string(),
                        },
                        ttl_ms: None,
                    },
                }],
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn merkle_req_bucket_message_roundtrip() {
        let msg = MerkleReqBucketMessage {
            payload: MerkleReqBucketPayload {
                map_name: "users".to_string(),
                path: "0/1/2".to_string(),
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    // ---- ORMap sync messages ----

    #[test]
    fn ormap_sync_init_roundtrip() {
        let mut bucket_hashes = HashMap::new();
        bucket_hashes.insert("0".to_string(), 111);
        bucket_hashes.insert("1".to_string(), 222);

        let msg = ORMapSyncInit {
            map_name: "tags".to_string(),
            root_hash: 999,
            bucket_hashes,
            last_sync_timestamp: Some(1_700_000_000_000),
            claimed_epoch: Some(7),
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn ormap_sync_resp_root_roundtrip() {
        let msg = ORMapSyncRespRoot {
            payload: ORMapSyncRespRootPayload {
                map_name: "tags".to_string(),
                root_hash: 42,
                timestamp: Timestamp {
                    millis: 1_700_000_000_000,
                    counter: 0,
                    node_id: "node-1".to_string(),
                },
                covering_epoch: None,
                full_resync: false,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn ormap_sync_resp_buckets_roundtrip() {
        let mut buckets = HashMap::new();
        buckets.insert("0".to_string(), 100);

        let msg = ORMapSyncRespBuckets {
            payload: ORMapSyncRespBucketsPayload {
                map_name: "tags".to_string(),
                path: "0".to_string(),
                buckets,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn ormap_merkle_req_bucket_roundtrip() {
        let msg = ORMapMerkleReqBucket {
            payload: ORMapMerkleReqBucketPayload {
                map_name: "tags".to_string(),
                path: "0/1".to_string(),
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn ormap_sync_resp_leaf_roundtrip() {
        let msg = ORMapSyncRespLeaf {
            payload: ORMapSyncRespLeafPayload {
                map_name: "tags".to_string(),
                path: "0/1".to_string(),
                entries: vec![ORMapEntry {
                    key: "tag-1".to_string(),
                    records: vec![ORMapRecord {
                        value: rmpv::Value::String("important".into()),
                        timestamp: Timestamp {
                            millis: 1_700_000_000_000,
                            counter: 0,
                            node_id: "node-1".to_string(),
                        },
                        tag: "1700000000000:0:node-1".to_string(),
                        ttl_ms: None,
                    }],
                    tombstones: vec!["old-tag".to_string()],
                }],
                covering_epoch: Some(7),
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn ormap_covering_epoch_omitted_when_none() {
        // The additive covering-epoch field must be omitted from the wire when
        // None so the byte layout is unchanged for a server that stamps nothing.
        let msg = ORMapSyncRespRoot {
            payload: ORMapSyncRespRootPayload {
                map_name: "tags".to_string(),
                root_hash: 1,
                timestamp: Timestamp {
                    millis: 1,
                    counter: 0,
                    node_id: "n".to_string(),
                },
                covering_epoch: None,
                full_resync: false,
            },
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let payload = val
            .as_map()
            .and_then(|m| {
                m.iter()
                    .find(|(k, _)| k.as_str() == Some("payload"))
                    .map(|(_, v)| v)
            })
            .expect("payload");
        let has_covering = payload
            .as_map()
            .expect("payload map")
            .iter()
            .any(|(k, _)| k.as_str() == Some("coveringEpoch"));
        assert!(!has_covering, "coveringEpoch omitted when None");
    }

    #[test]
    fn ormap_covering_epoch_is_camel_case_integer_not_float() {
        // When present, coveringEpoch is a camelCase MsgPack integer (u64), never
        // coerced through f64 — a value beyond f64's exact integer range proves it.
        let msg = ORMapSyncRespLeaf {
            payload: ORMapSyncRespLeafPayload {
                map_name: "tags".to_string(),
                path: "0".to_string(),
                entries: vec![],
                covering_epoch: Some(9_007_199_254_740_993), // 2^53 + 1
            },
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmpv::decode::read_value(&mut &bytes[..]).expect("decode");
        let payload = val
            .as_map()
            .and_then(|m| {
                m.iter()
                    .find(|(k, _)| k.as_str() == Some("payload"))
                    .map(|(_, v)| v)
            })
            .expect("payload");
        let (_, covering) = payload
            .as_map()
            .expect("payload map")
            .iter()
            .find(|(k, _)| k.as_str() == Some("coveringEpoch"))
            .expect("coveringEpoch present (camelCase)");
        assert!(
            matches!(covering, rmpv::Value::Integer(_)),
            "coveringEpoch must be MsgPack Integer, got {covering:?}"
        );
        assert_eq!(roundtrip_named(&msg), msg, "value survives round-trip");
    }

    #[test]
    fn ormap_diff_request_roundtrip() {
        let msg = ORMapDiffRequest {
            payload: ORMapDiffRequestPayload {
                map_name: "tags".to_string(),
                keys: vec!["key-1".to_string(), "key-2".to_string()],
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn ormap_diff_response_roundtrip() {
        let msg = ORMapDiffResponse {
            payload: ORMapDiffResponsePayload {
                map_name: "tags".to_string(),
                entries: vec![ORMapEntry {
                    key: "key-1".to_string(),
                    records: vec![],
                    tombstones: vec![],
                }],
                covering_epoch: None,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn ormap_push_diff_roundtrip() {
        let msg = ORMapPushDiff {
            payload: ORMapPushDiffPayload {
                map_name: "tags".to_string(),
                entries: vec![ORMapEntry {
                    key: "key-1".to_string(),
                    records: vec![ORMapRecord {
                        value: rmpv::Value::Integer(42.into()),
                        timestamp: Timestamp {
                            millis: 100,
                            counter: 0,
                            node_id: "n".to_string(),
                        },
                        tag: "100:0:n".to_string(),
                        ttl_ms: Some(5000),
                    }],
                    tombstones: vec![],
                }],
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    // ---- Write concern response messages ----

    #[test]
    fn op_ack_message_roundtrip() {
        let msg = OpAckMessage {
            payload: OpAckPayload {
                last_id: "op-batch-1".to_string(),
                achieved_level: Some(WriteConcern::REPLICATED),
                results: Some(vec![
                    OpResult {
                        op_id: "op-1".to_string(),
                        success: true,
                        achieved_level: WriteConcern::APPLIED,
                        error: None,
                    },
                    OpResult {
                        op_id: "op-2".to_string(),
                        success: false,
                        achieved_level: WriteConcern::MEMORY,
                        error: Some("timeout".to_string()),
                    },
                ]),
                stamps: Some(vec![
                    OpStamp {
                        op_id: "op-1".to_string(),
                        millis: 1_700_000_000_000,
                        counter: 3,
                        node_id: "server-a".to_string(),
                    },
                    OpStamp {
                        op_id: "op-3".to_string(),
                        millis: 1_700_000_000_001,
                        counter: 0,
                        node_id: "server-b".to_string(),
                    },
                ]),
                replay_stamps: None,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn op_ack_message_minimal_roundtrip() {
        let msg = OpAckMessage {
            payload: OpAckPayload {
                last_id: "op-1".to_string(),
                achieved_level: None,
                results: None,
                stamps: None,
                replay_stamps: None,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn op_rejected_message_roundtrip() {
        let msg = OpRejectedMessage {
            payload: OpRejectedPayload {
                op_id: "op-1".to_string(),
                reason: "permission denied".to_string(),
                code: Some(403),
                permanent: true,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn op_rejected_message_without_code_roundtrip() {
        let msg = OpRejectedMessage {
            payload: OpRejectedPayload {
                op_id: "op-2".to_string(),
                reason: "unknown error".to_string(),
                code: None,
                permanent: false,
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    #[test]
    fn op_rejected_permanent_key_is_present_even_when_false() {
        // The absence of `permanent` must never be readable as "not permanent":
        // a client that cannot see the key cannot tell a terminal refusal from a
        // transient one, so the key has to be on the wire for BOTH values.
        let msg = OpRejectedMessage {
            payload: OpRejectedPayload {
                op_id: "op-3".to_string(),
                reason: "server overloaded".to_string(),
                code: Some(429),
                permanent: false,
            },
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let raw: rmpv::Value = rmpv::decode::read_value(&mut &bytes[..]).expect("decode");
        let outer = raw.as_map().expect("outer map");
        let (_, payload_val) = outer
            .iter()
            .find(|(k, _)| k.as_str() == Some("payload"))
            .expect("payload key present");
        let payload = payload_val.as_map().expect("payload map");
        let (_, permanent_val) = payload
            .iter()
            .find(|(k, _)| k.as_str() == Some("permanent"))
            .expect("permanent key present even when false");
        assert_eq!(
            permanent_val.as_bool(),
            Some(false),
            "permanent must serialize as the boolean false, not be elided"
        );
        assert_eq!(roundtrip_named(&msg), msg);
    }

    // ---- Batched messages ----

    #[test]
    fn batch_message_roundtrip() {
        let msg = BatchMessage {
            count: 3,
            data: vec![0x00, 0x01, 0x02, 0xFF, 0xFE],
        };
        assert_eq!(roundtrip_named(&msg), msg);
    }

    // ---- Optional field omission (byte inspection) ----

    #[test]
    fn sync_init_optional_field_omitted_when_none() {
        let msg = SyncInitMessage {
            map_name: "users".to_string(),
            last_sync_timestamp: None,
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");

        let has_last_sync = map
            .iter()
            .any(|(k, _)| k.as_str() == Some("lastSyncTimestamp"));
        assert!(
            !has_last_sync,
            "lastSyncTimestamp should be omitted when None"
        );
    }

    #[test]
    fn op_ack_optional_fields_omitted_when_none() {
        let msg = OpAckMessage {
            payload: OpAckPayload {
                last_id: "op-1".to_string(),
                achieved_level: None,
                results: None,
                stamps: None,
                replay_stamps: None,
            },
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");

        // The payload is nested, so we need to look inside it
        let payload = map
            .iter()
            .find(|(k, _)| k.as_str() == Some("payload"))
            .map(|(_, v)| v)
            .expect("should have payload");
        let payload_map = payload.as_map().expect("payload should be a map");

        let has_achieved = payload_map
            .iter()
            .any(|(k, _)| k.as_str() == Some("achievedLevel"));
        assert!(!has_achieved, "achievedLevel should be omitted when None");

        let has_results = payload_map
            .iter()
            .any(|(k, _)| k.as_str() == Some("results"));
        assert!(!has_results, "results should be omitted when None");

        let has_stamps = payload_map
            .iter()
            .any(|(k, _)| k.as_str() == Some("stamps"));
        assert!(!has_stamps, "stamps should be omitted when None");

        let has_replay_stamps = payload_map
            .iter()
            .any(|(k, _)| k.as_str() == Some("replayStamps"));
        assert!(
            !has_replay_stamps,
            "replayStamps should be omitted when None"
        );
    }

    /// A replay's cover stamps travel in `replayStamps`, camelCase, beside
    /// `stamps`, and come back as they were sent (TG-LWW-002, TG-LIVE-008).
    #[test]
    fn op_ack_replay_stamps_round_trip() {
        let msg = OpAckMessage {
            payload: OpAckPayload {
                last_id: "9".to_string(),
                achieved_level: Some(WriteConcern::APPLIED),
                results: None,
                stamps: Some(vec![OpStamp {
                    op_id: "8".to_string(),
                    millis: 1_700_000_000_000,
                    counter: 1,
                    node_id: "server-a".to_string(),
                }]),
                replay_stamps: Some(vec![OpStamp {
                    op_id: "9".to_string(),
                    millis: 1_700_000_000_002,
                    counter: 4,
                    node_id: "server-a".to_string(),
                }]),
            },
        };
        assert_eq!(roundtrip_named(&msg), msg);

        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let raw: rmpv::Value = rmpv::decode::read_value(&mut &bytes[..]).expect("decode");
        let payload = raw
            .as_map()
            .and_then(|m| m.iter().find(|(k, _)| k.as_str() == Some("payload")))
            .and_then(|(_, v)| v.as_map())
            .expect("payload map");
        let replay = payload
            .iter()
            .find(|(k, _)| k.as_str() == Some("replayStamps"))
            .and_then(|(_, v)| v.as_array())
            .expect("replayStamps array");
        let entry = replay[0].as_map().expect("an entry map");
        let keys: Vec<&str> = entry.iter().filter_map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["opId", "millis", "counter", "nodeId"]);
    }

    /// An `OP_ACK` without `replayStamps` encodes byte for byte as the
    /// payload did before the field existed, and the fixtures encoded before
    /// it decode with it `None` and re-encode to the same message.
    #[test]
    fn op_ack_without_replay_stamps_matches_the_main_fixtures() {
        /// `OpAckPayload` as it was before `replay_stamps`, attributes and all.
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Before {
            last_id: String,
            #[serde(skip_serializing_if = "Option::is_none", default)]
            achieved_level: Option<WriteConcern>,
            #[serde(skip_serializing_if = "Option::is_none", default)]
            results: Option<Vec<OpResult>>,
            #[serde(skip_serializing_if = "Option::is_none", default)]
            stamps: Option<Vec<OpStamp>>,
        }
        #[derive(Serialize)]
        #[serde(tag = "type", rename = "OP_ACK")]
        struct BeforeAck {
            payload: Before,
        }

        for bytes in [
            &include_bytes!("../../tests/fixtures/OP_ACK.msgpack")[..],
            &include_bytes!("../../tests/fixtures/OP_ACK_STAMPS.msgpack")[..],
        ] {
            let msg: crate::messages::Message =
                rmp_serde::from_slice(bytes).expect("a fixture decodes");
            let crate::messages::Message::OpAck(ack) = &msg else {
                panic!("an OP_ACK fixture, got {msg:?}");
            };
            assert_eq!(ack.payload.replay_stamps, None);
            let encoded = rmp_serde::to_vec_named(&msg).expect("re-encode");
            let p = ack.payload.clone();
            let before = BeforeAck {
                payload: Before {
                    last_id: p.last_id,
                    achieved_level: p.achieved_level,
                    results: p.results,
                    stamps: p.stamps,
                },
            };
            assert_eq!(
                encoded,
                rmp_serde::to_vec_named(&before).expect("encode"),
                "an OP_ACK without replayStamps must not change a byte"
            );
            // The fixtures were written by the TS encoder, whose integer and
            // map-header forms differ, so their payload is compared by its keys.
            let payload_keys = |b: &[u8]| -> Vec<String> {
                let value = rmpv::decode::read_value(&mut &b[..]).expect("a msgpack value");
                value
                    .as_map()
                    .and_then(|m| m.iter().find(|(k, _)| k.as_str() == Some("payload")))
                    .and_then(|(_, v)| v.as_map())
                    .expect("a payload map")
                    .iter()
                    .filter_map(|(k, _)| k.as_str().map(str::to_string))
                    .collect()
            };
            assert_eq!(
                payload_keys(&encoded),
                payload_keys(bytes),
                "the fixture's fields, no more"
            );
        }
    }

    // ---- camelCase verification ----

    #[test]
    fn sync_init_camel_case_field_names() {
        let msg = SyncInitMessage {
            map_name: "test".to_string(),
            last_sync_timestamp: Some(100),
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");

        let keys: Vec<&str> = map.iter().filter_map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"mapName"), "expected camelCase 'mapName'");
        assert!(
            keys.contains(&"lastSyncTimestamp"),
            "expected camelCase 'lastSyncTimestamp'"
        );
    }

    #[test]
    fn batch_message_data_serializes_as_binary() {
        // Verify that data field is serialized as MsgPack bin, not as array of integers
        let msg = BatchMessage {
            count: 2,
            data: vec![0xDE, 0xAD, 0xBE, 0xEF],
        };
        let bytes = rmp_serde::to_vec_named(&msg).expect("serialize");
        let val: rmpv::Value = rmp_serde::from_slice(&bytes).expect("deserialize");
        let map = val.as_map().expect("should be a map");

        let data_val = map
            .iter()
            .find(|(k, _)| k.as_str() == Some("data"))
            .map(|(_, v)| v)
            .expect("should have data field");

        // data should be binary, not an array
        assert!(
            data_val.is_bin(),
            "data should serialize as MsgPack bin format, got: {data_val:?}"
        );
        assert_eq!(
            data_val.as_slice(),
            Some(&[0xDE, 0xAD, 0xBE, 0xEF][..]),
            "binary data should match"
        );
    }

    // ---- Default derive tests ----

    #[test]
    fn op_batch_payload_default_constructs() {
        let p = OpBatchPayload::default();
        assert!(p.ops.is_empty());
        assert_eq!(p.write_concern, None);
        assert_eq!(p.timeout, None);
    }

    #[test]
    fn op_ack_payload_default_constructs() {
        let p = OpAckPayload::default();
        assert_eq!(p.last_id, "");
        assert_eq!(p.achieved_level, None);
        assert_eq!(p.results, None);
        assert_eq!(p.stamps, None);
    }
}
