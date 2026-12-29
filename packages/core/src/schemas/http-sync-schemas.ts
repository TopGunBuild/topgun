// packages/core/src/schemas/http-sync-schemas.ts
// HTTP sync request/response schemas for stateless serverless environments
import { z } from 'zod';
import { TimestampSchema, ClientOpSchema, OpOriginFloorsSchema } from './base-schemas';
import { QueryRespPayloadSchema, QuerySubMessageSchema } from './query-schemas';
import { OpResultSchema } from './sync-schemas';

// --- HTTP Sync Request ---

/**
 * HTTP sync request body sent by the client as POST /sync.
 * Contains all context needed for a stateless request: client identity,
 * HLC state, operations to push and queries to answer.
 */
export const HttpSyncRequestSchema = z.object({
  // Client identification
  clientId: z.string(),
  // Client's current HLC for causality tracking
  clientHlc: TimestampSchema,
  // Batch of operations to push (optional)
  operations: z.array(ClientOpSchema).optional(),
  // Queries to answer once each, every one the payload of a QUERY_SUB; the
  // server takes `snapshotOnly` as true whatever it says (optional)
  queries: z.array(QuerySubMessageSchema.shape.payload).optional(),
  // Floors per own op origin (optional)
  opOriginFloors: OpOriginFloorsSchema.optional(),
});

export type HttpSyncRequest = z.infer<typeof HttpSyncRequestSchema>;

// --- HTTP Sync Response ---

/**
 * Error entry of an operation or of the whole batch of operations. A query's
 * error stands in its own item of `queryResults`.
 */
export const HttpSyncErrorSchema = z.object({
  code: z.number(),
  message: z.string(),
  context: z.string().optional(),
});
export type HttpSyncError = z.infer<typeof HttpSyncErrorSchema>;

/**
 * HTTP sync response returned by the server for POST /sync.
 * Contains the operation acknowledgment, the answers of the queries and the
 * server's current HLC for the client to use in subsequent requests.
 */
export const HttpSyncResponseSchema = z.object({
  // Server's current HLC
  serverHlc: TimestampSchema,
  // Acknowledgment of received operations
  ack: z
    .object({
      lastId: z.string(),
      results: z.array(OpResultSchema).optional(),
    })
    .optional(),
  // One answer for each query with a queryId, in the order asked, every one the
  // payload of a QUERY_RESP; a failed query has `error` and `code` in its own
  queryResults: z.array(QueryRespPayloadSchema).optional(),
  // Errors of the operations
  errors: z.array(HttpSyncErrorSchema).optional(),
});

export type HttpSyncResponse = z.infer<typeof HttpSyncResponseSchema>;
