// packages/core/src/schemas/sync-schemas.ts
import { z } from 'zod';
import {
  TimestampSchema,
  LWWRecordSchema,
  ORMapRecordSchema,
  ClientOpSchema,
  OpOriginFloorsSchema,
  WriteConcernSchema,
} from './base-schemas';

// --- Client Operations ---
export const ClientOpMessageSchema = z.object({
  type: z.literal('CLIENT_OP'),
  payload: ClientOpSchema,
});
export type ClientOpMessage = z.infer<typeof ClientOpMessageSchema>;

export const OpBatchMessageSchema = z.object({
  type: z.literal('OP_BATCH'),
  payload: z.object({
    ops: z.array(ClientOpSchema),
    writeConcern: WriteConcernSchema.optional(),
    timeout: z.number().optional(),
    // Sent only in an op-less batch, the floors frame.
    opOriginFloors: OpOriginFloorsSchema.optional(),
  }),
});
export type OpBatchMessage = z.infer<typeof OpBatchMessageSchema>;

// --- LWWMap Sync Messages ---
export const SyncInitMessageSchema = z.object({
  type: z.literal('SYNC_INIT'),
  mapName: z.string(),
  lastSyncTimestamp: z.number().optional(),
});
export type SyncInitMessage = z.infer<typeof SyncInitMessageSchema>;

// Client -> server confirmed-apply ACK. A cumulative-monotonic cursor: `cursor`
// is the highest server epoch the client has confirmed it received AND durably
// applied (inclusive — "applied <= cursor"). It feeds the server's per-device
// causal frontier that licenses tombstone pruning. Carries NO identity field by
// design — the server derives the authenticated (principal, deviceId) replica
// identity from the connection, never from the wire.
export const ClientApplyAckMessageSchema = z.object({
  type: z.literal('CLIENT_APPLY_ACK'),
  cursor: z.number(),
});
export type ClientApplyAckMessage = z.infer<typeof ClientApplyAckMessageSchema>;

export const SyncRespRootMessageSchema = z.object({
  type: z.literal('SYNC_RESP_ROOT'),
  payload: z.object({
    mapName: z.string(),
    rootHash: z.number(),
    timestamp: TimestampSchema,
  }),
});
export type SyncRespRootMessage = z.infer<typeof SyncRespRootMessageSchema>;

export const SyncRespBucketsMessageSchema = z.object({
  type: z.literal('SYNC_RESP_BUCKETS'),
  payload: z.object({
    mapName: z.string(),
    path: z.string(),
    buckets: z.record(z.string(), z.number()),
  }),
});
export type SyncRespBucketsMessage = z.infer<typeof SyncRespBucketsMessageSchema>;

export const SyncRespLeafMessageSchema = z.object({
  type: z.literal('SYNC_RESP_LEAF'),
  payload: z.object({
    mapName: z.string(),
    path: z.string(),
    records: z.array(
      z.object({
        key: z.string(),
        record: LWWRecordSchema,
      }),
    ),
  }),
});
export type SyncRespLeafMessage = z.infer<typeof SyncRespLeafMessageSchema>;

export const MerkleReqBucketMessageSchema = z.object({
  type: z.literal('MERKLE_REQ_BUCKET'),
  payload: z.object({
    mapName: z.string(),
    path: z.string(),
  }),
});
export type MerkleReqBucketMessage = z.infer<typeof MerkleReqBucketMessageSchema>;

// --- ORMap Shared Types ---

/**
 * Shared entry shape for ORMap sync messages.
 * Used in ORMap leaf responses, diff responses, and push diffs.
 */
export const ORMapEntrySchema = z.object({
  key: z.string(),
  records: z.array(ORMapRecordSchema),
  tombstones: z.array(z.string()),
});
export type ORMapEntry = z.infer<typeof ORMapEntrySchema>;

// --- ORMap Sync Messages ---

/**
 * ORMAP_SYNC_INIT: Client initiates ORMap sync
 * Sends root hash and bucket hashes to server
 */
export const ORMapSyncInitSchema = z.object({
  type: z.literal('ORMAP_SYNC_INIT'),
  mapName: z.string(),
  rootHash: z.number(),
  bucketHashes: z.record(z.string(), z.number()),
  lastSyncTimestamp: z.number().optional(),
});
export type ORMapSyncInit = z.infer<typeof ORMapSyncInitSchema>;

export const ORMapSyncRespRootSchema = z.object({
  type: z.literal('ORMAP_SYNC_RESP_ROOT'),
  payload: z.object({
    mapName: z.string(),
    rootHash: z.number(),
    timestamp: TimestampSchema,
    // Server → client only: the current max stamped tombstone epoch this
    // response covers. The client ACKs it via CLIENT_APPLY_ACK after durable
    // apply — including on an empty diff (root already matches) so an up-to-date
    // client still advances its cursor. Omitted when the server has stamped no
    // tombstone yet. Additive; the wire byte layout is unchanged when absent.
    coveringEpoch: z.number().int().nonnegative().optional(),
  }),
});
export type ORMapSyncRespRoot = z.infer<typeof ORMapSyncRespRootSchema>;

