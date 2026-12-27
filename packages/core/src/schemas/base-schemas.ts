// packages/core/src/schemas/base-schemas.ts
import { z } from 'zod';

// --- Write Concern Types ---

/**
 * Write Concern schema - defines when an operation is considered acknowledged.
 */
export const WriteConcernSchema = z.enum([
  'FIRE_AND_FORGET',
  'MEMORY',
  'APPLIED',
  'REPLICATED',
  'PERSISTED',
]);
export type WriteConcernValue = z.infer<typeof WriteConcernSchema>;

// --- Basic Types ---
export const TimestampSchema = z.object({
  millis: z.union([z.number(), z.bigint()]).transform(Number),
  counter: z.union([z.number(), z.bigint()]).transform(Number),
  nodeId: z.string(),
});
export type Timestamp = z.infer<typeof TimestampSchema>;

export const LWWRecordSchema = z.object({
  value: z.any().nullable(),
  timestamp: TimestampSchema,
  ttlMs: z.number().optional(),
});
// V is a phantom type parameter preserved for call-site type safety (e.g. LWWRecord<string>);
// the Zod schema infers the runtime shape, so V cannot be threaded through z.infer.
// eslint-disable-next-line @typescript-eslint/no-unused-vars, @typescript-eslint/no-explicit-any -- V is a phantom generic; Zod schema infers `any` for the value field since record values can be any primitive
export type LWWRecord<V = any> = z.infer<typeof LWWRecordSchema>;

export const ORMapRecordSchema = z.object({
  value: z.any(),
  timestamp: TimestampSchema,
  tag: z.string(),
  ttlMs: z.number().optional(),
});
// V is a phantom type parameter preserved for call-site type safety (e.g. ORMapRecord<string>);
// the Zod schema infers the runtime shape, so V cannot be threaded through z.infer.
// eslint-disable-next-line @typescript-eslint/no-unused-vars, @typescript-eslint/no-explicit-any -- V is a phantom generic; Zod schema infers `any` for the value field since record values can be any primitive
export type ORMapRecord<V = any> = z.infer<typeof ORMapRecordSchema>;

// --- Change Event Types ---

/**
 * Unified change event type used across query updates, search updates,
 * and cluster subscription updates.
 */
export const ChangeEventTypeSchema = z.enum(['ENTER', 'UPDATE', 'LEAVE']);
export type ChangeEventType = z.infer<typeof ChangeEventTypeSchema>;

// --- Predicate Types ---
export const PredicateOpSchema = z.enum([
  'eq',
  'neq',
  'gt',
  'gte',
  'lt',
  'lte',
  'like',
  'regex',
  'and',
  'or',
  'not',
  'in',
  'between',
  'isNull',
  'isNotNull',
  'containsAll',
  'containsAny',
  'startsWith',
  'endsWith',
]);
// Type export omitted: PredicateOp is already exported from predicate.ts

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- recursive Zod schema requires ZodType<any> because the recursive type cannot be expressed more narrowly before the schema is fully defined
export const PredicateNodeSchema: z.ZodType<any> = z.lazy(() =>
  z.object({
    op: PredicateOpSchema,
    attribute: z.string().optional(),
    value: z.any().optional(),
    children: z.array(PredicateNodeSchema).optional(),
    valueRef: z.string().optional(),
  }),
);
// Type export omitted: PredicateNode is already exported from predicate.ts

// --- Aggregation Types ---
// Mirror of the Rust `AggFunc` enum / `Aggregation` struct (core-rust base.rs).
// COUNT needs no field (it is group-level); SUM/MIN/MAX/AVG aggregate over `field`.
export const AggFuncSchema = z.enum(['count', 'sum', 'min', 'max', 'avg']);
export type AggFunc = z.infer<typeof AggFuncSchema>;

export const AggregationSchema = z.object({
  func: AggFuncSchema,
  field: z.string().optional(),
});
export type Aggregation = z.infer<typeof AggregationSchema>;

// --- Query Types ---
export const QuerySchema = z.object({
  where: z.record(z.string(), z.any()).optional(),
  predicate: PredicateNodeSchema.optional(),
  // In the order the fields count, which a record does not promise on the wire
  sort: z.array(z.object({ field: z.string(), direction: z.enum(['asc', 'desc']) })).optional(),
  limit: z.number().optional(),
  cursor: z.string().optional(), // Replaces offset for pagination
  groupBy: z.array(z.string()).optional(),
  aggregations: z.array(AggregationSchema).optional(),
});
export type Query = z.infer<typeof QuerySchema>;

// --- Client Operation Types ---
/**
 * The origin of an op: 32 lowercase hex characters naming the client engine
 * incarnation that wrote the op's row (TG-SYNC-004 (e)).
 */
export const OpOriginSchema = z.string().regex(/^[0-9a-f]{32}$/);

/**
 * Floors per own origin: every op of that origin whose id is below the floor was
 * accepted on an ack the reporting client received (TG-SYNC-004 (e)).
 */
export const OpOriginFloorsSchema = z.record(
  OpOriginSchema,
  z.number().int().nonnegative().max(Number.MAX_SAFE_INTEGER),
);

export const ClientOpSchema = z.object({
  id: z.string().optional(),
  mapName: z.string(),
  key: z.string(),
  opType: z.string().optional(),
  record: LWWRecordSchema.nullable().optional(),
  orRecord: ORMapRecordSchema.nullable().optional(),
  orTag: z.string().nullable().optional(),
  writeConcern: WriteConcernSchema.optional(),
  timeout: z.number().optional(),
  opOrigin: OpOriginSchema.optional(),
});
export type ClientOp = z.infer<typeof ClientOpSchema>;

// --- Auth Message ---
export const AuthMessageSchema = z.object({
  type: z.literal('AUTH'),
  token: z.string(),
  protocolVersion: z.number().optional(),
  // Opaque server-issued device credential presented for present-or-mint binding.
  deviceToken: z.string().optional(),
});
export type AuthMessage = z.infer<typeof AuthMessageSchema>;

/**
 * DEVICE_HELLO: Client presents a device credential for present-or-mint,
 * orthogonally to JWT AUTH. A token-less client sends this instead of an
 * empty-token AUTH (which a JWT server would AUTH_FAIL + disconnect); the JWT
 * Phase-1 loop silently drops this non-AUTH frame, so the connection survives.
 */
export const DeviceHelloMessageSchema = z.object({
  type: z.literal('DEVICE_HELLO'),
  // Absent on a first-ever presentation (server mints a fresh identity).
  deviceToken: z.string().optional(),
});
export type DeviceHelloMessage = z.infer<typeof DeviceHelloMessageSchema>;

/**
 * AUTH_REQUIRED: Server tells client that authentication is needed.
 */
export const AuthRequiredMessageSchema = z.object({
  type: z.literal('AUTH_REQUIRED'),
});
export type AuthRequiredMessage = z.infer<typeof AuthRequiredMessageSchema>;
