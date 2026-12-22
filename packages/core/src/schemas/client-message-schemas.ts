// packages/core/src/schemas/client-message-schemas.ts
import { z } from 'zod';
import {
  TimestampSchema,
  LWWRecordSchema,
  ORMapRecordSchema,
  ChangeEventTypeSchema,
} from './base-schemas';
import {
  SyncRespRootMessageSchema,
  SyncRespBucketsMessageSchema,
  SyncRespLeafMessageSchema,
  ORMapSyncRespRootSchema,
  ORMapSyncRespBucketsSchema,
  ORMapSyncRespLeafSchema,
  ORMapDiffResponseSchema,
} from './sync-schemas';

// --- Server Event Messages ---

export const ServerEventPayloadSchema = z.object({
  mapName: z.string(),
  eventType: z.enum(['PUT', 'REMOVE', 'OR_ADD', 'OR_REMOVE']),
  key: z.string(),
  record: LWWRecordSchema.optional(),
  orRecord: ORMapRecordSchema.optional(),
  orTag: z.string().optional(),
});
export type ServerEventPayload = z.infer<typeof ServerEventPayloadSchema>;

export const ServerEventMessageSchema = z.object({
  type: z.literal('SERVER_EVENT'),
  payload: ServerEventPayloadSchema,
});
export type ServerEventMessage = z.infer<typeof ServerEventMessageSchema>;

export const ServerBatchEventMessageSchema = z.object({
  type: z.literal('SERVER_BATCH_EVENT'),
  payload: z.object({
    events: z.array(ServerEventPayloadSchema),
  }),
});
export type ServerBatchEventMessage = z.infer<typeof ServerBatchEventMessageSchema>;

// --- Query Update Message ---

export const QueryUpdatePayloadSchema = z.object({
  queryId: z.string(),
  key: z.string(),
  value: z.unknown(),
  changeType: ChangeEventTypeSchema,
  /**
   * On a delta of a written key: the stamp of the write that produced it, or the
   * cover stamp of a replayed op; the highest of them on a merged frame. It
   * orders the frame against the receiver's own writes and is no record's
   * timestamp to adopt.
   */
  stamp: TimestampSchema.optional(),
});
export type QueryUpdatePayload = z.infer<typeof QueryUpdatePayloadSchema>;

export const QueryUpdateMessageSchema = z.object({
  type: z.literal('QUERY_UPDATE'),
  payload: QueryUpdatePayloadSchema,
});
export type QueryUpdateMessage = z.infer<typeof QueryUpdateMessageSchema>;

// --- GC Prune Message ---

export const GcPrunePayloadSchema = z.object({
  olderThan: TimestampSchema,
});
export type GcPrunePayload = z.infer<typeof GcPrunePayloadSchema>;

export const GcPruneMessageSchema = z.object({
  type: z.literal('GC_PRUNE'),
  payload: GcPrunePayloadSchema,
});
export type GcPruneMessage = z.infer<typeof GcPruneMessageSchema>;

// --- Auth Messages ---

export const AuthAckMessageSchema = z.object({
  type: z.literal('AUTH_ACK'),
  protocolVersion: z.number().optional(),
  userId: z.string().optional(),
  // Server-issued device identity bound to this connection.
  deviceId: z.string().optional(),
  // Freshly minted/rotated credential — present ONLY on mint/rotate, absent on plain re-bind.
  deviceToken: z.string().optional(),
});
export type AuthAckMessage = z.infer<typeof AuthAckMessageSchema>;

// DEVICE_ACK: server's reply to DEVICE_HELLO. Carries the bound deviceId and, when a
// credential was freshly minted/rotated, the new opaque deviceToken. Orthogonal to
// AUTH_ACK — a NO_AUTH connection receives a device identity here while staying
// unauthenticated (no principal).
export const DeviceAckMessageSchema = z.object({
  type: z.literal('DEVICE_ACK'),
  // Server-issued device identity bound to this connection.
  deviceId: z.string().optional(),
  // Freshly minted/rotated credential — present ONLY on mint/rotate, absent on plain re-bind.
  deviceToken: z.string().optional(),
});
export type DeviceAckMessage = z.infer<typeof DeviceAckMessageSchema>;

export const AuthFailMessageSchema = z.object({
  type: z.literal('AUTH_FAIL'),
  error: z.string().optional(),
  code: z.number().optional(),
});
export type AuthFailMessage = z.infer<typeof AuthFailMessageSchema>;

// --- Error Message ---

export const ErrorMessageSchema = z.object({
  type: z.literal('ERROR'),
  payload: z.object({
    code: z.number(),
    message: z.string(),
    details: z.unknown().optional(),
  }),
});
export type ErrorMessage = z.infer<typeof ErrorMessageSchema>;

// --- Lock Messages ---

export const LockGrantedPayloadSchema = z.object({
  requestId: z.string(),
  name: z.string(),
  fencingToken: z.number(),
});
export type LockGrantedPayload = z.infer<typeof LockGrantedPayloadSchema>;

export const LockReleasedPayloadSchema = z.object({
  requestId: z.string(),
  name: z.string(),
  success: z.boolean(),
});
export type LockReleasedPayload = z.infer<typeof LockReleasedPayloadSchema>;

// --- Lock Message Wrappers ---

export const LockGrantedMessageSchema = z.object({
  type: z.literal('LOCK_GRANTED'),
  payload: LockGrantedPayloadSchema,
});
export type LockGrantedMessage = z.infer<typeof LockGrantedMessageSchema>;

export const LockReleasedMessageSchema = z.object({
  type: z.literal('LOCK_RELEASED'),
  payload: LockReleasedPayloadSchema,
});
export type LockReleasedMessage = z.infer<typeof LockReleasedMessageSchema>;

// --- Sync Reset Message ---

export const SyncResetRequiredPayloadSchema = z.object({
  mapName: z.string(),
  reason: z.string(),
});
export type SyncResetRequiredPayload = z.infer<typeof SyncResetRequiredPayloadSchema>;

export const SyncResetRequiredMessageSchema = z.object({
  type: z.literal('SYNC_RESET_REQUIRED'),
  payload: SyncResetRequiredPayloadSchema,
});
export type SyncResetRequiredMessage = z.infer<typeof SyncResetRequiredMessageSchema>;

// --- Payload Types from Existing Sync Schemas ---

export type SyncRespRootPayload = z.infer<typeof SyncRespRootMessageSchema>['payload'];
export type SyncRespBucketsPayload = z.infer<typeof SyncRespBucketsMessageSchema>['payload'];
export type SyncRespLeafPayload = z.infer<typeof SyncRespLeafMessageSchema>['payload'];

export type ORMapSyncRespRootPayload = z.infer<typeof ORMapSyncRespRootSchema>['payload'];
export type ORMapSyncRespBucketsPayload = z.infer<typeof ORMapSyncRespBucketsSchema>['payload'];
export type ORMapSyncRespLeafPayload = z.infer<typeof ORMapSyncRespLeafSchema>['payload'];
export type ORMapDiffResponsePayload = z.infer<typeof ORMapDiffResponseSchema>['payload'];