export const ORMapSyncRespBucketsSchema = z.object({
  type: z.literal('ORMAP_SYNC_RESP_BUCKETS'),
  payload: z.object({
    mapName: z.string(),
    path: z.string(),
    buckets: z.record(z.string(), z.number()),
  }),
});
export type ORMapSyncRespBuckets = z.infer<typeof ORMapSyncRespBucketsSchema>;

export const ORMapMerkleReqBucketSchema = z.object({
  type: z.literal('ORMAP_MERKLE_REQ_BUCKET'),
  payload: z.object({
    mapName: z.string(),
    path: z.string(),
  }),
});
export type ORMapMerkleReqBucket = z.infer<typeof ORMapMerkleReqBucketSchema>;

export const ORMapSyncRespLeafSchema = z.object({
  type: z.literal('ORMAP_SYNC_RESP_LEAF'),
  payload: z.object({
    mapName: z.string(),
    path: z.string(),
    entries: z.array(ORMapEntrySchema),
    // Server → client only: covering epoch for this leaf; the client ACKs it
    // after durably applying the entries. See ORMapSyncRespRootSchema.
    coveringEpoch: z.number().int().nonnegative().optional(),
  }),
});
export type ORMapSyncRespLeaf = z.infer<typeof ORMapSyncRespLeafSchema>;

export const ORMapDiffRequestSchema = z.object({
  type: z.literal('ORMAP_DIFF_REQUEST'),
  payload: z.object({
    mapName: z.string(),
    keys: z.array(z.string()),
  }),
});
export type ORMapDiffRequest = z.infer<typeof ORMapDiffRequestSchema>;

export const ORMapDiffResponseSchema = z.object({
  type: z.literal('ORMAP_DIFF_RESPONSE'),
  payload: z.object({
    mapName: z.string(),
    entries: z.array(ORMapEntrySchema),
    // Server → client only: covering epoch for this diff; the client ACKs it
    // after durably applying the entries. See ORMapSyncRespRootSchema.
    coveringEpoch: z.number().int().nonnegative().optional(),
  }),
});
export type ORMapDiffResponse = z.infer<typeof ORMapDiffResponseSchema>;

export const ORMapPushDiffSchema = z.object({
  type: z.literal('ORMAP_PUSH_DIFF'),
  payload: z.object({
    mapName: z.string(),
    entries: z.array(ORMapEntrySchema),
  }),
});
export type ORMapPushDiff = z.infer<typeof ORMapPushDiffSchema>;

// --- Write Concern Response Schemas ---
export const OpResultSchema = z.object({
  opId: z.string(),
  success: z.boolean(),
  achievedLevel: WriteConcernSchema,
  error: z.string().optional(),
});
export type OpResult = z.infer<typeof OpResultSchema>;

/**
 * The stamp the server minted for one acknowledged LWW write (a PUT that
 * carries a record, or a REMOVE). Each entry names its own node.
 * An accepted op with no entry keeps its own timestamp (a replayed or verbatim
 * op, an OR_ADD or OR_REMOVE, a PUT without a record).
 */
export const OpStampSchema = TimestampSchema.extend({
  opId: z.string(),
});
export type OpStamp = z.infer<typeof OpStampSchema>;

export const OpAckMessageSchema = z.object({
  type: z.literal('OP_ACK'),
  payload: z.object({
    lastId: z.string(),
    achievedLevel: WriteConcernSchema.optional(),
    results: z.array(OpResultSchema).optional(),
    stamps: z.array(OpStampSchema).optional(),
    /**
     * Ops the server had already applied. The stamp covers the replay on the
     * live queries of the connection; unlike one of `stamps` it is no record's
     * timestamp.
     */
    replayStamps: z.array(OpStampSchema).optional(),
  }),
});
export type OpAckMessage = z.infer<typeof OpAckMessageSchema>;

export const OpRejectedMessageSchema = z.object({
  type: z.literal('OP_REJECTED'),
  payload: z.object({
    opId: z.string(),
    reason: z.string(),
    /** Machine-readable error code. Optional on the wire for historical reasons;
     * every rejection the server emits populates it. */
    code: z.number().optional(),
    /**
     * Whether retrying this identical op can ever succeed.
     *
     * Required, never optional: an absent key would be indistinguishable from
     * `false`, and a client that reads a terminal refusal as transient retries
     * a write the server will never accept, forever.
     */
    permanent: z.boolean(),
  }),
});
export type OpRejectedMessage = z.infer<typeof OpRejectedMessageSchema>;

// --- Batched Messages ---

/**
 * BATCH: Server sends multiple messages batched together.
 * Uses length-prefixed binary format for efficiency.
 * Format: [4 bytes: count][4 bytes: len1][msg1][4 bytes: len2][msg2]...
 */
export const BatchMessageSchema = z.object({
  type: z.literal('BATCH'),
  count: z.number(),
  data: z.instanceof(Uint8Array),
});
export type BatchMessage = z.infer<typeof BatchMessageSchema>;
