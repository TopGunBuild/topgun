import { HLC, LWWMap, ORMap, deserialize } from '@topgunbuild/core';
import type { SearchOptions } from '@topgunbuild/core';
import type {
  LWWRecord,
  ORMapRecord,
  PNCounterState,
  Timestamp,
  WriteRejection,
} from '@topgunbuild/core';
import type {
  AuthFailMessage,
  AuthMessage,
  AuthAckMessage,
  DeviceHelloMessage,
  DeviceAckMessage,
  OpAckMessage,
  OpRejectedMessage,
  ErrorMessage,
  QueryRespMessage,
  QueryUpdateMessage,
  ServerEventMessage,
  ServerBatchEventMessage,
  BatchMessage,
} from '@topgunbuild/core';
import type { IStorageAdapter, StorageMutation } from './IStorageAdapter';
import { QueryHandle } from './QueryHandle';
import type { QueryFilter } from './QueryHandle';
import { TopicHandle } from './TopicHandle';
import { logger } from './utils/logger';
import { together } from './utils/together';
import { deleteOpRows } from './utils/deleteOpRows';
import { EngineStorage } from './utils/engineStorage';
import { unrefTimer } from './utils/unrefTimer';
import { decodeJwtExp } from './utils/jwtExp';
import { isRestorableOpMapName } from './utils/mapName';
import {
  bucketEntry,
  listEntry,
  OrMapStorage,
  storedOrMapNames,
  TOMBSTONES,
  touchedEntries,
} from './utils/orMapStorage';
import type { Entry, StoreListing } from './utils/orMapStorage';
import { SyncStateMachine, StateChangeEvent } from './SyncStateMachine';
import { SyncState } from './SyncState';
import type {
  BackpressureConfig,
  BackpressureStatus,
  BackpressureThresholdEvent,
  OperationDroppedEvent,
} from './BackpressureConfig';
import { DEFAULT_BACKPRESSURE_CONFIG } from './BackpressureConfig';
import type { IConnectionProvider } from './types';
import { AuthRequiredError } from './errors/AuthRequiredError';
import { RecordSyncStateTracker } from './RecordSyncState';
import {
  WriteRejectionEmitter,
  writeRejectionCauseFromCode,
  type WriteRejectionListener,
} from './WriteRejectionEmitter';
import {
  WebSocketManager,
  BackpressureController,
  QueryManager,
  TopicManager,
  LockManager,
  WriteConcernManager,
  CounterManager,
  SearchClient,
  SqlClient,
  VectorSearchClient,
  HybridSearchClient,
  MerkleSyncHandler,
  ORMapSyncHandler,
  MessageRouter,
  registerClientMessageHandlers,
} from './sync';
import type { CounterListener } from './sync/types';
import { OpOrigins } from './sync/OpOrigins';
import { MAX_OP_BYTES, orderSlot } from './sync/opFrames';
import { OutgoingOps } from './sync/OutgoingOps';
import type { LockLease } from './sync/types';
import type {
  SearchResult,
  SqlQueryResult,
  VectorSearchClientOptions,
  VectorSearchClientResult,
  HybridSearchClientOptions,
  HybridSearchClientResult,
  IMessageRouter,
  LiveSearchSubscription,
} from './sync';

// Re-export SearchResult and SqlQueryResult from sync module for backwards compatibility
export type { SearchResult, SqlQueryResult } from './sync';

export interface OpLogEntry {
  id: string; // Unique ID for the operation
  mapName: string;
  opType: 'PUT' | 'REMOVE' | 'OR_ADD' | 'OR_REMOVE';
  key: string;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- op log entries hold records with unknown value type; type is determined by the map the entry belongs to
  record?: LWWRecord<any>; // LWW Put/Remove (Remove has null value)
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- ORMapRecord value type erased in the op log; maps use their own generic at runtime
  orRecord?: ORMapRecord<any>; // ORMap Add
  orTag?: string; // ORMap Remove (Tombstone tag)
  timestamp: Timestamp; // HLC timestamp of the operation
  synced: boolean; // True if this operation has been successfully pushed to the server
  /**
   * True once the server has permanently refused this operation.
   *
   * Sticky and terminal: it is set on the same object the op log holds, so an
   * in-flight {@link SyncEngine.waitForOpSynced} — which captures the entry by
   * reference — observes the refusal, and no acknowledgement path may ever mark
   * a flagged entry synced (TG-SYNC-002). It is the second, independent line of
   * defence behind the wire-level guarantee that a refusal is sent before any
   * acknowledgement that excludes the refused op.
   */
  rejected?: boolean;
  /**
   * The origin of the engine that wrote this row (32 lowercase hex), set when the
   * row is built and kept for its life: a resend, by this engine or by another
   * on the same store, carries the origin of the row (TG-SYNC-004 (e)). Absent
   * on rows written before origins existed, or by an engine without a
   * randomness source; such an op is sent without one.
   */
  opOrigin?: string;
}

/**
 * What the client remembers about a write the server permanently refused.
 *
 * Held in a bounded, session-scoped registry so that a confirmation asked for
 * *after* the op was retired is still answered honestly. Retirement removes the
 * op, and an absent op would otherwise take the "acked and compacted" fast path
 * in {@link SyncEngine.waitForOpSynced} and report a refused write as synced.
 *
 * `mapName` and `key` are optional because a refusal can name an op the client
 * no longer holds (evicted by drop-oldest backpressure, or the op log cleared
 * and rebuilt on reconnect). The refusal is still true and is still recorded;
 * only its target cannot be recovered from an op that is gone.
 */
export interface RejectedOpRecord {
  mapName?: string;
  key?: string;
  /** Human-readable reason, as sent by the server. */
  reason: string;
  /** Machine-readable code, where the server sent one. */
  code?: number;
}

export interface HeartbeatConfig {
  intervalMs: number; // Default: 5000 (5 seconds)
  timeoutMs: number; // Default: 15000 (15 seconds)
  enabled: boolean; // Default: true
}

export interface BackoffConfig {
  /** Initial delay in milliseconds (default: 1000) */
  initialDelayMs: number;
  /** Maximum delay in milliseconds (default: 30000) */
  maxDelayMs: number;
  /** Multiplier for exponential backoff (default: 2) */
  multiplier: number;
  /** Whether to add random jitter to delay (default: true) */
  jitter: boolean;
  /**
   * Maximum number of reconnect attempts before giving up (default: Infinity).
   * With the default, transient/network outages are retried indefinitely at the
   * capped backoff interval (the offline-first contract). Set a finite number for
   * a bounded policy: on exhaustion the engine transitions to SyncState.ERROR and
   * fires onConnectionStateChange with the terminal state — it does NOT retry
   * forever and does NOT fail silently.
   */
  maxRetries: number;
}

export interface TopicQueueConfig {
  /** Maximum queued topic messages when offline (default: 100) */
  maxSize: number;
  /** Strategy when queue is full: 'drop-oldest' | 'drop-newest' (default: 'drop-oldest') */
  strategy: 'drop-oldest' | 'drop-newest';
}

const DEFAULT_TOPIC_QUEUE_CONFIG: TopicQueueConfig = {
  maxSize: 100,
  strategy: 'drop-oldest',
};

export interface SyncEngineConfig {
  nodeId: string;
  /** Connection provider for WebSocket connections */
  connectionProvider: IConnectionProvider;
  storageAdapter: IStorageAdapter;
  reconnectInterval?: number;
  heartbeat?: Partial<HeartbeatConfig>;
  backoff?: Partial<BackoffConfig>;
  backpressure?: Partial<BackpressureConfig>;
  /** Configuration for offline topic message queue */
  topicQueue?: Partial<TopicQueueConfig>;
  /**
   * Invoked when the server sends AUTH_REQUIRED but no token / token provider
   * is configured. Without this hook the client parks in AUTHENTICATING forever
   * with only an info-level log line; the callback lets integrators detect and
   * react (prompt for login, call setAuthToken, etc.).
   */
  onAuthRequired?: (error: AuthRequiredError) => void;
}

// NOTE: reconnect/backoff defaults live in ONE place — SingleServerProvider's
// DEFAULT_CONFIG (the component that actually executes reconnect). SyncEngine no
// longer keeps a parallel BackoffConfig; `config.backoff` is mapped straight to the
// connection provider in TopGunClient. This avoids the "two sources of truth, one
// dead" trap where editing the wrong half changed nothing.

/**
 * Extracts the server epoch a pushed event confirms, for the confirmed-apply cursor.
 *
 * Forward-compatible with the prune-wiring epoch stamping: the server does not yet
 * stamp an `epoch` on live delta events, so this returns 0 today (a zero epoch is
 * dropped by `applyMapCoverage`, so the push path is inert until the wire stamps
 * one). `handleServerEvent`/`handleServerBatchEvent` route this value through
 * `applyMapCoverage(mapName, epoch)` — the cross-map min-barrier — NEVER through
 * `emitConfirmedApply` directly, so when epoch stamping on push events lands, a
 * single map's live event cannot license a device-wide ACK past a tombstone some
 * OTHER held map has not received.
 */
function epochOfServerEvent(payload: unknown): number {
  const epoch = (payload as { epoch?: unknown } | null)?.epoch;
  return typeof epoch === 'number' && Number.isFinite(epoch) && epoch > 0 ? epoch : 0;
}

// Eager per-OR-Map existence marker. Written at the FIRST durable OR-state write
// for a map (both the local-write commit AND the server-origin persist helpers),
// so the covering-epoch held-set snapshot can discover EVERY persisted OR-Map —
// including an add-only map that never wrote a `:tombstones` meta-key. Without
// this, a lazily-opened add-only store is invisible to the snapshot and the
// device ACK can advance past its un-received tombstones (the cross-map
// resurrection vector). See `computeHeldOrMapNames` / `ensureOrMapMarker`.
const orMapMarkerKey = (mapName: string): string => `__sys__:${mapName}:ormap`;
// Set ONCE after the legacy-store backfill scan succeeds. Its ABSENCE forces the
// backfill to (re-)run inside `computeHeldOrMapNames`; a scan failure leaves it
// unset so the next connection retries — and the throw fail-closes this
// connection's ACKs. Deliberately NOT of the form `__sys__:*:ormap|tombstones`
// so it is never matched as a held-map name by the enumeration regex.
const ORMAP_BACKFILL_DONE_KEY = '__sys__:ormapBackfillDone';

/** The least time between two floors frames sent because a floor rose. */
const FLOORS_INTERVAL_MS = 1_000;
/** How long the server may take to answer an AUTH: as long as the heartbeat waits for it. */
const AUTH_ANSWER_TIMEOUT_MS = 15_000;
/** The longest delay setTimeout honours; a longer one runs at once. */
export const MAX_TIMER_MS = 2 ** 31 - 1;
/** `AUTH_FAIL.code` of a token the server refused as expired (TG-AUTH-001). */
const AUTH_FAIL_TOKEN_EXPIRED = 4401;
/** `AUTH_FAIL.code` of an in-band token that names another principal than the socket's. */
const AUTH_FAIL_PRINCIPAL_CHANGED = 4409;
export class SyncEngine {
  private readonly nodeId: string;
  /** @internal The storage as everything that works for the engine sees it. */
  readonly storage: EngineStorage;
  private readonly hlc: HLC;
  private readonly stateMachine: SyncStateMachine;
  private readonly heartbeatConfig: HeartbeatConfig;

  // WebSocketManager handles all connection/websocket operations
  private readonly webSocketManager: WebSocketManager;

  // QueryManager handles all query operations
  private readonly queryManager: QueryManager;

  // TopicManager handles all topic (pub/sub) operations
  private readonly topicManager: TopicManager;

  // LockManager handles distributed lock operations
  private readonly lockManager: LockManager;

  // WriteConcernManager handles write concern tracking
  private readonly writeConcernManager: WriteConcernManager;

  // CounterManager handles PN counter operations
  private readonly counterManager: CounterManager;

  // SearchClient handles full-text search operations
  private readonly searchClient: SearchClient;

  // SqlClient handles server-side SQL query execution via DataFusion
  private readonly sqlClient: SqlClient;

  // VectorSearchClient handles ANN vector search requests
  private readonly vectorSearchClient: VectorSearchClient;

  // HybridSearchClient handles tri-hybrid RRF search requests
  private readonly hybridSearchClient: HybridSearchClient;

  // MerkleSyncHandler handles LWWMap sync protocol messages
  private readonly merkleSyncHandler: MerkleSyncHandler;

  // ORMapSyncHandler handles ORMap sync protocol messages
  private readonly orMapSyncHandler: ORMapSyncHandler;
  /**
   * Raised each time the connection is lost. An async sync path reads it before
   * it first awaits and again afterwards: if it moved, the connection the path
   * started on is gone and it must send nothing on the one that replaced it.
   */
  private connectionGeneration = 0;

  /**
   * The 1 s expiry prune over every open LWW map (TG-TTL-002). Started when the
   * first LWW map is registered, so an engine with nothing to prune keeps no
   * timer; it runs with or without a connection, because pruning sends nothing.
   */
  private pruneTimer: ReturnType<typeof setInterval> | null = null;
  private closed = false;
  /**
   * Expiry prunes run one after another: a prune awaited before a root is read
   * must not overtake a timer run whose storage removals are still pending, or
   * the root would count a key as gone that a reload would bring back.
   */
  private pruneQueue: Promise<void> = Promise.resolve();
  private pruneRunsQueued = 0;

  // MessageRouter handles type-based message routing
  private readonly messageRouter: IMessageRouter;

  /**
   * How many terminal refusals the rejection registry retains before evicting
   * the oldest. A client reconnecting after a long offline period can have its
   * whole queue refused at once, so the registry must not grow with the refusal
   * stream.
   */
  private static readonly REJECTED_OPS_REGISTRY_LIMIT = 1000;

  /**
   * How long after a send an op that got no verdict is sent again on the same
   * connection: 10 s after its first send, then 20 s, 40 s and every 60 s. No
   * frame names the batch an ERROR answers, and an ack can be lost or ignored
   * (TG-SYNC-004), so the elapsed time is the only signal that a send went
   * unanswered. The backoff bounds what a slow but live server receives again.
   */
  private static readonly RESEND_DELAYS_MS = [10_000, 20_000, 40_000, 60_000];

  /**
   * When each op was last handed to the transport, on which connection, and how many
   * times on that connection before. Kept beside the op, not on it: the op object is the
   * wire payload and the stored row, so a field there would travel and could be
   * persisted. An entry dies with its op object.
   */
  private onWireMarks = new WeakMap<
    OpLogEntry,
    { generation: number; sentAt: number; attempt: number }
  >();
  /** The one resend timer, and the monotonic time it is due at. */
  private resendTimer: ReturnType<typeof setTimeout> | null = null;
  private resendDueAt = Infinity;
  /** Registry size after the last prune; a flush prunes once it has more than doubled. */
  private inFlightBatchesAfterPrune = 0;

  /** The op log, and which of its ops may be sent next. It alone changes either. */
  private readonly outgoing = new OutgoingOps();
  /** The op log for those who read it. */
  private readonly opLog = this.outgoing.log;
  /**
   * The origin new rows carry, and the floor of each origin this engine minted
   * (TG-SYNC-004 (e)). A floor goes to the server in a floors frame: an
   * OP_BATCH with no ops, which every server answers with nothing.
   */
  private readonly opOrigins = new OpOrigins(() => this.onFloorRise());
  /** Set by every opened socket; its first admission sends every floor once. */
  private floorsOwed = false;
  /** A floor rose since the last floors frame. */
  private floorsDirty = false;
  private floorsTimer: ReturnType<typeof setTimeout> | null = null;
  private floorsSentAt = -Infinity;
  /** Latch: that ops go out without an origin is said once per engine. */
  private noOriginWarned = false;
  /**
   * The batches handed to the transport, oldest first (Map iteration is
   * insertion-ordered): the id of a batch's LAST op, as sent, mapped to the ids
   * of all its ops.
   *
   * It exists because an OP_ACK without `results` names one id and nothing else,
   * and an id alone does not say which ops the server gave a verdict on
   * (TG-SYNC-004). Reading it as "everything up to this id" retires ops that
   * travelled in another frame, or in none: a released server answers frames
   * that are not batches at all with the same message type and a frame counter
   * in `lastId`. Such an ack therefore retires only the ops of a batch that was
   * really sent under that id.
   *
   * "In flight" names the entries, not a connection. An entry outlives the
   * connection its batch was sent on, because a provider can re-send a batch by
   * itself after a failed request and deliver its ack with no new
   * authentication and no new flush in between; forgetting the batch at that
   * point would leave the ack unmatched and the ops pending for the rest of the
   * session. Keeping it costs no safety: a batch re-sent under an id already
   * registered is recorded as the intersection with what is stored.
   *
   * Every entry contains its own key. Members other than the key are removed
   * only by the prune, when they can no longer be sent or a newer entry holds
   * them, which narrows what an ack retires and never widens it. There is no
   * eviction: the registry is bounded by the pending op log (at most two entries
   * and four ids per pending op after a prune).
   */
  private inFlightBatches: Map<string, Set<string>> = new Map();
  /** Latch: a provider that sends batches without reporting them is named once per engine. */
  private unreportedBatchesWarned = false;
  /**
   * Terminal refusals observed in this session, oldest first (Map iteration is
   * insertion-ordered), capped at {@link SyncEngine.REJECTED_OPS_REGISTRY_LIMIT}.
   */
  private rejectedOps: Map<string, RejectedOpRecord> = new Map();
  /**
   * Fan-out for the application-facing refusal event. Deliberately separate
   * from the registry above: the registry answers a later `confirmWrite` and is
   * bounded because it stores, the emitter stores nothing at all.
   */
  private readonly writeRejectionEmitter = new WriteRejectionEmitter();
  /**
   * Ids of the op-log rows that have a verdict (accepted, permanently refused,
   * dropped) and no confirmed delete. An id enters in the same synchronous step
   * as its verdict and leaves only when the adapter call that deleted its row has
   * resolved (TG-SYNC-004).
   */
  private retiring: Set<string> = new Set();
  /** One delete at a time: ids that arrive while it runs go together in the next one. */
  private retireInFlight = false;
  /** Set by `close()` while a delete runs: one last attempt follows it either way. */
  private lastRetireAttemptDue = false;
  private retireTimer: ReturnType<typeof setTimeout> | null = null;
  /** Failed deletes in a row; the index into the retry schedule. */
  private failedRetireAttempts = 0;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- maps registry holds heterogeneous LWWMap and ORMap instances; value types differ per map name
  private maps: Map<string, LWWMap<any, any> | ORMap<any, any>> = new Map();
  /** The one writer of OR-Map storage entries (TG-SYNC-004 (g)). */
  private readonly orMapStorage: OrMapStorage;
  /**
   * LWW PUTs and REMOVEs whose `recordOperation` has started but whose op is
   * not in the op log yet, one entry per call (with the record stamp), keyed by
   * `inFlightPutSlot`. The local write has already changed memory, so such an
   * op is pending even though the op log does not show it.
   */
  private readonly inFlightLww: Map<string, Array<{ put: boolean; stamp: Timestamp }>> = new Map();
  /**
   * Server LWW records of keys with a pending op, keyed by `inFlightPutSlot`
   * (TG-LWW-002). Memory and storage keep the local write while the key is
   * pending; when it stops being pending the highest of `server` (events, walk
   * leaves) and `own` (the server's records of the key's own acked ops) is
   * adopted. `removeSeen`: a server REMOVE event reached the key while it was
   * pending, and an own record counts only for the key's latest local op.
   * In memory only; cleared on a new connection generation.
   */
  private readonly lwwHeld: Map<
    string,
    { server?: LWWRecord<unknown>; own?: LWWRecord<unknown>; removeSeen: boolean }
  > = new Map();
  /**
   * Keys whose last pending op was acknowledged with no stamp (a replay,
   * TG-SYNC-005, or a server that sends none) and no held record: the client
   * does not know the server's stamp, so the next stamped server record of the
   * key is adopted whatever its stamp. Kept across connections: the op was applied.
   */
  private readonly lwwUnconfirmed: Set<string> = new Set();
  /** The id of the last LWW op that reached the op log for a key, until the key settles. */
  private readonly lwwLatestOp: Map<string, string> = new Map();
  /**
   * Frames of the current connection that carried an op and have no answer
   * yet, per op id. An op acknowledged while another of its frames is
   * unanswered keeps its record in `lwwKeptAcked`, so that frame's late stamp
   * entry can still be placed by its stamp.
   */
  private readonly unansweredSends: Map<string, number> = new Map();
  private readonly lwwKeptAcked: Map<
    string,
    { mapName: string; key: string; opType: 'PUT' | 'REMOVE'; record?: LWWRecord<unknown> }
  > = new Map();
  /**
   * Keys a server REMOVE forgot while the map's restore from storage runs; an
   * entry exists only for the duration of that restore (TG-LWW-001).
   */
  private readonly lwwRestoreForgotten: Map<string, Set<string>> = new Map();
  /** The end of each restore that runs, whatever its outcome. */
  private readonly lwwRestores = new Map<string, { ended: Promise<void>; end: () => void }>();
  /**
   * The read of the stored ops has answered or failed. Until then no op is sent:
   * the server orders writes by arrival, so an op of this session sent before an
   * earlier one of its key would lose to it on every device (TG-SYNC-004 (f)).
   */
  private opLogRead = false;
  /** Ends with the read of the stored ops, answered or failed, and what follows it. */
  private readonly opLogSettled: Promise<void>;
  private opLogReadTimer: ReturnType<typeof setTimeout> | null = null;
  /** Latch: a read of the stored ops that does not answer is reported once per engine. */
  private opLogReadReported = false;
  private static readonly OP_LOG_READ_REPORT_MS = 30_000;
  private lastSyncTimestamp: number = 0;
  // Highest server epoch this client has confirmed to the server via CLIENT_APPLY_ACK.
  // The confirmed-apply cursor is cumulative-monotonic: a non-advancing epoch is never
  // re-sent. Distinct from lastSyncTimestamp (a delta-sync optimization hint) — this is
  // the apply-not-receive confirmation the server's per-device causal frontier reads.
  private lastAckedEpoch: number = 0;
  // Per-OR-Map coverage: highest covering epoch durably applied for that map on
  // THIS connection. The device-wide CLIENT_APPLY_ACK is gated by the MIN across
  // `heldOrMapNames` (never a single map's own coverage) — the cross-map
  // covering-epoch ACK-inflation fix. Reset every connection in startMerkleSync.
  private orMapCoverage: Map<string, number> = new Map();
  /**
   * The maps this connection sent a sync init for: each open map gets one per connection
   * (TG-SYNC-006). A map enters in the step that hands its init over. Cleared when the
   * connection is lost, not by the sync start, which runs after a listener of the
   * admission may have opened a map.
   */
  private readonly askedMaps = new Set<
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- as in the registry of the maps
    LWWMap<any, any> | ORMap<any, any>
  >();
  /** The sync requests the server named as failed on this connection, each with its repeat. */
  private readonly failedSyncs = new Map<string, () => void>();
  private syncRepeatTimer: ReturnType<typeof setTimeout> | undefined;
  private syncRepeatMs = SYNC_REPEAT_MIN_MS;
  /** The maps whose sync the server refused for good: each is reported once. */
  private readonly refusedSyncMaps = new Set<string>();
  // Consistent snapshot of every OR-Map this device holds locally (open
  // instances UNION persisted-but-not-yet-opened stores), taken ONCE per
  // connection in startMerkleSync BEFORE any covering-epoch ACK can fire. `null`
  // from the loss of a connection until the next one has read it — applyMapCoverage
  // treats that (and an empty snapshot) as "nothing to confirm coverage over" and
  // never ACKs, and no OR-Map is asked for meanwhile.
  private heldOrMapNames: Set<string> | null = null;
  // Fail-closed marker: true when this connection's held-set enumeration FAILED
  // (storage adapter error). While set, applyMapCoverage never emits an ACK — a
  // partial held-set (in-memory maps only, persisted stores unknown) would run
  // the min-barrier over an incomplete universe, which is the exact cross-map
  // ACK-inflation hole reopened through a different door. Reset per connection.
  private heldSetIncomplete = false;
  // De-noises the fail-closed path: warn once per connection, not per apply.
  private heldSetIncompleteWarned = false;
  // Once-per-SESSION guard for the eager `:ormap` existence marker: names whose
  // marker we have already ensured this process lifetime. The marker is durable,
  // so re-ensuring after a restart is a harmless idempotent setMeta; this Set
  // just keeps the common OR-write path from issuing a redundant marker write on
  // every add/remove. NOT reset per connection (the durable marker outlives a
  // reconnect).
  private markedOrMaps: Set<string> = new Set();
  private authToken: string | null = null;
  private tokenProvider: (() => Promise<string | null>) | null = null;
  private onAuthRequired: ((error: AuthRequiredError) => void) | null = null;

  /**
   * Raised by every setAuthToken / setTokenProvider. A provider call reads it
   * before it awaits and again afterwards, together with the connection
   * generation: if either moved, the credentials or the socket it was fetched
   * for are gone, and its token must not be sent on whatever replaced them.
   */
  private credentialEpoch = 0;
  /**
   * The handshake AUTH of the current socket: started (the provider may still
   * be pending) or sent. One handshake AUTH per socket: the server reads a
   * second one as an in-band refresh, and a provider that answers the two
   * calls with different principals would have the socket closed at once.
   */
  private handshakeAuth: 'none' | 'pending' | 'sent' = 'none';
  /**
   * Set when the auth-optional completion of a token-less open was skipped
   * because a handshake provider call was pending: if that call then sends
   * nothing, the completion is owed.
   */
  private authOptionalOwed = false;
  /** Runs from the handshake AUTH to its answer or the end of the connection. */
  private authAnswerTimer?: ReturnType<typeof setTimeout>;
  /** The token of the handshake AUTH sent on the current socket. */
  private handshakeToken: string | null = null;
  /**
   * The token the server last admitted this socket with: its handshake token,
   * then each refresh token it acknowledged. An expiry refusal is charged to
   * it, never to a refresh token the server has not acknowledged.
   */
  private admittedToken: string | null = null;
  /** The token the server refused as expired, and its unverified `exp`. */
  private expiredToken: { token: string; exp: number | null } | null = null;
  private refreshTimer: ReturnType<typeof setTimeout> | null = null;
  /** The refresh AUTH awaiting its AUTH_ACK on this socket, with its timeout. */
  private refreshInFlight: { token: string; timer: ReturnType<typeof setTimeout> } | null = null;
  /**
   * Set when a refresh got no answer: a server that drops in-band AUTH would
   * otherwise be sent one refresh after another for the same token.
   */
  private refreshStopped = false;
  /**
   * The socketless provider loop that runs after an expiry refusal while the
   * provider returns a token the server already refused as expired.
   */
  private expiryRecoveryTimer: ReturnType<typeof setTimeout> | null = null;
  private expiryRecoveryAttempt = 0;
  private expiryRecoveryActive = false;
  private readonly REFRESH_FLOOR_MS = 30_000;
  private readonly REFRESH_LEAD_MS = 60_000;
  private readonly REFRESH_TIMEOUT_MS = 10_000;
  private readonly EXPIRY_RECOVERY_BASE_MS = 1_000;
  private readonly EXPIRY_RECOVERY_MAX_MS = 30_000;

  // Server-issued device identity. The deviceToken is an opaque credential the
  // client presents on AUTH so the server can rebind the same device identity
  // across reconnects/restarts; the server returns (and may rotate) it on
  // AUTH_ACK. Both are persisted durably via the storage adapter's meta store so
  // they survive process restarts. The token is opaque — never parsed by the client.
  private deviceToken: string | null = null;
  private deviceId: string | null = null;
  /**
   * Resolves when the persisted credential is read, or the wait for it is over: a
   * storage that opens slowly must not hold back the login. One wait per engine, so
   * a later connection does not wait again.
   */
  private readonly deviceCredentialReady: Promise<void>;
  private static readonly DEVICE_CREDENTIAL_WAIT_MS = 2_000;
  // True while a token-less DEVICE_HELLO awaits its DEVICE_ACK. Used to infer a legacy
  // (pre-device-identity) server: any non-DEVICE_ACK message (or the grace timeout)
  // while this is set means proceed auth-optional without a deviceId.
  private deviceAckPending = false;

  // Grace timer: gives the server a bounded window to send AUTH_REQUIRED after WS open.
  // If AUTH_REQUIRED arrives, the timer is cancelled and existing auth behaviour runs.
  // If the window expires without AUTH_REQUIRED, the auth-optional fast-path fires.
  private authRequiredGraceTimer: ReturnType<typeof setTimeout> | null = null;
  private readonly AUTH_REQUIRED_GRACE_MS = 500;

  // BackpressureController handles all backpressure operations
  private readonly backpressureConfig: BackpressureConfig;
  private readonly backpressureController: BackpressureController;

  // Per-record sync-state tracker — projects opLog mutations + connection
  // state + writes the server refused into a four-state tag per (mapName, key).
  private readonly recordSyncStateTracker: RecordSyncStateTracker;

  constructor(config: SyncEngineConfig) {
    // Validate config: connectionProvider is required
    if (!config.connectionProvider) {
      throw new Error('SyncEngine requires connectionProvider');
    }

    this.nodeId = config.nodeId;
    this.onAuthRequired = config.onAuthRequired ?? null;
    this.hlc = new HLC(this.nodeId);
    // The arguments are checked, and every later call to the adapter finds it opening.
    this.storage = new EngineStorage(config.storageAdapter);
    this.orMapStorage = new OrMapStorage({
      storage: this.storage,
      getMap: (name) => this.maps.get(name),
      pendingOps: (name) => this.pendingOrOps(name),
      ensureMarker: (name) => this.ensureOrMapMarker(name),
      storageIsOpen: () => this.storage.isOpen,
      onStored: (name, epoch) => this.applyMapCoverage(name, epoch),
    });

    // Initialize state machine
    this.stateMachine = new SyncStateMachine();

    // Initialize heartbeat config with defaults
    this.heartbeatConfig = {
      intervalMs: config.heartbeat?.intervalMs ?? 5000,
      timeoutMs: config.heartbeat?.timeoutMs ?? 15000,
      enabled: config.heartbeat?.enabled ?? true,
    };

    // Merge backpressure config with defaults
    this.backpressureConfig = {
      ...DEFAULT_BACKPRESSURE_CONFIG,
      ...config.backpressure,
    };

    // Initialize BackpressureController with shared opLog reference
    this.backpressureController = new BackpressureController({
      config: this.backpressureConfig,
      opLog: this.opLog, // Pass reference, not copy
      // Durable drop: when drop-oldest evicts an unsynced op from the in-memory opLog, also
      // delete it from storage so it cannot resurrect on the next reload (memory/disk agree).
      onOpDropped: (op: OpLogEntry) => {
        this.outgoing.dropped(op);
        this.opOrigins.notAccepted(op.id);
        this.retireRows([op.id]);
        this.queryManager.ownWriteRefused(op.id);
        // The server may or may not have the dropped op, so a key it leaves not
        // pending settles like a stampless acknowledgement (TG-LWW-002).
        if (
          (op.opType === 'PUT' || op.opType === 'REMOVE') &&
          !this.isLwwPending(op.mapName, op.key)
        ) {
          const writes = new Map<string, unknown>();
          this.settleLwwKey(op.mapName, op.key, writes, true);
          this.persistAdopted(writes);
        }
      },
    });

    // Merge topic queue config with defaults to ensure consistent backpressure behavior
    const topicQueueConfig: TopicQueueConfig = {
      ...DEFAULT_TOPIC_QUEUE_CONFIG,
      ...config.topicQueue,
    };

    // Initialize WebSocketManager with callbacks to SyncEngine
    this.webSocketManager = new WebSocketManager({
      connectionProvider: config.connectionProvider,
      stateMachine: this.stateMachine,
      heartbeatConfig: this.heartbeatConfig,
      onMessage: (msg) => this.handleServerMessage(msg),
      onConnected: () => this.handleConnectionEstablished(),
      onDisconnected: () => this.handleConnectionLost(),
      // No onReconnected: re-arm + auth for both initial and reconnect is driven
      // once by handleConnectionEstablished (provider 'connected'), which fires on
      // every opened socket. A separate reconnect auth path double-sent AUTH (F7).
    });

    // Initialize QueryManager with callbacks
    this.queryManager = new QueryManager({
      storageAdapter: this.storage,
      sendMessage: (msg, key) => this.webSocketManager.sendMessage(msg, key),
      isAuthenticated: () => this.isAuthenticated(),
    });

    // Initialize TopicManager with callbacks
    this.topicManager = new TopicManager({
      topicQueueConfig,
      sendMessage: (msg, key) => this.webSocketManager.sendMessage(msg, key),
      isAuthenticated: () => this.isAuthenticated(),
    });

    // Initialize LockManager with callbacks
    this.lockManager = new LockManager({
      sendMessage: (msg, key) => this.webSocketManager.sendMessage(msg, key),
      isAuthenticated: () => this.isAuthenticated(),
      isOnline: () => this.isOnline(),
    });

    // Initialize WriteConcernManager for distributed PN counter operations
    this.writeConcernManager = new WriteConcernManager({
      defaultTimeout: 5000,
    });

    // Initialize CounterManager for distributed PN counter operations
    this.counterManager = new CounterManager({
      sendMessage: (msg) => this.sendMessage(msg),
      isAuthenticated: () => this.isAuthenticated(),
    });

    // Initialize SearchClient for full-text search operations
    this.searchClient = new SearchClient({
      sendMessage: (msg) => this.sendMessage(msg),
      isAuthenticated: () => this.isAuthenticated(),
    });

    // Initialize SqlClient for server-side SQL query execution
    this.sqlClient = new SqlClient({
      sendMessage: (msg) => this.sendMessage(msg),
      isAuthenticated: () => this.isAuthenticated(),
    });

    // Initialize VectorSearchClient for ANN vector search requests
    this.vectorSearchClient = new VectorSearchClient({
      sendMessage: (msg) => this.sendMessage(msg),
      isAuthenticated: () => this.isAuthenticated(),
    });

    // Initialize HybridSearchClient for tri-hybrid RRF search requests
    this.hybridSearchClient = new HybridSearchClient({
      sendMessage: (msg) => this.sendMessage(msg),
      isAuthenticated: () => this.isAuthenticated(),
    });

    // Initialize MerkleSyncHandler for LWWMap sync protocol
    this.merkleSyncHandler = new MerkleSyncHandler({
      getMap: (name) => this.maps.get(name),
      sendMessage: (msg, key) => this.webSocketManager.sendMessage(msg, key),
      applyServerLwwRecords: (name, records) => this.applyServerLwwRecords(name, records),
      hlc: this.hlc,
      onTimestampUpdate: async (ts) => {
        this.hlc.update(ts);
        this.lastSyncTimestamp = ts.millis;
        await this.saveOpLog();
      },
      resetMap: (name) => this.resetMap(name),
      pruneExpired: (name) => this.enqueueExpiryPrune(name),
      restored: (name) => this.lwwRestored(name),
    });

    // Initialize ORMapSyncHandler for ORMap sync protocol
    this.orMapSyncHandler = new ORMapSyncHandler({
      getMap: (name) => this.maps.get(name),
      sendMessage: (msg, key) => this.webSocketManager.sendMessage(msg, key),
      hlc: this.hlc,
      onTimestampUpdate: async (ts) => {
        this.hlc.update(ts);
        this.lastSyncTimestamp = ts.millis;
        await this.saveOpLog();
      },
      // Persist server-origin ORMap merges (merkle leaf + diff) so they survive offline
      // reload.
      persistKey: (name, key) => this.persistOrMap(name, [listEntry(key)]),
      persistTombstones: (name) => this.persistOrMap(name, [TOMBSTONES]),
      getPendingRemoveTagsByKey: (name) => this.getPendingRemoveTagsByKey(name),
      isPending: (slot) => this.outgoing.isPending(slot),
      persistKeyTombstones: (name, keys) => this.persistOrMap(name, Array.from(keys, bucketEntry)),
      // Fold this map's covering epoch into the device-wide MIN across every
      // held OR-Map (see applyMapCoverage) AFTER its data is durably applied
      // (including on an empty diff), so the server's per-device cursor advances
      // only once every held map has proven delivery — never off a single map's
      // sync completion.
      onCoveringEpochApplied: (mapName, epoch) => this.applyMapCoverage(mapName, epoch),
      // Authoritative full-snapshot REPLACE resync for a forgotten/regressed client:
      // drop the local OR-Map state from before the init, then pull the snapshot.
      onFullResync: (mapName) => this.replaceOrMapFromSnapshot(mapName),
      onIncrementalRoot: (mapName) => this.orMapStorage.endNote(mapName),
      // Report the confirmed-apply cursor on ORMAP_SYNC_INIT (regressed-replica detection).
      getClaimedEpoch: () => this.lastAckedEpoch,
    });

    // Initialize per-record sync-state tracker. Wire the connection-state
    // subscription through the tracker's disposer registry so it is torn down
    // with dispose() in close().
    this.recordSyncStateTracker = new RecordSyncStateTracker(this.stateMachine.getState());
    const offState = this.stateMachine.onStateChange((event) => {
      this.recordSyncStateTracker.onConnectionStateChange(event.to);
    });
    this.recordSyncStateTracker.registerDisposer(offState);

    // Initialize MessageRouter and register all handlers
    this.messageRouter = new MessageRouter({
      onUnhandled: (msg) => logger.warn({ type: msg?.type }, 'Unhandled message type'),
    });
    registerClientMessageHandlers(
      this.messageRouter,
      {
        sendAuth: () => this.sendAuth(),
        handleAuthRequired: () => this.handleAuthRequired(),
        handleAuthAck: (msg) => this.handleAuthAck(msg),
        handleDeviceAck: (msg) => this.handleDeviceAck(msg),
        handleAuthFail: (msg) => this.handleAuthFail(msg),
        handleOpAck: (msg) => this.handleOpAck(msg),
        handleQueryResp: (msg) => this.handleQueryResp(msg),
        handleQueryUpdate: (msg) => this.handleQueryUpdate(msg),
        handleServerEvent: (msg) => this.handleServerEvent(msg),
        handleServerBatchEvent: (msg) => this.handleServerBatchEvent(msg),
        handleOpRejected: (msg) => this.handleOpRejected(msg),
        handleError: (msg) => this.handleError(msg),
      },
      {
        topicManager: this.topicManager,
        lockManager: this.lockManager,
        counterManager: this.counterManager,
        searchClient: this.searchClient,
        sqlClient: this.sqlClient,
        vectorSearchClient: this.vectorSearchClient,
        hybridSearchClient: this.hybridSearchClient,
        merkleSyncHandler: this.merkleSyncHandler,
        orMapSyncHandler: this.orMapSyncHandler,
      },
    );

    // Before the connection, whose handshake waits for it.
    this.deviceCredentialReady = new Promise((resolve) => {
      const timer = unrefTimer(setTimeout(resolve, SyncEngine.DEVICE_CREDENTIAL_WAIT_MS));
      void this.loadDeviceCredential().then(() => {
        clearTimeout(timer);
        resolve();
      });
    });

    // Start connection
    this.webSocketManager.connect();

    this.opLogSettled = this.loadOpLog();
    void this.loadLastSyncTimestamp();
    void this.storage.ended.then(() => {
      if (!this.closed) this.orMapStorage.watchLoads();
    });
  }

  // ============================================
  // Connection Callbacks (from WebSocketManager)
  // ============================================

  /**
   * Called when connection is established (initial or reconnect).
   */
  private handleConnectionEstablished(): void {
    // A new socket may reach a server that restarted and forgot every floor.
    this.floorsOwed = true;
    this.handshakeAuth = 'none';
    this.authOptionalOwed = false;
    this.handshakeToken = null;
    this.admittedToken = null;
    this.refreshStopped = false;
    if (this.authToken || this.tokenProvider) {
      // Client already has credentials — send auth immediately without waiting
      // for AUTH_REQUIRED (preserves today's behaviour; matches servers that
      // expect the client to speak first, e.g. token auto-auth flows).
      logger.info('Connection established. Sending auth...');
      this.stateMachine.transition(SyncState.AUTHENTICATING);
      this.sendAuth();
      return;
    }

    // Over HTTP the server has admitted this client already, with the answered
    // request `connected` stands for, and it sends neither AUTH_REQUIRED nor
    // DEVICE_ACK: waiting for them would only give the next failed poll the time
    // to end the connection before anything was sent on it. Read here and not
    // kept: a provider may choose its transport while connecting.
    if (this.webSocketManager.getConnectionProvider().transport === 'http') {
      this.stateMachine.transition(SyncState.AUTHENTICATING);
      this.handleAuthAck();
      return;
    }

    // Token-less connect (no token, no provider). Present the device credential on a
    // dedicated DEVICE_HELLO frame — NOT an empty-token AUTH, which a real JWT server
    // treats as a JWT attempt, fails, and tears the connection down. DEVICE_HELLO is a
    // distinct non-AUTH frame: a device-aware NO_AUTH server present-or-mints and replies
    // DEVICE_ACK; a JWT server silently drops it and (separately) sends AUTH_REQUIRED, so
    // the connection survives and Case 3 (supply a token later) still works; a legacy
    // server ignores it. Arm the grace timer so a legacy/no-reply server still proceeds
    // auth-optional instead of hanging.
    logger.info(
      { graceMs: this.AUTH_REQUIRED_GRACE_MS },
      'Connection established (token-less). Presenting device credential; waiting briefly for DEVICE_ACK...',
    );
    this.stateMachine.transition(SyncState.AUTHENTICATING);
    this.deviceAckPending = true;
    this.sendDeviceHello();
    // Unref'd: nobody awaits this window, and what it leads to (the heartbeat)
    // is background machinery too.
    this.authRequiredGraceTimer = unrefTimer(
      setTimeout(() => {
        this.authRequiredGraceTimer = null;
        this.deviceAckPending = false;
        this.completeAuthOptionalConnection();
      }, this.AUTH_REQUIRED_GRACE_MS),
    );
  }

  /**
   * Called when connection is lost.
   */
  private handleConnectionLost(): void {
    clearTimeout(this.authAnswerTimer);
    // Cancel any pending grace timer to prevent it firing during reconnection
    // and driving state transitions on a stale connection.
    if (this.authRequiredGraceTimer) {
      clearTimeout(this.authRequiredGraceTimer);
      this.authRequiredGraceTimer = null;
    }
    // WebSocketManager already stopped heartbeat and transitioned state
    // SyncEngine can do additional cleanup if needed
    // A sync response still being handled must not be counted into, or send a
    // request ahead of, the Merkle walk the next connection opens.
    this.connectionGeneration += 1;
    this.askedMaps.clear();
    this.heldOrMapNames = null;
    this.heldSetIncomplete = false;
    // A record held on the old connection may predate an apply of a pending op
    // that is acknowledged on the new one only as a replay (TG-LWW-002).
    this.lwwHeld.clear();
    this.lwwKeptAcked.clear();
    this.unansweredSends.clear();
    this.clearRefresh();
    this.handshakeAuth = 'none';
    this.authOptionalOwed = false;
    this.handshakeToken = null;
    this.forgetFailedSyncs();
    this.merkleSyncHandler.onConnectionLost();
    this.orMapSyncHandler.onConnectionLost();
    this.orMapStorage.connectionLost();
    this.queryManager.onConnectionLost();
    this.lockManager.onConnectionLost();
  }

  private forgetFailedSyncs(): void {
    clearTimeout(this.syncRepeatTimer);
    this.syncRepeatTimer = undefined;
    this.syncRepeatMs = SYNC_REPEAT_MIN_MS;
    this.failedSyncs.clear();
  }

  /**
   * Auth-optional fast path: server did not demand authentication within the
   * grace window, so drive the state machine through AUTHENTICATING → SYNCING → CONNECTED
   * without sending an AUTH frame. Runs the same post-auth wiring as handleAuthAck()
   * (heartbeat start, merkle sync kickoff, query/topic resubscribe, backoff reset).
   */
  private completeAuthOptionalConnection(): void {
    // Clear grace timer (idempotent — safe if called from timer callback itself).
    if (this.authRequiredGraceTimer) {
      clearTimeout(this.authRequiredGraceTimer);
      this.authRequiredGraceTimer = null;
    }

    // Only run if still in a pre-auth state — guard against races where
    // AUTH_REQUIRED or disconnect arrived concurrently. A handshake AUTH already
    // out (a token set inside the grace window) is answered by the server: its
    // AUTH_ACK, not this path, admits the socket.
    const state = this.stateMachine.getState();
    if (state !== SyncState.CONNECTING && state !== SyncState.AUTHENTICATING) {
      return;
    }
    if (this.handshakeAuth !== 'none') {
      this.authOptionalOwed = this.handshakeAuth === 'pending';
      return;
    }

    logger.info(
      'No DEVICE_ACK received within grace window — assuming auth-optional legacy server.',
    );
    this.deviceAckPending = false;
    // Traverse the canonical pre-auth → ready path (no new state transitions added).
    this.stateMachine.transition(SyncState.AUTHENTICATING);
    // No message: proceed without a deviceId (degraded-to-legacy).
    this.handleAuthAck(); // Reuses existing SYNCING → CONNECTED wiring.
  }

  /**
   * AUTH_REQUIRED received from server: cancel any grace timer and send auth
   * if a token is available, otherwise park in AUTHENTICATING waiting for
   * setAuthToken(). Preserves existing no-token-but-server-requires-auth behaviour.
   *
   * Guards the state transition: only moves to AUTHENTICATING if the current
   * state is CONNECTING. This prevents AUTHENTICATING → AUTHENTICATING when
   * AUTH_REQUIRED arrives after the token-configured path has already transitioned
   * (e.g., a server protocol ping or session re-auth frame), which would otherwise
   * produce an "Invalid state transition" log and violate AC #4.
   */
  private handleAuthRequired(): void {
    // The server demands JWT auth — abandon the opportunistic device-ack wait.
    this.deviceAckPending = false;
    this.authOptionalOwed = false;
    if (this.authRequiredGraceTimer) {
      clearTimeout(this.authRequiredGraceTimer);
      this.authRequiredGraceTimer = null;
    }
    // Only transition to AUTHENTICATING from CONNECTING. If we are already in
    // AUTHENTICATING (token-configured path), skip the transition to avoid an
    // invalid self-transition.
    if (this.stateMachine.getState() === SyncState.CONNECTING) {
      this.stateMachine.transition(SyncState.AUTHENTICATING);
    }
    if (this.handshakeAuth !== 'none') {
      // The handshake AUTH of this socket is already out (or its provider call is
      // pending): the server announces AUTH_REQUIRED before it reads anything, and
      // it would read a second AUTH as an in-band refresh.
      return;
    }
    if (this.authToken || this.tokenProvider) {
      this.sendAuth();
    } else {
      // Without a token the SyncEngine parks in AUTHENTICATING. Surface the
      // condition loudly: warn-level log + typed callback so integrators can
      // react (prompt for login, call setAuthToken, redirect, etc.) instead
      // of debugging a silent connection.
      const error = new AuthRequiredError();
      logger.warn(
        { code: error.code },
        'AUTH_REQUIRED received but no token configured. Call client.setAuthToken(token) or configure config.auth/config.onAuthRequired.',
      );
      if (this.onAuthRequired) {
        try {
          this.onAuthRequired(error);
        } catch (callbackErr) {
          logger.error({ err: callbackErr }, 'onAuthRequired callback threw');
        }
      }
    }
  }

  // ============================================
  // State Machine Public API
  // ============================================

  /**
   * Get the current connection state
   */
  getConnectionState(): SyncState {
    return this.stateMachine.getState();
  }

  /**
   * Subscribe to connection state changes
   * @returns Unsubscribe function
   */
  onConnectionStateChange(listener: (event: StateChangeEvent) => void): () => void {
    return this.stateMachine.onStateChange(listener);
  }

  /**
   * Get state machine history for debugging
   */
  getStateHistory(limit?: number): StateChangeEvent[] {
    return this.stateMachine.getHistory(limit);
  }

  // ============================================
  // Internal State Helpers (replace boolean flags)
  // ============================================

  /**
   * Check if WebSocket is connected (but may not be authenticated yet)
   */
  private isOnline(): boolean {
    const state = this.stateMachine.getState();
    return (
      state === SyncState.CONNECTING ||
      state === SyncState.AUTHENTICATING ||
      state === SyncState.SYNCING ||
      state === SyncState.CONNECTED
    );
  }

  /**
   * Check if fully authenticated and ready for operations
   */
  private isAuthenticated(): boolean {
    const state = this.stateMachine.getState();
    return state === SyncState.SYNCING || state === SyncState.CONNECTED;
  }

  /**
   * Check if fully connected and synced
   */
  private isConnected(): boolean {
    return this.stateMachine.getState() === SyncState.CONNECTED;
  }

  // ============================================
  // Message Sending (delegates to WebSocketManager)
  // ============================================

  /**
   * Send a message through the current connection.
   * Delegates to WebSocketManager.
   */
  private sendMessage(message: unknown, key?: string): boolean {
    return this.webSocketManager.sendMessage(message, key);
  }

  // ============================================
  // Op Log Management
  // ============================================

  /**
   * Load the persisted server-issued device credential (token + id) from durable
   * meta storage into memory, once. The handshake can be over by then, so what the
   * server issued meanwhile stays.
   */
  private async loadDeviceCredential(): Promise<void> {
    await this.storage.ended;
    try {
      const token = await this.storage.getMeta('deviceToken');
      if (this.deviceToken === null && typeof token === 'string' && token.length > 0) {
        this.deviceToken = token;
      }
      const id = await this.storage.getMeta('deviceId');
      if (this.deviceId === null && typeof id === 'string' && id.length > 0) {
        this.deviceId = id;
      }
    } catch (err) {
      // A storage read failure must not block auth — the server will present-or-mint
      // a fresh identity if we present nothing (fail-open).
      logger.warn({ err }, 'Failed to load persisted device credential');
    }
  }

  /**
   * Persist a device credential carried on AUTH_ACK (credentialed path) or DEVICE_ACK
   * (token-less path). `deviceToken` is present only when the server minted or rotated
   * the credential; when absent (a plain re-bind of an already-valid token) the existing
   * token is kept, never cleared.
   */
  private persistDeviceCredential(message: AuthAckMessage | DeviceAckMessage): void {
    if (message.deviceId && message.deviceId !== this.deviceId) {
      this.deviceId = message.deviceId;
      this.storage
        .setMeta('deviceId', message.deviceId)
        .catch((err) => logger.warn({ err }, 'Failed to persist deviceId'));
    }
    if (message.deviceToken) {
      this.deviceToken = message.deviceToken;
      this.storage
        .setMeta('deviceToken', message.deviceToken)
        .catch((err) => logger.warn({ err }, 'Failed to persist deviceToken'));
    }
  }

  /**
   * Reads the ops earlier sessions and other tabs stored, once, and adds them to
   * the op log. Sending starts here, whether the read answered or failed: the rows
   * a failed read did not return stay stored for the next start.
   *
   * It waits for the storage to open: an adapter may answer an earlier read with no
   * rows, which would say that nothing is stored.
   */
  private async loadOpLog(): Promise<void> {
    this.watchOpLogRead();
    await this.storage.ended;
    try {
      const rows = await this.storage.getPendingOps();
      const loaded = this.recordSyncStateTracker.together(() => this.mergeStoredOps(rows));
      this.applyLoadedOrOps(loaded);
    } catch (err) {
      logger.error(
        { err },
        'Failed to read the stored operations; they stay stored for the next start and new writes are sent without them',
      );
    }
    this.opLogRead = true;
    this.stopOpLogReadWatch();
    // After a failed read nothing took them, and they would be collected for ever.
    this.opOrigins.takeMinted();

    // The connection may have authenticated before the read ended, and its flush
    // then sent nothing.
    if (this.isAuthenticated()) this.syncPendingOperations();
  }

  /**
   * Says once that the read of the stored ops does not answer. Nothing else follows
   * from the time: sending without the stored ops would let the older of two writes
   * of a key win, while waiting loses nothing.
   */
  private watchOpLogRead(): void {
    if (this.opLogRead || this.opLogReadReported) return;
    this.opLogReadTimer = unrefTimer(
      setTimeout(() => {
        this.opLogReadTimer = null;
        this.opLogReadReported = true;
        logger.error(
          { waitedMs: SyncEngine.OP_LOG_READ_REPORT_MS },
          'The storage has not answered the read of the stored operations; no operation is sent until it does',
        );
      }, SyncEngine.OP_LOG_READ_REPORT_MS),
    );
  }

  private stopOpLogReadWatch(): void {
    if (this.opLogReadTimer) clearTimeout(this.opLogReadTimer);
    this.opLogReadTimer = null;
  }

  /**
   * Adds stored rows to the op log and removes nothing from it.
   *
   * A row of this engine is skipped: its op is in memory, or its own
   * `recordOperation` is about to put it there, or it was retired. Every other row
   * goes before the first op of this session with a larger row id.
   *
   * @returns the ops it added
   */
  private mergeStoredOps(
    rows: Awaited<ReturnType<IStorageAdapter['getPendingOps']>>,
  ): OpLogEntry[] {
    // The OP_BATCH flush is held-set-independent, so a persisted op under a
    // non-injective map name (empty, or holding ":") is the one path that could
    // reach the server despite map-creation being forbidden for such names. Shed
    // those entries at load — non-throwing (never invoke the throwing guard in
    // the restore loop); such an entry is not sent, not fatal, and not deleted
    // from storage here.
    //
    // This is deliberately NOT the write-time rule. A name only the server
    // refuses (reserved suffix, too long, a NUL character) stays in the op log
    // and is sent: the server's permanent refusal is what retires it, and that
    // refusal is what tells the application. Filtering it here would make the
    // write vanish without a word.
    const MAX_REPORTED_SHED_NAMES = 10;
    let droppedInvalidName = 0;
    const shedMapNames: string[] = [];
    const minted = this.opOrigins.takeMinted();
    const own = [...this.opLog];
    const ownIds = new Set(own.map((op) => op.id));
    // An op of this session stays its key's latest local op (TG-LWW-002), and what
    // the sync state of the key follows.
    const ownSlots = new Set(own.map((op) => inFlightPutSlot(op.mapName, op.key)));
    // The loaded ops by the own op they go before; under `undefined`, those after all.
    const before = new Map<OpLogEntry | undefined, OpLogEntry[]>();
    const loaded: OpLogEntry[] = [];
    // Among the loaded ops of a key the one with the largest row id is the latest,
    // whatever order the adapter returns them in. Ids that cannot be ordered leave
    // the key with no mark: none of its ops is latest.
    const unordered = new Set<string>();
    for (const row of rows) {
      const restored = {
        ...row,
        id: String(row.id),
        synced: false,
      } as unknown as OpLogEntry;
      if (
        (restored.opOrigin !== undefined && minted.has(restored.opOrigin)) ||
        ownIds.has(restored.id) ||
        this.retiring.has(restored.id)
      ) {
        continue;
      }
      if (!isRestorableOpMapName(restored.mapName)) {
        droppedInvalidName++;
        // A stored op can hold anything; the log line promises strings.
        const shedName = String(restored.mapName);
        if (shedMapNames.length < MAX_REPORTED_SHED_NAMES && !shedMapNames.includes(shedName)) {
          shedMapNames.push(shedName);
        }
        continue;
      }
      loaded.push(restored);
      // An id that cannot be compared is after none, so its row goes first.
      const next = own.find((op) => !opIdAfter(restored.id, op.id));
      const group = before.get(next);
      if (group) group.push(restored);
      else before.set(next, [restored]);

      const slot = inFlightPutSlot(restored.mapName, restored.key);
      if (ownSlots.has(slot)) continue;
      if (isPendingLww(restored, restored.mapName) && !unordered.has(slot)) {
        const marked = this.lwwLatestOp.get(slot);
        if (marked === undefined || opIdAfter(restored.id, marked)) {
          this.lwwLatestOp.set(slot, restored.id);
        } else if (!opIdAfter(marked, restored.id)) {
          this.lwwLatestOp.delete(slot);
          unordered.add(slot);
        }
      }
      // Surface restored pending ops to the per-record sync-state tracker so
      // they project to 'pending' or 'local-only' immediately on engine boot.
      this.recordSyncStateTracker.onAppend(restored);
    }

    this.outgoing.loaded(
      [...own, undefined].flatMap((next) => [...(before.get(next) ?? []), ...(next ? [next] : [])]),
    );

    if (droppedInvalidName > 0) {
      logger.warn(
        { count: droppedInvalidName, mapNames: shedMapNames },
        'Held back restored pending operations with an invalid (non-injective) map name; these operations will not be sent to the server',
      );
    }

    if (loaded.length > 0) {
      logger.info({ count: loaded.length }, 'Loaded pending operations from local storage');
    }
    return loaded;
  }

  /**
   * Puts the loaded OR ops into their maps, in the step in which the op log settles and
   * before any op can be sent: an op acknowledged and gone before its map is opened
   * would be in no map (TG-SYNC-004 (g)). It waits for no map's load. Removes go first,
   * so that a value added and removed offline is not shown in between.
   */
  private applyLoadedOrOps(loaded: OpLogEntry[]): void {
    const ops = loaded.filter(
      (op) =>
        (op.opType === 'OR_ADD' || op.opType === 'OR_REMOVE') &&
        // The name is in use for an LWW map: replacing it would cut that map off from
        // its server events. The rows are sent all the same.
        !(this.maps.get(op.mapName) instanceof LWWMap),
    );
    this.openORMaps(new Set(ops.map((op) => op.mapName)));
    this.together(ops, () => {
      for (const opType of ['OR_REMOVE', 'OR_ADD']) {
        for (const op of ops) if (op.opType === opType) this.orMapStorage.opEntered(op, true);
      }
    });
  }

  private async loadLastSyncTimestamp(): Promise<void> {
    await this.storage.ended;
    try {
      const stored = await this.storage.getMeta('lastSyncTimestamp');
      if (stored > this.lastSyncTimestamp) this.lastSyncTimestamp = stored;
    } catch (err) {
      logger.warn({ err }, 'Failed to load the last sync timestamp');
    }
  }

  private async saveOpLog(): Promise<void> {
    await this.storage.setMeta('lastSyncTimestamp', this.lastSyncTimestamp);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- map value type is erased in the registry; callers get typed instances via TopGunClient.getMap/getORMap overloads
  public registerMap(mapName: string, map: LWWMap<any, any> | ORMap<any, any>): void {
    this.maps.set(mapName, map);
    if (map instanceof LWWMap) {
      this.startPruneTimer();
    }
    if (map instanceof ORMap && this.heldOrMapNames && !this.heldOrMapNames.has(mapName)) {
      // A map opened AFTER this connection's held-set snapshot joins the barrier
      // with coverage 0, before its init goes out below — it blocks further ACK
      // advance until it syncs, but any
      // PREVIOUSLY-emitted higher ACK deliberately stands unretracted. That is
      // sound because the only map this path can add is a GENUINELY-NEW one: it
      // is empty at open (no prior local state, no tombstones it could be
      // missing), so there is nothing an already-emitted ACK could have
      // over-claimed about it and nothing to resurrect. The dangerous sibling
      // case — a PERSISTED store from a prior session that the snapshot failed
      // to see — is NOT handled here and never reaches this path: enumeration
      // failure fail-closes the whole connection's ACKs via heldSetIncomplete
      // (see startMerkleSync), and a successful enumeration now puts EVERY
      // persisted OR-Map in the snapshot before the first ACK can fire — every
      // durably-written OR-Map carries an eager `:ormap` existence marker (both
      // write seams) and legacy pre-marker stores are stamped by the one-time
      // backfill, so even an add-only persisted store (no `:tombstones` key) is
      // discovered. A map surfacing here is therefore genuinely-new, not a missed
      // persisted one.
      this.heldOrMapNames.add(mapName);
      if (!this.orMapCoverage.has(mapName)) {
        this.orMapCoverage.set(mapName, 0);
      }
    }
    if (!this.isAuthenticated()) return;
    // At once, also while the map is being loaded: only a follower hears of a remove.
    if (map instanceof LWWMap) this.syncLwwMap(mapName, map);
    // Until the held maps are read the sync start has yet to come to this one.
    else if (this.heldOrMapNames || this.heldSetIncomplete) {
      void this.syncOrMap(mapName, this.connectionGeneration);
    }
  }

  /**
   * The OR-Maps the storage adapter has persisted, of which this process may not
   * (yet) have instantiated some via `getORMap()`. The caller adds the ones that are
   * open in memory. Enumerated from the reserved OR-Map
   * meta-keys — the eager `:ormap` existence marker (written at the first durable
   * OR write, so add-only stores are included) OR the legacy `:tombstones` key.
   * Snapshot semantics are mandatory (see startMerkleSync): a racily/lazily
   * discovered non-empty store must never be missing from the FIRST snapshot
   * taken this connection, or the exact cross-map ACK-inflation gap reopens.
   *
   * Runs the one-time legacy-store backfill FIRST (idempotent, gated by a durable
   * done-flag) so a pre-fix add-only store — which has neither marker — is stamped
   * with a `:ormap` marker before enumeration reads it. Backfill inside the snapshot
   * computation (not a separate suppress-until-migrated flag) makes held-set
   * incompleteness impossible at EVERY instant: either the backfill has completed
   * and every persisted OR-Map carries a marker, or it throws and this connection
   * fail-closes below.
   *
   * THROWS on enumeration/backfill failure — deliberately fail-closed. Swallowing the
   * error and returning the in-memory-maps-only subset would hand the
   * min-barrier a PARTIAL held-set: a persisted store the snapshot silently
   * missed could then hold un-received tombstones while the device's ACK
   * advances past them — the exact inflation hole this snapshot exists to
   * close. The caller (startMerkleSync) converts the throw into a
   * connection-wide ACK suppression (heldSetIncomplete) instead.
   */
  private async computeHeldOrMapNames(): Promise<Set<string>> {
    await this.backfillLegacyOrMapMarkers();
    return storedOrMapNames(await this.storage.getAllMetaKeys());
  }

  /**
   * One-time migration for stores persisted BEFORE the eager `:ormap` marker
   * existed. A pre-fix add-only OR-Map has KV records but no `:ormap` marker and
   * (being add-only) no `:tombstones` key either, so it is invisible to the
   * held-set snapshot — the cross-map ACK-inflation vector for legacy data. This
   * scans the KV keyspace once, attributes every OR-Map by data shape, and stamps
   * its marker so subsequent snapshots discover it in O(1).
   *
   * Correctness notes:
   * - Scans ALL keys (never a sample): a missed add-only map with a single key is
   *   exactly the bug. A name is classified OR the moment ANY key under its prefix
   *   holds an ARRAY (the ORMap records-array shape; an LWWRecord is always a single
   *   object, never a bare array). The name is derived by the FIRST colon
   *   (`indexOf(':')`) and this derivation is KEPT deliberately: marking every colon
   *   prefix instead would stamp a phantom held name for ordinary composite KEYS
   *   (`tags` + key `post:123` → phantom `tags:post`), which would then prefix-restore
   *   its sibling's records and push a duplicate polluted server map — strictly worse
   *   than the residual below.
   *
   *   Consequences of first-colon derivation for legacy colon-named maps (`":"` in a
   *   map NAME is now forbidden at map creation, so this only concerns hypothetical
   *   pre-forbid stores):
   *   - Accepted residual: legacy raw `a:b:k` keys prefix-leak into map `a` as key
   *     `b:k` on restore. This is a pre-existing restore-pollution class inherent to
   *     the flat non-injective scheme, orthogonal to tombstone prune; the leaked data
   *     re-converges from the server (authoritative), it does not resurrect anything.
   *   - Add-only / unmarked legacy `a:b` (no durable `:tombstones`, no pre-forbid
   *     `:ormap` marker): closed by forbid + unreachability. Post-forbid `a:b` is
   *     unopenable (getMap/getORMap reject it), unmarked (first-colon backfill stamps
   *     `a`, never `a:b`), and therefore unheld and never instantiated — so no ACK
   *     path ever runs under `a:b`.
   *   - Marked legacy `a:b` (durable `:tombstones` OR a pre-forbid `:ormap` marker):
   *     surfaced-as-held by the greedy capture of `storedOrMapNames` and instantiated
   *     internally via `openORMaps` (which bypasses the creation
   *     guard), but safely gated — it enters the snapshot at coverage 0, applies its
   *     tombstones on restore, is ACK-gated, and the loadOpLog name-filter plus the
   *     longest-held-name restore-guard block push pollution. Held and gated, NOT
   *     resurrected.
   * - Gated by a durable done-flag set ONLY on success. A throw propagates to
   *   `computeHeldOrMapNames` → the connection fail-closes (heldSetIncomplete) and
   *   the scan is retried on the next connection. This makes the upgrade path safe
   *   even though the server cursor keyspace was reset to `_v2` (a fresh cursor has
   *   no conservative fallback, so an unmarked legacy add-only map would otherwise
   *   let the device build inflated ACKs on first prune).
   */
  private async backfillLegacyOrMapMarkers(): Promise<void> {
    if (await this.storage.getMeta(ORMAP_BACKFILL_DONE_KEY)) return;

    const keys = await this.storage.getAllKeys();
    const orNames = new Set<string>();
    for (const fullKey of keys) {
      const ci = fullKey.indexOf(':');
      if (ci <= 0) continue;
      const name = fullKey.substring(0, ci);
      if (orNames.has(name)) continue; // already attributed OR — skip redundant reads
      const value = await this.storage.get(fullKey);
      if (Array.isArray(value)) {
        orNames.add(name);
      }
    }

    for (const name of orNames) {
      await this.storage.setMeta(orMapMarkerKey(name), 1);
      this.markedOrMaps.add(name);
    }
    // Set the done-flag LAST — only a fully-successful scan is recorded, so any
    // failure above leaves it unset and the migration retries next connection.
    await this.storage.setMeta(ORMAP_BACKFILL_DONE_KEY, true);
    if (orNames.size > 0) {
      logger.info(
        { orMapNames: Array.from(orNames) },
        'Backfilled OR-Map existence markers for legacy persisted stores',
      );
    }
  }

  /**
   * The OR-Map `mapName`, opened if it is not: created, registered and its load started
   * in one step. Whoever asks first opens it, the application, the sync start or a loaded
   * op, and everyone gets this one instance; a second one would lack what the server
   * gave the first.
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the registry erases the key and value types; TopGunClient.getORMap types the instance again
  public openORMap(mapName: string, listing?: StoreListing): ORMap<any, any> {
    const existing = this.maps.get(mapName);
    if (existing instanceof ORMap) return existing;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- as above
    const map = new ORMap<any, any>(this.hlc);
    this.registerMap(mapName, map);
    this.orMapStorage.load(mapName, listing ?? this.orMapStorage.list());
    return map;
  }

  /** Opens those of the maps that no map is open for, over one listing of the store. */
  private openORMaps(mapNames: Iterable<string>): void {
    const missing = Array.from(mapNames).filter((name) => !this.maps.has(name));
    if (missing.length === 0) return;
    const listing = this.orMapStorage.list();
    for (const mapName of missing) this.openORMap(mapName, listing);
  }

  /**
   * Record that `mapName`'s OR-Map data is durably applied through `epoch` on
   * this connection, then re-derive the device-wide confirmed-apply cursor as
   * the MIN coverage across every OR-Map this device holds (the held-set
   * snapshot from startMerkleSync). A held map with no completed sync this
   * connection contributes 0, so the MIN stalls at 0 until every held map has
   * synced at least once — this is the fix for the cross-map covering-epoch
   * ACK-inflation bug: a single map's sync completion can no longer license an
   * ACK that outruns another held map's actual delivery.
   */
  private applyMapCoverage(mapName: string, epoch: number): void {
    if (!(epoch > 0)) return;
    // Applied is not stored yet: the epoch is reported again once it is (TG-MRK-002).
    if (this.orMapStorage.holdsEpoch(mapName, epoch)) return;
    const current = this.orMapCoverage.get(mapName) ?? 0;
    if (epoch > current) {
      this.orMapCoverage.set(mapName, epoch);
    }
    // NOTE: a non-advancing epoch still falls through to the min/emit below —
    // emitConfirmedApply advances lastAckedEpoch ONLY when the ACK frame was
    // actually sent, so a previously-FAILED send (socket unavailable) must be
    // re-attempted the next time the same coverage is re-proven, or that epoch's
    // ACK would be dropped forever (the cursor is cumulative-monotonic).

    if (this.heldSetIncomplete) {
      // Fail-closed: this connection's held-set enumeration failed, so the
      // barrier's universe is unknown — a min over a PARTIAL set could advance
      // the ACK past a persisted store's un-received tombstones (the exact
      // inflation hole). Suppress every ACK until a later connection snapshots
      // successfully; the server cursor is monotone, keeping its old value
      // (correct, conservative).
      if (!this.heldSetIncompleteWarned) {
        this.heldSetIncompleteWarned = true;
        logger.warn(
          { mapName, epoch },
          'ORMap covering-epoch ACK suppressed for this connection: held-set enumeration failed (fail-closed)',
        );
      }
      return;
    }

    if (!this.heldOrMapNames || this.heldOrMapNames.size === 0) {
      // No snapshot yet, or nothing held: an untracked device pins nothing
      // server-side (safe) — never ACK without a held-set to confirm coverage over.
      return;
    }

    let minCoverage = Number.POSITIVE_INFINITY;
    for (const held of this.heldOrMapNames) {
      const coverage = this.orMapCoverage.get(held) ?? 0;
      if (coverage < minCoverage) minCoverage = coverage;
      if (minCoverage <= 0) break;
    }
    if (!Number.isFinite(minCoverage)) minCoverage = 0;

    if (minCoverage <= 0) {
      // At least one held map has not completed a sync on this connection yet —
      // stall the ACK rather than advance past a map we have not heard back
      // from (this is the documented one-slow-map liveness degradation: it
      // self-resolves once that map syncs, or eventually via MaxRetention
      // forgetting an unreachable device).
      logger.warn(
        { mapName, epoch, heldMapCount: this.heldOrMapNames.size },
        'ORMap covering-epoch ACK stalled: at least one held map has not completed sync on this connection',
      );
      return;
    }

    this.emitConfirmedApply(minCoverage);
  }

  public async recordOperation(
    mapName: string,
    opType: 'PUT' | 'REMOVE' | 'OR_ADD' | 'OR_REMOVE',
    key: string,
    data: {
      // eslint-disable-next-line @typescript-eslint/no-explicit-any -- op log entries hold records with unknown value type; type is determined by the map the entry belongs to
      record?: LWWRecord<any>;
      // eslint-disable-next-line @typescript-eslint/no-explicit-any -- ORMapRecord value type erased in the op log
      orRecord?: ORMapRecord<any>;
      orTag?: string;
      timestamp: Timestamp;
    },
    /**
     * KV/meta mutations that must commit atomically with this op (the record/records-array
     * put + ORMap tombstone meta). When provided, the op + mutations land in ONE durable
     * transaction (crash-consistent); otherwise the op is appended alone.
     *
     * A function is called once, after the backpressure wait and with no `await`
     * between the call and the commit. Pass one when a mutation stores a value derived
     * from the map's whole current state (a records list, a tombstone set): a write of
     * the same storage entry from a server response can land during the wait, and a
     * value built before it would overwrite that newer write with an older one.
     */
    mutationsOrBuilder?: StorageMutation[] | (() => StorageMutation[]),
  ): Promise<string> {
    // An LWW op counts as pending from the synchronous step in which its local
    // write changed memory, not only once its op reaches the op log; see
    // `pendingPutKeys` and `isLwwPending`.
    const inFlight =
      opType === 'PUT' || opType === 'REMOVE'
        ? { put: opType === 'PUT', stamp: data.record?.timestamp ?? data.timestamp }
        : undefined;
    const slot = inFlightPutSlot(mapName, key);
    if (inFlight) {
      const entries = this.inFlightLww.get(slot);
      if (entries) entries.push(inFlight);
      else this.inFlightLww.set(slot, [inFlight]);
    }
    this.orMapStorage.note(mapName, data.orRecord?.tag ?? data.orTag, key);
    // Before anything is awaited, so the live queries of the map show the write in
    // the step that made it (TG-LIVE-008). They never show OR entries.
    let ownWrite =
      opType === 'REMOVE' || (opType === 'PUT' && data.record)
        ? this.queryManager.ownWriteMade(mapName, key, data.record?.value)
        : undefined;
    let leaveLine: (() => void) | undefined;
    try {
      // Check backpressure before adding new operation (delegates to BackpressureController)
      leaveLine = await this.backpressureController.checkBackpressure();

      // Everything from here to the commit call below is synchronous, so mutations built
      // now describe the state the commit is issued against.
      const mutations =
        typeof mutationsOrBuilder === 'function' ? mutationsOrBuilder() : mutationsOrBuilder;

      const opLogEntry: Omit<OpLogEntry, 'id'> & { id?: string } = {
        mapName,
        opType,
        key,
        record: data.record,
        orRecord: data.orRecord,
        orTag: data.orTag,
        timestamp: data.timestamp,
        synced: false,
      };
      const opOrigin = this.opOrigins.current;
      if (opOrigin !== undefined) opLogEntry.opOrigin = opOrigin;
      else if (!this.noOriginWarned) {
        this.noOriginWarned = true;
        logger.warn(
          'crypto.getRandomValues is not available: operations are sent without an origin',
        );
      }

      // Stamp the eager OR-Map existence marker in the SAME transaction as the first
      // durable OR write for this map (local-write seam). Bundling it into `mutations`
      // makes marker-and-data atomic — no crash window in which the records are durable
      // but the marker (and therefore the held-set membership) is not. Once per session,
      // and the in-memory guard is set only AFTER the commit succeeds (below) so a
      // rejected commit does not leave the map flagged-but-unmarked.
      const stampingOrMapMarker =
        (opType === 'OR_ADD' || opType === 'OR_REMOVE') &&
        mutations !== undefined &&
        !this.markedOrMaps.has(mapName);
      if (stampingOrMapMarker && mutations) {
        mutations.unshift({ store: 'meta', type: 'put', key: orMapMarkerKey(mapName), value: 1 });
      }

      // Commit-first ordering: persist durably BEFORE touching the in-memory opLog. If the
      // commit rejects, no op is pushed — the in-memory opLog and the durable op_log stay
      // consistent (no op-without-record in either layer) — and we rethrow so the caller's
      // .catch surfaces the durability failure. The atomic commitWrite keeps the (record, op)
      // pair crash-consistent on disk; the bare appendOpLog path is for ops with no KV write.
      const commit = this.opOrigins.commitStarted(opOrigin);
      let id: number;
      try {
        const committed =
          mutations && mutations.length > 0
            ? // eslint-disable-next-line @typescript-eslint/no-explicit-any -- adapter OpLogEntry (numeric id/synced) differs from the engine's; the adapter stores it opaquely
              this.storage.commitWrite(mutations, opLogEntry as any)
            : // eslint-disable-next-line @typescript-eslint/no-explicit-any -- IStorageAdapter.appendOpLog accepts any; the op log entry is typed internally but the adapter interface is backend-agnostic
              this.storage.appendOpLog(opLogEntry as any);
        // The adapter has the call, and stores writes in the order of the calls: the
        // next paused write may go.
        leaveLine?.();
        id = await committed;
      } catch (err) {
        // A rejected commit may have written its row all the same.
        this.opOrigins.commitRejected(commit);
        // Where nothing can be stored the write stays shown, or the user would see
        // every entry vanish; no server will confirm it (TG-LIVE-008).
        const unstored = ownWrite;
        ownWrite = undefined;
        this.storage.afterRejection((neverOpened) => {
          if (neverOpened) this.queryManager.ownWriteUnsent(unstored);
          else this.queryManager.ownWriteFailed(unstored);
        });
        throw err;
      }
      opLogEntry.id = String(id);
      this.opOrigins.commitReturned(commit, opLogEntry.id);
      // Commit succeeded and the marker (if any) is now durable — arm the guard so we
      // don't re-stamp it on every subsequent write to this map.
      if (stampingOrMapMarker) {
        this.markedOrMaps.add(mapName);
      }

      this.outgoing.added(opLogEntry as OpLogEntry);
      // Bound before the op can be sent, so no answer names an id not known yet. From
      // here on its answers end the write, also when a step below throws.
      this.queryManager.ownWriteLogged(ownWrite, opLogEntry.id);
      ownWrite = undefined;
      if (inFlight) this.lwwLatestOp.set(slot, opLogEntry.id);
      this.orMapStorage.opEntered(opLogEntry as OpLogEntry, false);
      // Notify per-record sync-state tracker on fresh local write.
      this.recordSyncStateTracker.onAppend(opLogEntry as OpLogEntry);

      // Check high water mark after adding operation (delegates to BackpressureController)
      this.backpressureController.checkHighWaterMark();

      if (this.isAuthenticated()) this.sendReady();

      return opLogEntry.id;
    } catch (err) {
      // The change is in memory all the same, so its entries are owed like any other: a
      // walk can hand it to the server, whose epoch must not be confirmed for a tombstone
      // this device has not stored (TG-MRK-002).
      if (opType === 'OR_ADD' || opType === 'OR_REMOVE') {
        this.orMapStorage.owe(mapName, touchedEntries(key, opType === 'OR_REMOVE'));
      }
      throw err;
    } finally {
      // A write that ended without a commit must not hold up the ones behind it.
      leaveLine?.();
      this.queryManager.ownWriteFailed(ownWrite);
      // Runs in the same synchronous step as the op-log push (nothing is awaited
      // after it), so the PUT is never in neither place.
      if (inFlight) {
        const entries = this.inFlightLww.get(slot);
        const at = entries?.indexOf(inFlight) ?? -1;
        if (entries && at >= 0) entries.splice(at, 1);
        if (entries?.length === 0) this.inFlightLww.delete(slot);
        // The op never reached the op log (the commit failed or backpressure
        // threw): the key may have stopped being pending, and is then settled
        // as on a refusal, with whatever the server sent meanwhile.
        if (!this.isLwwPending(mapName, key)) {
          const writes = new Map<string, unknown>();
          this.settleLwwKey(mapName, key, writes, false);
          this.persistAdopted(writes);
        }
      }
    }
  }

  /** An op is on the wire when it was handed to this connection and is not yet due again. */
  private isOnWire(op: OpLogEntry, now: number): boolean {
    const mark = this.onWireMarks.get(op);
    return (
      mark !== undefined &&
      mark.generation === this.connectionGeneration &&
      now < mark.sentAt + SyncEngine.resendDelay(mark.attempt)
    );
  }

  private static resendDelay(attempt: number): number {
    const delays = SyncEngine.RESEND_DELAYS_MS;
    return delays[Math.min(attempt, delays.length - 1)];
  }

  /**
   * Sends every pending op that is not on the wire of this connection, each once
   * (TG-SYNC-004 (c), (f)). It goes through the whole op log, so it is for a new
   * connection, the resend timer and the load; a write and an answer use `sendReady`.
   *
   * An op that was in a frame goes again in the frame of its own entry if it is a
   * key; else in the frame of the newest entry that holds it, one whose key is sent
   * too before any other. Ops keep op-log order, so an entry's frame ends in its key
   * and is a subset of the entry, or it ends in an op that is no key: either way the
   * frame is recorded whole, and its ack retires every op it carried. One cumulative
   * frame would be recorded as its intersection with an existing entry and retire one
   * op per round.
   */
  private syncPendingOperations(): void {
    if (!this.opLogRead) return;
    // One time for both: an op that falls due between two readings would not be sent
    // now, and would then be taken for one that failed and wait 10 s more.
    const now = performance.now();
    try {
      this.outgoing.retry(true);
      this.sendAgain(now);
    } finally {
      this.armResendTimer(now);
    }
    // After them: an op that was in no frame never joins one that is sent again.
    this.sendReady();
  }

  private sendAgain(now: number): void {
    const ops = this.opLog.filter(
      (op) => this.outgoing.wasSent(op) && !this.isOver(op) && !this.isOnWire(op, now),
    );
    if (ops.length === 0) return;
    const due = new Set(ops.map((op) => op.id));

    // Member id -> the newest entry holding it, one whose key is sent in this flush first.
    const holder = new Map<string, string>();
    for (const [key, batch] of this.inFlightBatches) {
      for (const id of batch) {
        if (due.has(key) || !due.has(holder.get(id) ?? '')) holder.set(id, key);
      }
    }
    const again = new Map<string, OpLogEntry[]>();
    for (const op of ops) {
      const frameKey = this.inFlightBatches.has(op.id) ? op.id : holder.get(op.id);
      if (frameKey === undefined && !op.rejected) {
        this.outgoing.unframed(op);
        continue;
      }
      const key = frameKey ?? op.id;
      const frame = again.get(key) ?? [];
      frame.push(op);
      // Deleting and re-inserting keeps the Map in op-log order of each frame's last op.
      again.delete(key);
      again.set(key, frame);
    }
    for (const frame of again.values()) this.handOver(frame);
  }

  /**
   * Sends the ops that were in no frame and may go. The server may apply two frames in
   * either order, and applies an op it refused for the moment when it comes again, so
   * an op waits while an earlier frame that carries its slot has no answer.
   */
  private sendReady(): void {
    if (!this.opLogRead) return;
    const tooLarge: Array<[OpLogEntry, number]> = [];
    this.outgoing.retry(false);
    try {
      for (let isCut = false; ; ) {
        const frame = this.outgoing.next(performance.now(), isCut);
        if (!frame) break;
        isCut ||= !frame.whole;
        if (frame.data.length > MAX_OP_BYTES) {
          tooLarge.push([frame.ops[0], frame.data.length]);
          this.outgoing.ended(frame.ops[0]);
        } else if (!this.handOver(frame.ops, frame.data)) break;
      }
    } finally {
      // After the last frame's reports are recorded, never between two frames
      // of one flush: a prune there could narrow an entry a later frame of the
      // same flush is recorded under, below what that frame carried.
      this.pruneGrownRegistry();
      if (this.outgoing.hasUnsent()) this.resendBy(SyncEngine.RESEND_DELAYS_MS[0]);
    }
    // Told only now: a listener may close the client or reset its connection.
    for (const [op, size] of tooLarge) {
      // Marked as never sent, so that one storage cannot delete is not looked at again.
      this.onWireMarks.delete(op);
      this.refuseOp({
        opId: op.id,
        reason: `The write was not sent: it takes ${size} bytes, and the server takes at most ${MAX_OP_BYTES}`,
        code: 413,
        permanent: true,
      });
    }
  }

  /** An op has its answer, which may be what an unsent op waits for. */
  private sendUnsent(): void {
    if (this.outgoing.hasUnsent() && this.isAuthenticated()) this.sendReady();
  }

  /** The op is not sent any more: its row waits for its delete, or cannot be deleted. */
  private isOver(op: OpLogEntry): boolean {
    return (
      op.synced ||
      this.retiring.has(op.id) ||
      // Refused by the server, one that cannot be deleted is sent again (TG-SYNC-004 (c)).
      (op.rejected === true && !this.onWireMarks.has(op))
    );
  }

  /**
   * Hands one frame to the transport and records what left.
   *
   * @param data the encoded frame, when it was encoded already
   * @returns whether another frame may be handed over
   */
  private handOver(ops: OpLogEntry[], data?: Uint8Array): boolean {
    logger.info({ count: ops.length }, 'Syncing pending operations');
    let batchesReported = false;
    const record = (opIds: string[]) => {
      batchesReported = true;
      this.recordSentBatch(opIds);
    };
    // Delegate to connection provider's sendBatch when available (cluster mode).
    // This allows ClusterClient to group operations by target partition owner
    // and send separate OP_BATCH messages per node.
    const connectionProvider = this.webSocketManager.getConnectionProvider();
    if (!connectionProvider.sendBatch) {
      const message = { type: 'OP_BATCH', payload: { ops } };
      const sent = this.webSocketManager.sendMessage(message, undefined, data);
      // Recorded only for a frame the transport accepted: a batch that never left
      // can have no answer, and an entry for it would let an unrelated frame with
      // the same id retire its ops. Its ops stay unmarked and go out again with
      // the next flush.
      if (sent) record(ops.map((op) => op.id));
      return sent;
    }

    // The provider splits a frame into one frame per target node, so only it
    // knows which ids travelled together; it reports each frame as it sends
    // it. It is called once per planned frame, so it never merges two.
    const results = connectionProvider.sendBatch(
      ops.map((op) => ({ key: op.key, message: op })),
      record,
    );
    const failedKeys = [...results].filter(([, success]) => !success).map(([key]) => key);
    if (failedKeys.length > 0) {
      logger.warn({ failedKeys, count: failedKeys.length }, 'Some batch operations failed to send');
    }
    // A provider that sends without reporting never loses a write, but no ack
    // without `results` can retire its ops, and nothing marks them as on the
    // wire: every flush re-sends the whole pending set and backpressure
    // eventually pins. The only other trace would be a debug line per ignored
    // ack, so it is said once, at a level that is read.
    if (failedKeys.length < results.size && !batchesReported && !this.unreportedBatchesWarned) {
      this.unreportedBatchesWarned = true;
      logger.warn(
        { count: ops.length },
        'sendBatch did not report the batches it sent — their ops can only be retired by an OP_ACK that carries results; the connection provider must call onBatchSent for every OP_BATCH frame',
      );
    }
    this.outgoing.setAside(ops);
    return true;
  }

  /**
   * Arms the resend timer for the earliest time a pending op is due again. An op
   * not on the wire while authenticated (its hand-off failed) counts as due 10 s
   * from now, so a transport that keeps refusing is retried at that pace rather
   * than in a loop.
   */
  private armResendTimer(now: number): void {
    const unsent = this.isAuthenticated() ? SyncEngine.RESEND_DELAYS_MS[0] : Infinity;
    let delay = Infinity;
    for (const op of this.opLog) {
      if (this.isOver(op)) continue;
      const mark = this.isOnWire(op, now) ? this.onWireMarks.get(op) : undefined;
      const left = mark && mark.sentAt + SyncEngine.resendDelay(mark.attempt) - now;
      delay = Math.min(delay, left ?? unsent);
    }
    // What was sent since `now` may have taken long.
    this.resendBy(Math.max(0, delay - (performance.now() - now)));
  }

  /**
   * Lets the resend timer fire within `delay` ms. One due earlier is kept, also when the
   * op it was armed for has its answer: its fire evaluates again, while looking for the
   * next op here would cost each write and each ack a pass over the op log.
   */
  private resendBy(delay: number): void {
    const now = performance.now();
    if (this.closed || this.resendDueAt <= now + delay) return;
    this.clearResendTimer();
    this.resendDueAt = now + delay;
    this.resendTimer = unrefTimer(
      setTimeout(() => {
        this.resendTimer = null;
        this.resendDueAt = Infinity;
        // Unauthenticated, the next authentication flushes, and arms again.
        if (this.isAuthenticated()) this.syncPendingOperations();
      }, delay),
    );
  }

  private clearResendTimer(): void {
    if (this.resendTimer) clearTimeout(this.resendTimer);
    this.resendTimer = null;
    this.resendDueAt = Infinity;
  }

  /**
   * Record a batch that was handed to the transport, so that a later OP_ACK
   * without `results` can be attributed to it (TG-SYNC-004), and mark its ops as
   * on the wire of this connection.
   */
  private recordSentBatch(opIds: string[]): void {
    if (!Array.isArray(opIds) || opIds.length === 0) return;
    const now = performance.now();
    this.outgoing.sent(opIds, now);
    for (const id of opIds) {
      const op = this.outgoing.get(id);
      if (!op) continue;
      const mark = this.onWireMarks.get(op);
      const attempt =
        mark !== undefined && mark.generation === this.connectionGeneration ? mark.attempt + 1 : 0;
      this.onWireMarks.set(op, {
        generation: this.connectionGeneration,
        sentAt: now,
        attempt,
      });
      this.resendBy(SyncEngine.resendDelay(attempt));
      this.unansweredSends.set(id, (this.unansweredSends.get(id) ?? 0) + 1);
    }

    const lastId = opIds[opIds.length - 1];
    // An ack is matched by exact string equality on its `lastId`, so a batch
    // whose last op has no string id could never be matched anyway.
    if (typeof lastId !== 'string') return;

    // Two batches under one last id happen when a provider reports frames that
    // share a last op (a cluster splits a frame per node and re-sends), and the
    // ack does not say which of them it answers. Only an id present in EVERY
    // candidate is covered whichever one that is, hence the intersection.
    const sent = new Set(opIds);
    const stored = this.inFlightBatches.get(lastId);
    let ids = sent;
    if (stored) {
      ids = new Set();
      for (const id of stored) {
        if (sent.has(id)) ids.add(id);
      }
      // Re-inserted, not updated in place, so the entry moves to the newest
      // position, which is what "a newer entry holds it" in the prune reads.
      this.inFlightBatches.delete(lastId);
    }
    this.inFlightBatches.set(lastId, ids);
  }

  /** Keeps the registry bounded by the op log at a constant cost per frame. */
  private pruneGrownRegistry(): void {
    if (this.inFlightBatches.size > 2 * this.inFlightBatchesAfterPrune + 64) {
      this.pruneInFlightBatches();
    }
  }

  /**
   * Narrow the sent-batch registry to what can still be retired, then delete
   * every entry with nothing left.
   *
   * First, from every entry, each member other than its key is removed when it
   * cannot be sent any more or a newer entry holds it too: an ack of the newer
   * frame is what retires it now, and an older frame's ack would have retired
   * it as well, so the removal only narrows. A key is never removed from its own
   * entry: a later frame recorded under that id is intersected with the entry,
   * and without the key that intersection would be empty and the op could never
   * be retired by an ack without `results`.
   *
   * Then every entry none of whose ops can still be sent is deleted. The test is
   * "still in the op log", which is exactly the set a flush may
   * send, and deliberately NOT "not refused". A permanently refused op whose id
   * addresses no row stays in the op log and can again be the last op of a frame.
   * Were its entry deleted here, that later and wider frame would be recorded
   * afresh instead of intersected with the earlier one, and the late ack
   * of the earlier frame would retire ops that frame never carried (TG-SYNC-004).
   */
  private pruneInFlightBatches(): void {
    const heldByNewer = new Set<string>();
    for (const [key, batch] of [...this.inFlightBatches].reverse()) {
      for (const id of batch) {
        if (id !== key && (!this.outgoing.get(id) || heldByNewer.has(id))) batch.delete(id);
      }
      for (const id of batch) heldByNewer.add(id);
    }
    for (const [key, batch] of this.inFlightBatches) {
      if (this.outgoing.get(key)) continue;
      let holdsSendable = false;
      for (const id of batch) {
        if (this.outgoing.get(id)) {
          holdsSendable = true;
          break;
        }
      }
      if (!holdsSendable) this.inFlightBatches.delete(key);
    }
    this.inFlightBatchesAfterPrune = this.inFlightBatches.size;
  }

  private async startMerkleSync(): Promise<void> {
    // Snapshot semantics are MANDATORY: fix the held-map set (and therefore the
    // covering-epoch ACK min-barrier) once, before the first OR round-trip on this
    // connection. No OR-Map init goes out before this resolves, so no covering-epoch
    // ACK can fire against a stale or partial snapshot. A map discovered later
    // (registerMap) joins with coverage 0 and can only narrow, never retroactively
    // widen, an already-computed barrier. LWW inits do not wait: they carry no epoch.
    // The set and its fail-closed mark were cleared when the last connection was lost.
    this.orMapCoverage = new Map();
    this.heldSetIncompleteWarned = false;
    // The connection this sync start belongs to. After each await below, a
    // different value means that connection was lost meanwhile: the next one
    // runs its own sync start, and an init sent from here would open a second
    // round for the map while that one's walk is in flight (TG-MRK-002).
    const connection = this.connectionGeneration;
    for (const [mapName, map] of this.maps) {
      if (map instanceof LWWMap) this.syncLwwMap(mapName, map);
    }
    try {
      const held = await this.computeHeldOrMapNames();
      if (this.connectionGeneration !== connection) return;
      // Read in the step that publishes the set: a map opened before it is in the set,
      // one opened after it joins in registerMap.
      for (const [mapName, map] of this.maps) if (map instanceof ORMap) held.add(mapName);
      this.heldOrMapNames = held;
    } catch (err) {
      if (this.connectionGeneration !== connection) return;
      // Fail-closed: NEVER run the barrier over a partial snapshot. Data sync
      // for the maps this process HAS open still proceeds below (safe — sync
      // only pulls state, the barrier only gates the confirmed-apply ACK);
      // covering-epoch ACKs stay suppressed for the whole connection, so the
      // server's monotone cursor simply keeps its previous value.
      this.heldSetIncomplete = true;
      logger.error(
        { err },
        'ORMap held-set enumeration failed: covering-epoch ACKs disabled for this connection (fail-closed); data sync continues',
      );
    }

    if (this.heldOrMapNames) {
      for (const mapName of this.heldOrMapNames) {
        this.orMapCoverage.set(mapName, 0);
      }

      // Open every persisted-but-not-yet-opened OR-Map so it can be synced (liveness —
      // otherwise an abandoned local store permanently stalls the min-barrier for every
      // OTHER held map on this device). A held name that is in use for an LWW map is
      // left to it, and the barrier stays where it is.
      this.openORMaps(this.heldOrMapNames);
    }

    for (const [mapName, map] of this.maps) {
      if (map instanceof ORMap) void this.syncOrMap(mapName, connection);
    }
  }

  /** Sends the one sync init of an LWW map on this connection. */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- as in the registry of the maps
  private syncLwwMap(mapName: string, map: LWWMap<any, any>): void {
    if (this.askedMaps.has(map)) return;
    const connection = this.connectionGeneration;
    const sent = this.merkleSyncHandler.sendSyncInit(mapName, this.lastSyncTimestamp);
    // A transport may report the loss of the connection before it returns: the mark would
    // then belong to the next one, which has not asked.
    if (sent && this.connectionGeneration === connection) this.askedMaps.add(map);
  }

  /**
   * Sends the one sync init of an OR-Map on this connection, once the stored ops are read,
   * the map is loaded and no reset runs, each map for itself. Before the ops are read a
   * full resync would not know the pending ones, and would drop the tombstone that keeps
   * an add of an earlier session removed. The server's answer describes the map as it was
   * when the server handled the init, so from the step that hands it over the engine
   * notes what a full resync must keep (TG-MRK-002). Where no root can come, no note is
   * begun: over HTTP, which drops the init, and when it could not be handed over. The
   * repeat of a failed init goes the same way: its walk and its note begin anew.
   */
  private async syncOrMap(mapName: string, connection: number, isRepeat = false): Promise<void> {
    await this.opLogSettled;
    for (let busy; (busy = this.orMapStorage.busy(mapName)); ) await busy;
    const map = this.maps.get(mapName);
    if (this.connectionGeneration !== connection || !map) return;
    if (this.askedMaps.has(map) && !isRepeat) return;
    if (!this.orMapSyncHandler.sendSyncInit(mapName, this.lastSyncTimestamp)) return;
    // Lost while the init was handed over, as in syncLwwMap.
    if (this.connectionGeneration !== connection) return;
    this.askedMaps.add(map);
    if (this.webSocketManager.getConnectionProvider().transport !== 'http') {
      this.orMapStorage.beginNote(mapName);
    }
  }

  public setAuthToken(token: string): void {
    this.authToken = token;
    this.tokenProvider = null;
    this.credentialsChanged();
    this.applyNewCredentials(true);
  }

  /**
   * Resolve the token currently in effect: the one set directly via
   * {@link setAuthToken}, else the value produced by the configured token
   * provider, else `null`. Does not mutate connection state — it is a read used
   * by callers that need to authenticate a side-channel request with the same
   * credentials the WebSocket uses.
   *
   * If a token provider is configured and rejects, this rejects too: a provider
   * failure (OAuth down, expired refresh) is distinct from "no credentials
   * configured" (null) and callers must be able to tell them apart rather than
   * silently degrade to an unauthenticated request.
   */
  public async getResolvedToken(): Promise<string | null> {
    if (this.authToken) return this.authToken;
    if (this.tokenProvider) {
      return await this.tokenProvider();
    }
    return null;
  }

  public setTokenProvider(provider: () => Promise<string | null>): void {
    this.tokenProvider = provider;
    this.authToken = null;
    this.credentialsChanged();
    this.applyNewCredentials(false);
  }

  /**
   * What every new token or provider resets: the expiry verdict on an earlier
   * token, a stopped refresh, the socketless expiry loop, and the
   * confirmed-apply high-water mark. A new token may name a different
   * principal, whose server-side per-device cursor is independent, so ACKs for
   * the new identity must not be suppressed by the prior identity's epoch
   * (server-side monotone-max makes a redundant re-ACK under the same principal
   * a harmless no-op).
   */
  private credentialsChanged(): void {
    this.credentialEpoch += 1;
    this.lastAckedEpoch = 0;
    this.expiredToken = null;
    this.refreshStopped = false;
    this.clearRefresh();
  }

  /**
   * Brings the connection onto the credentials just set. An authenticated
   * socket keeps the principal it was admitted as, and the server closes it
   * when a refresh names another one, so it is replaced. So is a socket whose
   * handshake AUTH is already out: a second AUTH there would be read as a
   * refresh. A socket still waiting for its handshake sends it now. A static
   * token also ends a wait for the next reconnect attempt. Not without a network: an
   * attempt would only fail and tell the same loss again, and an application that logs in
   * on each loss would never come to an end. The attempt made once it is back uses the
   * new credentials.
   */
  private applyNewCredentials(reconnectWhenDown: boolean): void {
    // A closed engine stays closed: new credentials open no connection.
    if (this.closed) return;
    if (this.expiryRecoveryActive) {
      // The socket was closed after an expiry refusal and nothing reopens it on
      // its own.
      this.stopExpiryRecovery();
      this.webSocketManager.connect();
      return;
    }
    const state = this.stateMachine.getState();
    if (
      state === SyncState.CONNECTED ||
      state === SyncState.SYNCING ||
      (state === SyncState.AUTHENTICATING && this.handshakeAuth === 'sent')
    ) {
      logger.info('Credentials changed on an open connection. Reconnecting.');
      this.webSocketManager.replaceConnection();
    } else if (state === SyncState.AUTHENTICATING) {
      // Already connected and waiting for a token — send it now.
      this.sendAuth();
    } else if (
      reconnectWhenDown &&
      globalThis.navigator?.onLine !== false &&
      (state === SyncState.BACKOFF || state === SyncState.DISCONNECTED)
    ) {
      // Force immediate reconnect if we were waiting for retry timer
      logger.info('Auth token set during backoff/disconnect. Reconnecting immediately.');
      this.webSocketManager.clearReconnectTimer();
      // Reset backoff since user provided new credentials
      this.webSocketManager.resetBackoff();
      this.webSocketManager.connect();
    }
  }

  /** True when `token` must not be sent: the server already refused it, or one no newer, as expired. */
  private isRefusedAsExpired(token: string): boolean {
    const refused = this.expiredToken;
    if (!refused) return false;
    if (token === refused.token) return true;
    const exp = decodeJwtExp(token);
    return refused.exp !== null && exp !== null && exp <= refused.exp;
  }

  /**
   * The handshake AUTH of the current socket. The token comes from the
   * provider when one is set; a provider result that arrives after the socket
   * or the credentials changed is dropped, never sent.
   */
  private async sendAuth(): Promise<void> {
    const generation = this.connectionGeneration;
    const epoch = this.credentialEpoch;
    const stale = () =>
      this.connectionGeneration !== generation || this.credentialEpoch !== epoch || this.closed;
    this.handshakeAuth = 'pending';
    const provider = this.tokenProvider;
    if (provider) {
      try {
        const token = await provider();
        if (stale()) return;
        // The provider decides: a token it no longer returns, the previous
        // principal's included, is never sent in its place.
        this.authToken = token;
      } catch (err) {
        if (stale()) return;
        // Nothing is sent, and AUTH_REQUIRED, skipped while this call was
        // pending, is not answered: the server closes the socket at its
        // handshake timeout and the next connection asks the provider again.
        logger.error({ err }, 'Failed to get token from provider');
        this.handshakeSentNothing();
        return;
      }
    }

    // A cold restart presents the persisted credential, to rebind the same identity
    // even if the socket opened before it was read.
    await this.deviceCredentialReady;
    if (stale()) return;

    const token = this.authToken;

    // No token to present. Two cases, both "do not send an AUTH frame":
    //   - JWT-with-provider that yielded nothing → park in AUTHENTICATING (preserves the
    //     contract that resolved the earlier no-token deadlock; onAuthRequired surfaces it).
    //   - Token-less/NO_AUTH → device identity is presented on a dedicated DEVICE_HELLO
    //     (see handleConnectionEstablished), never an empty-token AUTH (a real JWT server
    //     would AUTH_FAIL + disconnect it).
    if (!token) {
      // As after a provider error: the socket waits for the server's handshake
      // timeout, and the next connection asks again.
      this.handshakeSentNothing();
      return;
    }

    if (provider && this.isRefusedAsExpired(token)) {
      // Sending it would only earn the same refusal; the provider is asked
      // again without holding a socket open.
      logger.warn('The token provider returned a token the server refused as expired.');
      this.startExpiryRecovery(false);
      return;
    }

    // Credentialed AUTH: bundle the persisted deviceToken so the server present-or-mints
    // the device identity in the same round-trip and returns it on AUTH_ACK.
    const authMessage: AuthMessage = { type: 'AUTH', token };
    if (this.deviceToken) {
      authMessage.deviceToken = this.deviceToken;
    }
    this.handshakeAuth = 'sent';
    this.handshakeToken = token;
    // The server answers this AUTH; the auth-optional grace window of a
    // token-less open no longer applies.
    if (this.authRequiredGraceTimer) {
      clearTimeout(this.authRequiredGraceTimer);
      this.authRequiredGraceTimer = null;
    }
    // Before the send: a provider may answer or close the client within it.
    this.watchAuthAnswer();
    this.sendMessage(authMessage);
  }

  /**
   * Gives a connection up whose server does not answer the AUTH. The heartbeat starts only
   * after that answer, so on a dead link nothing else would. Not over HTTP: nothing answers
   * an AUTH there, so the limit would reconnect again and again.
   */
  private watchAuthAnswer(): void {
    clearTimeout(this.authAnswerTimer);
    const provider = this.webSocketManager.getConnectionProvider();
    if (provider.transport === 'http') return;
    this.authAnswerTimer = unrefTimer(
      setTimeout(() => {
        logger.warn('The server did not answer the login. Reconnecting.');
        provider.forceReconnect();
      }, AUTH_ANSWER_TIMEOUT_MS),
    );
  }

  /**
   * A handshake that sends no AUTH. On a token-less open whose grace window
   * ran out meanwhile, the server sent neither AUTH_REQUIRED nor DEVICE_ACK,
   * and no AUTH will be answered: the connection is completed auth-optionally,
   * as the window would have done.
   */
  private handshakeSentNothing(): void {
    this.handshakeAuth = 'none';
    if (this.authOptionalOwed) {
      this.authOptionalOwed = false;
      this.completeAuthOptionalConnection();
    }
  }

  /**
   * Closes the socket once after an expiry refusal and asks the provider for a
   * token on a timer of its own (1 s doubling to 30 s, jittered 0.5–1.5×),
   * without a socket: a provider that keeps returning the refused token must
   * not cost the server one WebSocket upgrade per cycle. The socket reopens
   * once the provider returns a token the server has not refused as expired.
   */
  private startExpiryRecovery(askNow: boolean): void {
    this.stopExpiryRecovery();
    this.expiryRecoveryActive = true;
    this.webSocketManager.close();
    if (this.isOnline()) {
      // close() detaches the socket before closing it, so no disconnect event
      // reaches the engine: it leaves the connection here itself.
      this.stateMachine.transition(SyncState.DISCONNECTED);
      this.handleConnectionLost();
    }
    if (askNow) {
      void this.askProviderAfterExpiry();
    } else {
      this.scheduleExpiryRecovery();
    }
  }

  private scheduleExpiryRecovery(): void {
    const base = Math.min(
      this.EXPIRY_RECOVERY_MAX_MS,
      this.EXPIRY_RECOVERY_BASE_MS * Math.pow(2, this.expiryRecoveryAttempt),
    );
    this.expiryRecoveryAttempt += 1;
    const delay = Math.floor(base * (0.5 + Math.random()));
    this.expiryRecoveryTimer = unrefTimer(
      setTimeout(() => {
        this.expiryRecoveryTimer = null;
        void this.askProviderAfterExpiry();
      }, delay),
    );
  }

  private async askProviderAfterExpiry(): Promise<void> {
    const provider = this.tokenProvider;
    const epoch = this.credentialEpoch;
    if (!provider || !this.expiryRecoveryActive) return;
    let token: string | null = null;
    try {
      token = await provider();
    } catch (err) {
      logger.error({ err }, 'Failed to get token from provider');
    }
    if (this.credentialEpoch !== epoch || !this.expiryRecoveryActive || this.closed) return;
    if (token && !this.isRefusedAsExpired(token)) {
      this.authToken = token;
      this.stopExpiryRecovery();
      this.webSocketManager.connect();
      return;
    }
    this.scheduleExpiryRecovery();
  }

  private stopExpiryRecovery(): void {
    this.expiryRecoveryActive = false;
    this.expiryRecoveryAttempt = 0;
    if (this.expiryRecoveryTimer) {
      clearTimeout(this.expiryRecoveryTimer);
      this.expiryRecoveryTimer = null;
    }
  }

  /**
   * Arms the proactive refresh for the token the server admitted this socket
   * with. It fires `max(30 s, R − min(60 s, R / 2))` after arming, `R` the
   * time left until the token's `exp`: never before half the remaining
   * lifetime, and never sooner than 30 s, so a client clock far ahead of the
   * issuer refreshes at most every 30 s.
   */
  private armRefresh(): void {
    if (this.refreshTimer) {
      clearTimeout(this.refreshTimer);
      this.refreshTimer = null;
    }
    if (!this.tokenProvider || this.refreshStopped || !this.isAuthenticated()) return;
    const exp = this.admittedToken === null ? null : decodeJwtExp(this.admittedToken);
    if (exp === null) return;
    const remaining = exp * 1000 - Date.now();
    // Clamped to the longest timer setTimeout keeps: a longer one fires at
    // once, and a token tens of days from its exp (or an exp written in
    // milliseconds) would ask the provider in a tight loop. A timer that fires
    // early re-arms when the provider returns the same token, or refreshes
    // early when it mints a new one.
    const delay = Math.min(
      MAX_TIMER_MS,
      Math.max(this.REFRESH_FLOOR_MS, remaining - Math.min(this.REFRESH_LEAD_MS, remaining / 2)),
    );
    this.refreshTimer = unrefTimer(
      setTimeout(() => {
        this.refreshTimer = null;
        void this.refreshToken();
      }, delay),
    );
  }

  /**
   * Asks the provider for a newer token and presents it on the open socket. An
   * identical token, a `null` or a provider error sends nothing and re-arms.
   */
  private async refreshToken(): Promise<void> {
    const provider = this.tokenProvider;
    if (!provider) return;
    const generation = this.connectionGeneration;
    const epoch = this.credentialEpoch;
    let token: string | null = null;
    try {
      token = await provider();
    } catch (err) {
      logger.error({ err }, 'Failed to get token from provider for the refresh');
    }
    if (
      this.connectionGeneration !== generation ||
      this.credentialEpoch !== epoch ||
      this.closed ||
      !this.isAuthenticated()
    ) {
      return;
    }
    if (!token || token === this.admittedToken || this.isRefusedAsExpired(token)) {
      this.armRefresh();
      return;
    }
    const timer = unrefTimer(
      setTimeout(() => {
        // The connection stays: the token it was admitted with still holds
        // until its own deadline. A server that never answers an in-band AUTH
        // is not asked again for this socket.
        this.refreshInFlight = null;
        this.refreshStopped = true;
        logger.warn(
          { timeoutMs: this.REFRESH_TIMEOUT_MS },
          'The server did not answer the token refresh; no further refresh on this connection',
        );
      }, this.REFRESH_TIMEOUT_MS),
    );
    this.refreshInFlight = { token, timer };
    this.sendMessage({ type: 'AUTH', token } satisfies AuthMessage);
  }

  private clearRefresh(): void {
    if (this.refreshTimer) {
      clearTimeout(this.refreshTimer);
      this.refreshTimer = null;
    }
    if (this.refreshInFlight) {
      clearTimeout(this.refreshInFlight.timer);
      this.refreshInFlight = null;
    }
  }

  /**
   * Present the device credential on a dedicated DEVICE_HELLO frame (token-less path).
   * Orthogonal to AUTH so a JWT server silently drops it (Phase-1 non-AUTH) rather than
   * tearing the connection down. Waits for the persisted credential so a cold restart
   * re-presents the same identity, and sends nothing if the connection was replaced or
   * got credentials meanwhile.
   */
  private async sendDeviceHello(): Promise<void> {
    const generation = this.connectionGeneration;
    const epoch = this.credentialEpoch;
    await this.deviceCredentialReady;
    if (this.connectionGeneration !== generation || this.credentialEpoch !== epoch || this.closed) {
      return;
    }
    const hello: DeviceHelloMessage = { type: 'DEVICE_HELLO' };
    if (this.deviceToken) {
      hello.deviceToken = this.deviceToken;
    }
    this.sendMessage(hello);
  }

  /**
   * DEVICE_ACK received: persist the server-issued device identity and complete the
   * connection auth-optional (NO_AUTH stays unauthenticated — no JWT principal).
   */
  private handleDeviceAck(message: DeviceAckMessage): void {
    logger.info('Device identity acknowledged');
    // Always persist the server-issued identity — it is ours to keep even if this
    // DEVICE_ACK arrives late (after the grace timer already completed the connection).
    this.persistDeviceCredential(message);
    // If the opportunistic device-ack wait has already ended (grace timer fired,
    // AUTH_REQUIRED arrived, or a real AUTH_ACK landed), the connection is past
    // AUTHENTICATING — a late DEVICE_ACK must not re-drive the auth state machine
    // (which would spuriously bounce CONNECTED → SYNCING and re-run post-auth wiring).
    if (!this.deviceAckPending) {
      return;
    }
    this.deviceAckPending = false;
    if (this.authRequiredGraceTimer) {
      clearTimeout(this.authRequiredGraceTimer);
      this.authRequiredGraceTimer = null;
    }
    // DEVICE_ACK does not authenticate a principal; reuse the SYNCING → CONNECTED wiring.
    this.handleAuthAck();
  }

  /**
   * Subscribe to a standard query.
   * Delegates to QueryManager.
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- query type parameter is erased at the SyncEngine routing level; typed handles are created in TopGunClient overloads
  public subscribeToQuery(query: QueryHandle<any>): void {
    this.queryManager.subscribeToQuery(query);
  }

  /**
   * Register a live search handle for restore on every authenticated socket.
   * Delegates to QueryManager.
   */
  public subscribeToLiveSearch(handle: LiveSearchSubscription): void {
    this.queryManager.subscribeToLiveSearch(handle);
  }

  /**
   * Remove a live search handle from the restore registry.
   * Delegates to QueryManager.
   */
  public unsubscribeFromLiveSearch(handle: LiveSearchSubscription): void {
    this.queryManager.unsubscribeFromLiveSearch(handle);
  }

  /**
   * Subscribe to a topic.
   * Delegates to TopicManager.
   */
  public subscribeToTopic(topic: string, handle: TopicHandle): void {
    this.topicManager.subscribeToTopic(topic, handle);
  }

  /**
   * Unsubscribe from a topic.
   * Delegates to TopicManager.
   */
  public unsubscribeFromTopic(topic: string): void {
    this.topicManager.unsubscribeFromTopic(topic);
  }

  /**
   * Publish a message to a topic.
   * Delegates to TopicManager.
   */
  public publishTopic(topic: string, data: unknown): void {
    this.topicManager.publishTopic(topic, data);
  }

  /**
   * Get topic queue status.
   * Delegates to TopicManager.
   */
  public getTopicQueueStatus(): { size: number; maxSize: number } {
    return this.topicManager.getTopicQueueStatus();
  }

  /**
   * Executes a query against local storage immediately.
   * Delegates to QueryManager.
   */
  public async runLocalQuery(
    mapName: string,
    filter: QueryFilter,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- local query returns raw record values whose type is unknown at the SyncEngine level; callers cast to T
  ): Promise<{ key: string; value: any }[]> {
    return this.queryManager.runLocalQuery(mapName, filter);
  }

  /**
   * Unsubscribe from a query.
   * Delegates to QueryManager.
   */
  public unsubscribeFromQuery(queryId: string): void {
    this.queryManager.unsubscribeFromQuery(queryId);
  }

  /**
   * Request a distributed lock.
   * Delegates to LockManager.
   */
  public requestLock(name: string, requestId: string, ttl: number): Promise<LockLease> {
    return this.lockManager.requestLock(name, requestId, ttl);
  }

  /**
   * Release a distributed lock.
   * Delegates to LockManager.
   */
  public releaseLock(name: string, requestId: string, fencingToken: number): Promise<boolean> {
    return this.lockManager.releaseLock(name, requestId, fencingToken);
  }

  private async handleServerMessage(message: {
    type: string;
    payload?: unknown;
    timestamp?: Timestamp;
  }): Promise<void> {
    // A frame handled after close() (the rest of a batch, or one whose handler
    // was awaiting storage) must not reconnect or re-wire a closed engine.
    if (this.closed) return;
    // Emit to generic listeners (used by EventJournalReader)
    this.emitMessage(message);

    // Message-first legacy inference: while a token-less DEVICE_HELLO awaits its
    // DEVICE_ACK, any server message that is not DEVICE_ACK (nor AUTH_REQUIRED, which
    // has its own handler and means "this is a JWT server") indicates a server that
    // predates device identity — proceed auth-optional immediately instead of waiting
    // out the grace timeout.
    if (
      this.deviceAckPending &&
      message.type !== 'DEVICE_ACK' &&
      message.type !== 'AUTH_REQUIRED'
    ) {
      this.deviceAckPending = false;
      this.completeAuthOptionalConnection();
      // Fall through so the triggering message is still routed normally.
    }

    // Handle BATCH specially (recursive unbatch)
    if (message.type === 'BATCH') {
      await this.handleBatch(message as BatchMessage);
      return;
    }

    // The server serves sync requests again, so what fails next is repeated soon.
    if (SYNC_ANSWER.test(message.type)) this.syncRepeatMs = SYNC_REPEAT_MIN_MS;

    // Route to registered handler
    await this.messageRouter.route(message);

    // Update HLC if message has an HLC Timestamp struct (millis + counter + nodeId).
    // Some messages (e.g. PONG) have a raw numeric `timestamp` field — passing that
    // to HLC.update() would poison the clock with NaN via Number(undefined).
    const ts = message.timestamp;
    if (ts && typeof ts === 'object' && 'millis' in ts && 'counter' in ts && 'nodeId' in ts) {
      this.hlc.update(ts);
      this.lastSyncTimestamp = Number(ts.millis);
      await this.saveOpLog();
    }
  }

  // ============================================
  // Message Handler Helpers (extracted from switch)
  // ============================================

  private async handleBatch(message: BatchMessage): Promise<void> {
    // Unbatch and process each message
    // Format: [4 bytes: count][4 bytes: len1][msg1][4 bytes: len2][msg2]...
    const batchData = message.data;
    const view = new DataView(batchData.buffer, batchData.byteOffset, batchData.byteLength);
    let offset = 0;

    const count = view.getUint32(offset, true);
    offset += 4;

    for (let i = 0; i < count; i++) {
      const msgLen = view.getUint32(offset, true);
      offset += 4;

      const msgData = batchData.slice(offset, offset + msgLen);
      offset += msgLen;

      const innerMsg = deserialize(msgData) as {
        type: string;
        payload?: unknown;
        timestamp?: Timestamp;
      };
      await this.handleServerMessage(innerMsg);
    }
  }

  private handleAuthAck(message?: AuthAckMessage): void {
    clearTimeout(this.authAnswerTimer);
    if (message && this.isAuthenticated() && this.handshakeAuth === 'sent') {
      // The socket is already admitted by its handshake AUTH, so this answers an
      // in-band refresh, or a refresh whose answer came after its timeout: the
      // connection goes on as it was, with nothing to replay or restore.
      const refresh = this.refreshInFlight;
      if (refresh) {
        clearTimeout(refresh.timer);
        this.refreshInFlight = null;
        this.authToken = refresh.token;
        this.admittedToken = refresh.token;
        logger.info('Token refreshed');
        this.armRefresh();
      }
      return;
    }

    logger.info('Authenticated successfully');

    // A real AUTH_ACK resolves the opportunistic device handshake — cancel the
    // legacy grace timer and clear the pending flag so it cannot fire later.
    this.deviceAckPending = false;
    if (this.authRequiredGraceTimer) {
      clearTimeout(this.authRequiredGraceTimer);
      this.authRequiredGraceTimer = null;
    }

    // Persist any server-issued device credential carried on the ack. Absent
    // deviceToken (plain re-bind) keeps the existing token.
    if (message) {
      this.persistDeviceCredential(message);
    }

    const wasAuthenticated = this.isAuthenticated();

    // Transition to SYNCING state
    this.stateMachine.transition(SyncState.SYNCING);

    // Reset backoff on successful auth
    this.webSocketManager.resetBackoff();

    const connection = this.connectionGeneration;
    this.syncPendingOperations();
    // The application was told of a write that cannot be sent, and ended this connection.
    if (this.closed || connection !== this.connectionGeneration) return;

    if (this.floorsOwed) {
      this.floorsOwed = false;
      this.sendFloors();
    }

    // Flush any queued topic messages from offline period (delegates to TopicManager)
    this.topicManager.flushTopicQueue();

    // Every opened socket re-arms the machine to CONNECTING before it authenticates,
    // and every lost socket moves it out of SYNCING/CONNECTED, so only the first
    // acknowledgement of a socket finds the client unauthenticated. That one restores
    // every query, live search and topic; a further acknowledgement on the same socket
    // restores nothing, because the server keeps what it already registered.
    if (!wasAuthenticated) {
      this.webSocketManager.startHeartbeat();
      // Fire-and-forget: the held-map snapshot + persisted-store restore are
      // async, but nothing here depends on their completion — sendSyncInit
      // messages go out once the snapshot resolves, still well before any
      // response (and therefore any covering-epoch ACK) could arrive.
      this.startMerkleSync().catch((err) => logger.error({ err }, 'startMerkleSync failed'));
      // Re-subscribe all queries via QueryManager
      this.queryManager.resubscribeAll();
      // Re-subscribe topics via TopicManager
      this.topicManager.resubscribeAll();
      // Ask for the open counters again via CounterManager
      this.counterManager.requestAll();
    }

    // After initial sync setup, transition to CONNECTED
    // In a real implementation, you might wait for SYNC_COMPLETE message
    this.stateMachine.transition(SyncState.CONNECTED);

    if (message) {
      this.admittedToken = this.handshakeToken;
      this.armRefresh();
    }
  }

  private handleAuthFail(message: AuthFailMessage): void {
    clearTimeout(this.authAnswerTimer);
    logger.error({ error: message.error, code: message.code }, 'Authentication failed');
    if (message.code === AUTH_FAIL_PRINCIPAL_CHANGED) {
      // The token verified, but for another principal than the socket's: the
      // credentials are good, only the socket is not. The server closes it.
      this.lastAckedEpoch = 0;
      this.webSocketManager.getConnectionProvider().forceReconnect();
      return;
    }
    if (message.code === AUTH_FAIL_TOKEN_EXPIRED) {
      // The verdict belongs to the token the socket was admitted with: a refresh
      // the server has not acknowledged may have crossed the connection's
      // deadline, and holding back that newer token would stall reconnecting.
      const refused = this.admittedToken ?? this.handshakeToken ?? this.authToken;
      if (refused) {
        this.expiredToken = { token: refused, exp: decodeJwtExp(refused) };
      }
      this.authToken = null;
      if (this.tokenProvider) {
        this.startExpiryRecovery(true);
      }
      return;
    }
    this.authToken = null; // Clear invalid token
    // Stay in AUTHENTICATING or go to ERROR depending on severity
    // For now, let the connection close naturally or retry with new token
  }

  /**
   * Send every floor in one floors frame, an OP_BATCH with no ops; callers send
   * it only while authenticated. It is not a batch: no ack is awaited and nothing
   * is recorded.
   */
  private sendFloors(): void {
    const floors = this.opOrigins.floors();
    if (Object.keys(floors).length === 0) return;
    this.floorsDirty = false;
    this.floorsSentAt = performance.now();
    // A frame the transport refused is owed still: it goes again a second later.
    if (!this.sendMessage({ type: 'OP_BATCH', payload: { ops: [], opOriginFloors: floors } })) {
      this.onFloorRise();
    }
  }

  /** A floor rose: report it within a second, at most one frame a second. */
  private onFloorRise(): void {
    this.floorsDirty = true;
    if (this.floorsTimer || this.closed) return;
    const fire = () => {
      this.floorsTimer = null;
      if (!this.floorsDirty || this.closed || !this.isAuthenticated()) return;
      const wait = this.floorsSentAt + FLOORS_INTERVAL_MS - performance.now();
      if (wait > 0) {
        this.floorsTimer = unrefTimer(setTimeout(fire, wait));
        return;
      }
      this.sendFloors();
    };
    const wait = Math.max(0, this.floorsSentAt + FLOORS_INTERVAL_MS - performance.now());
    this.floorsTimer = unrefTimer(setTimeout(fire, wait));
  }

  private handleOpAck(message: OpAckMessage): void {
    const before = this.opLog.length;
    this.applyOpAck(message);
    if (this.opLog.length < before) this.sendUnsent();
  }

  private applyOpAck(message: OpAckMessage): void {
    const { lastId, achievedLevel, results, stamps, replayStamps } = message.payload;
    logger.info({ lastId, achievedLevel, hasResults: !!results }, 'Received ACK for ops');

    // Before any acceptance below, which ends an own write that has no stamp yet, and
    // before the batch match, which a late ack does not pass (TG-LIVE-008). In a
    // cluster the op and a query may live on different nodes, so a stamp says nothing
    // about the query's stream there.
    if (!this.webSocketManager.getConnectionProvider().sendBatch) {
      for (const { opId, millis, counter, nodeId } of stamps ?? []) {
        this.queryManager.ownWriteStamped(opId, { millis, counter, nodeId }, false);
      }
      for (const { opId, millis, counter, nodeId } of replayStamps ?? []) {
        this.queryManager.ownWriteStamped(opId, { millis, counter, nodeId }, true);
      }
    }

    // The ops this ack flips to synced: exactly those whose rows it deletes.
    const accepted: OpLogEntry[] = [];
    const accept = (op: OpLogEntry) => {
      op.synced = true;
      this.outgoing.ended(op);
      accepted.push(op);
    };
    // Storage writes of the records this ack adopts, issued as one batch.
    const adopted = new Map<string, unknown>();

    // Stamp entries are read before the batch match: a late ack (its batch
    // already answered) returns there, and its entries must still be placed
    // (TG-LWW-002). An entry names an op by id and only reaches an op of the op
    // log or a kept acknowledged record, so a stray ack cannot misuse it.
    const candidates: Array<{ op: OpLogEntry; record: LWWRecord<unknown> }> = [];
    for (const stamp of stamps ?? []) {
      const timestamp = { millis: stamp.millis, counter: stamp.counter, nodeId: stamp.nodeId };
      const op = this.outgoing.get(stamp.opId);
      if (op) {
        const record = lwwRecordUnderStamp(op.opType, op.record, timestamp);
        if (record && op.rejected !== true) candidates.push({ op, record });
        continue;
      }
      const kept = this.lwwKeptAcked.get(stamp.opId);
      const record = kept && lwwRecordUnderStamp(kept.opType, kept.record, timestamp);
      if (kept && record) {
        this.placeServerLwwRecord(kept.mapName, kept.key, record, stamp.opId, adopted);
      } else {
        logger.debug({ opId: stamp.opId }, 'OP_ACK stamp names no op this client holds — ignored');
      }
    }

    // Per-op acceptance set. When the server sends `results` it is naming exactly
    // the ops it accepted, so the set is the authoritative coverage of the
    // acknowledgement by itself: it needs neither a sent-batch match nor a level.
    // An EMPTY set is still that statement: the server listed what it accepted
    // and listed nothing, so the ack accepts nothing — it marks no op and leaves
    // the sent-batch record in place for the batch's real acknowledgement. Read
    // as "no results" it would fall through to the match on `lastId` and retire
    // a whole batch on the word of a frame that accepts none of it (TG-SYNC-004).
    const acceptanceSet = Array.isArray(results) ? results : undefined;
    if (acceptanceSet) {
      for (const result of acceptanceSet) {
        this.answeredSend(result.opId);
        // By the id the ack names, whether or not the op log still holds the op.
        if (result.success === true) this.queryManager.ownWriteAccepted(result.opId);
        const op = this.outgoing.get(result.opId);
        // Only an entry that positively reports success is an acceptance.
        // Anything else — an explicit failure, or a malformed entry from a
        // foreign server that omits `success` or sends a non-boolean — gets no
        // verdict from this exchange: not marked synced, not announced to the
        // tracker, its row not deleted — it simply stays pending and is retried.
        // Its write-concern promise still resolves below, with whatever the server
        // reported. Testing for `!== true` rather than `=== false` keeps an absent
        // flag on the safe side of the durable delete: an unacknowledged op is
        // retried, an over-acknowledged one is destroyed.
        if (result.success !== true) {
          logger.warn(
            { opId: result.opId, success: result.success, error: result.error },
            'OP_ACK results entry does not report success — leaving the op pending',
          );
        }
        // Sticky terminal state (TG-SYNC-002): a refusal is never re-described as
        // an acceptance.
        else if (op?.rejected === true || this.rejectedOps.has(result.opId)) {
          logger.debug(
            { opId: result.opId },
            'OP_ACK names an op the server already refused — not marking it synced',
          );
        } else if (op && !op.synced) {
          accept(op);
          logger.debug(
            { opId: result.opId, achievedLevel: result.achievedLevel, success: result.success },
            'Op ACK with Write Concern',
          );
        }
        // Resolve pending Write Concern promise if exists (delegates to WriteConcernManager)
        this.writeConcernManager.resolveWriteConcernPromise(result.opId, result);
      }
    } else {
      // No acceptance set: the frame names one id and nothing else, and an id
      // alone is not a verdict (TG-SYNC-004). A released server answers frames
      // that are not batches (a push diff, an unsubscribe, an empty batch) with
      // this same message, carrying a frame counter or "unknown" in `lastId`.
      // Read as "everything up to this id", or as "everything", such a frame
      // retires writes the server never saw and deletes their durable rows. So
      // the ack is applied only to the ops of a batch that was really sent under
      // that id; there is no prefix coverage and no cover-everything reading.
      //
      // The transport is read at the provider on every such ack and kept
      // nowhere: a provider that chooses its transport while connecting has none
      // to show when the engine is built, and a copy taken then would switch the
      // WebSocket check off for the whole session.
      const transport = this.webSocketManager.getConnectionProvider().transport;
      const batch = typeof lastId === 'string' ? this.inFlightBatches.get(lastId) : undefined;
      const hasAchievedLevel = typeof achievedLevel === 'string' && achievedLevel.length > 0;
      // Over a WebSocket the acknowledgement of a real batch always carries the
      // level it reached, and the stray frame never does, so there a match alone
      // is not enough: a frame counter can equal the last id of a batch in
      // flight. Over HTTP the acknowledgement never carries a level, and a
      // provider that declares no transport promised none, so for them the match
      // decides.
      if (batch === undefined || (transport === 'websocket' && !hasAchievedLevel)) {
        // Not a verdict on the op log: nothing is marked, deleted, spliced or
        // released, and a matched entry is kept, because a frame that failed the
        // check is not that batch's ack. Debug, not warn: the late ack of a batch
        // another ack already retired in full takes this path in normal operation.
        logger.debug(
          { lastId, inFlight: this.inFlightBatches.size, transport, hasAchievedLevel },
          'OP_ACK without results does not answer a sent batch — ignored',
        );
        this.settleAckedLww(candidates, accepted, adopted);
        return;
      }

      for (const id of batch) {
        this.answeredSend(id);
        this.queryManager.ownWriteAccepted(id);
        const op = this.outgoing.get(id);
        // Sticky terminal state (TG-SYNC-002): a refused op is never
        // re-described as accepted.
        if (op && op.rejected !== true && !this.rejectedOps.has(id)) accept(op);
      }
      // Used up by the ack it matched, unless the op its key names can still
      // be sent. One invariant holds at every point that removes a key (here
      // and the prune): a key leaves the registry only when its op can no
      // longer be the last op of a frame. The one op that survives its own
      // batch's ack unsynced is a refused op: it stays in the op log until its row
      // is deleted, and one whose id addresses no row is sent again. Were its key
      // freed here, a later and wider frame ending in it would be recorded afresh
      // instead of intersected with this entry, and the ack of another earlier
      // frame under the same id would retire ops that frame never carried
      // (TG-SYNC-004). The entry is kept exactly as it is, not emptied: nothing it
      // holds can be retired by mistake, and the prune drops it once the op has
      // left the op log.
      if (this.outgoing.get(lastId)?.synced !== false) {
        this.inFlightBatches.delete(lastId);
      }
    }

    // Shared tail — both paths run it, neither duplicates or bypasses it. An
    // acceptance-set path that merely marked the right ops in memory would
    // silently lose the durable delete (the ops reload as pending after a
    // restart), op-log compaction and the backpressure release, and none of that
    // is visible to a pending-count assertion, because a synced-but-unspliced op
    // already counts as zero pending.
    //
    // The ops leave the op log first, so that whoever is told of the ack finds it done.
    // The durable KV record is the source of truth; a synced op has no further use.
    this.outgoing.removed(accepted);
    this.recordSyncStateTracker.together(() => {
      for (const op of accepted) this.recordSyncStateTracker.onAcknowledge(op);
    });
    this.settleAckedLww(candidates, accepted, adopted);
    const acceptedIds = accepted.map((op) => op.id);
    this.opOrigins.accepted(acceptedIds);
    this.retireRows(acceptedIds);
    if (accepted.length > 0) this.madeRoom();

    // An ack that lists its ops leaves the entry of its batch, whose accepted ops have
    // nothing left to say; any other ack has used its entry up.
    if (acceptanceSet) this.pruneInFlightBatches();
    else this.pruneGrownRegistry();
  }

  /**
   * Ops left the op log: the paused writes may go, whatever made the room.
   * (`drop-oldest` removes in the controller; under it nobody waits.)
   */
  private madeRoom(): void {
    if (this.opLog.length === 0) this.clearResendTimer();
    this.backpressureController.checkLowWaterMark();
  }

  /** A frame that carried `opId` got its answer (an ack covering it, or a refusal). */
  private answeredSend(opId: string): void {
    const left = (this.unansweredSends.get(opId) ?? 0) - 1;
    if (left > 0) {
      this.unansweredSends.set(opId, left);
      return;
    }
    this.unansweredSends.delete(opId);
    this.lwwKeptAcked.delete(opId);
  }

  /**
   * The LWW part of an ack, in the synchronous step that flips its ops
   * (TG-LWW-002): every stamp entry of an op of the op log joins its key's held
   * own records; an acknowledged op with another frame still unanswered keeps
   * its record for that frame's late stamp entry; every key that stopped being
   * pending is settled. The adopted records go to storage in one batch.
   */
  private settleAckedLww(
    candidates: Array<{ op: OpLogEntry; record: LWWRecord<unknown> }>,
    accepted: OpLogEntry[],
    adopted: Map<string, unknown>,
  ): void {
    for (const { op, record } of candidates) {
      this.holdOwnLwwRecord(inFlightPutSlot(op.mapName, op.key), record, op.id);
    }
    const settling = new Map<string, OpLogEntry>();
    for (const op of accepted) {
      if (op.opType !== 'PUT' && op.opType !== 'REMOVE') {
        this.unansweredSends.delete(op.id);
        continue;
      }
      if ((this.unansweredSends.get(op.id) ?? 0) > 0) {
        this.lwwKeptAcked.set(op.id, {
          mapName: op.mapName,
          key: op.key,
          opType: op.opType,
          record: op.record,
        });
      } else {
        this.unansweredSends.delete(op.id);
      }
      settling.set(inFlightPutSlot(op.mapName, op.key), op);
    }
    this.together(settling.values(), () => {
      for (const op of settling.values()) {
        if (!this.isLwwPending(op.mapName, op.key)) {
          this.settleLwwKey(op.mapName, op.key, adopted, true);
        }
      }
    });
    this.persistAdopted(adopted);
  }

  /**
   * Settles a key that stopped being pending (TG-LWW-002): the highest held
   * server record is adopted whatever memory holds, since every held record
   * carries a server stamp and memory only the client's optimistic one. With
   * nothing held, an acknowledged key (or one whose op back-pressure dropped)
   * is marked unconfirmed; a refused one is left as it is.
   */
  private settleLwwKey(
    mapName: string,
    key: string,
    writes: Map<string, unknown>,
    acknowledged: boolean,
  ): void {
    const slot = inFlightPutSlot(mapName, key);
    const held = this.lwwHeld.get(slot);
    this.lwwHeld.delete(slot);
    this.lwwLatestOp.delete(slot);
    const best = laterLwwRecord(held?.server, held?.own);
    if (!best) {
      if (acknowledged) this.lwwUnconfirmed.add(slot);
      return;
    }
    // A map not opened this session still has its stored record replaced: an
    // op restored from an earlier session settles with no map in memory.
    const map = this.maps.get(mapName);
    if (map !== undefined && !(map instanceof LWWMap)) return;
    map?.adopt(key, best);
    this.lwwUnconfirmed.delete(slot);
    writes.set(`${mapName}:${key}`, best);
  }

  /** Holds the server's record of one of the key's own ops (TG-LWW-002). */
  private holdOwnLwwRecord(slot: string, record: LWWRecord<unknown>, opId: string): void {
    const held = this.lwwHeld.get(slot) ?? { removeSeen: false };
    // After a server REMOVE event the client cannot tell whether an own op was
    // applied before or after it; only the latest local op is placed.
    if (held.removeSeen && !this.isLatestLwwOp(slot, opId)) return;
    held.own = laterLwwRecord(held.own, record);
    this.lwwHeld.set(slot, held);
  }

  private isLatestLwwOp(slot: string, opId: string): boolean {
    return this.lwwLatestOp.get(slot) === opId && !this.inFlightLww.has(slot);
  }

  private persistAdopted(writes: Map<string, unknown>): void {
    if (writes.size === 0) return;
    this.storage.batchPut(writes).catch((err) => {
      logger.warn(
        { err, count: writes.size },
        'Failed to persist server LWW records adopted in memory',
      );
    });
  }

  /**
   * Delete the rows of ops that have a verdict, and no other row. A delete storage
   * refuses is retried until it succeeds or the engine closes (TG-SYNC-004).
   */
  private retireRows(opIds: string[]): void {
    for (const opId of opIds) {
      // `parseInt` would read "7f" as row 7; only the decimal text of a row id names a row.
      const rowId = Number(opId);
      if (Number.isSafeInteger(rowId) && rowId >= 0 && String(rowId) === opId) {
        this.retiring.add(opId);
      }
    }
    if (!this.retireTimer) this.drainRetiring();
  }

  private drainRetiring(): void {
    if (this.retireInFlight || this.retiring.size === 0) return;
    this.retireInFlight = true;
    deleteOpRows(this.storage, [...this.retiring].map(Number), (ids) =>
      this.onRowsDeleted(ids),
    ).then(
      () => this.onDrainSettled(),
      (err) => this.onDrainSettled({ err }),
    );
  }

  private onRowsDeleted(rowIds: number[]): void {
    const deleted = new Set(rowIds.map(String));
    for (const id of deleted) this.retiring.delete(id);
    this.opOrigins.deleted(deleted);
    // A refused op leaves memory only now, after its row: until the row is gone the
    // op is not settled, and the next start would load it again.
    const refused = [...deleted].flatMap((id) => this.outgoing.get(id) ?? []);
    this.outgoing.removed(refused.filter((op) => op.rejected === true));
    this.madeRoom();
  }

  private onDrainSettled(failure?: { err: unknown }): void {
    this.retireInFlight = false;
    const lastAttempt = this.lastRetireAttemptDue;
    this.lastRetireAttemptDue = false;
    if (failure) {
      logger.error(
        { err: failure.err, waiting: this.retiring.size },
        'Failed to delete op-log rows that have a verdict',
      );
    }
    if (!failure || lastAttempt) {
      this.failedRetireAttempts = 0;
      this.drainRetiring();
    } else if (!this.closed) {
      const delays = SyncEngine.RESEND_DELAYS_MS;
      const delay = delays[Math.min(this.failedRetireAttempts++, delays.length - 1)];
      this.retireTimer = unrefTimer(
        setTimeout(() => {
          this.retireTimer = null;
          this.drainRetiring();
        }, delay),
      );
    }
  }

  private handleQueryResp(message: QueryRespMessage): void {
    this.queryManager.handleQueryResp(message.payload);
  }

  private handleQueryUpdate(message: QueryUpdateMessage): void {
    this.queryManager.handleQueryUpdate(message.payload);
  }

  private handleServerEvent(message: ServerEventMessage): Promise<void> {
    return this.applyServerEvents([message.payload]);
  }

  private handleServerBatchEvent(message: ServerBatchEventMessage): Promise<void> {
    return this.applyServerEvents(message.payload.events);
  }

  /**
   * Applies the events of one message in one step, in their order, and hands the storage what
   * each of them writes in that step too. Then waits until it is stored.
   */
  private async applyServerEvents(events: ServerEventMessage['payload'][]): Promise<void> {
    const stored = this.together(events, () =>
      events.map(({ mapName, eventType, key, record, orRecord, orTag }) =>
        this.applyServerEvent(mapName, eventType, key, record, orRecord, orTag).then(
          () => true,
          (err) => {
            logger.error({ err, mapName, key, eventType }, 'Failed to store a server event');
            return false;
          },
        ),
      ),
    );
    let isAllStored = true;
    for (const [i, event] of events.entries()) {
      isAllStored = (await stored[i]) && isAllStored;
      // Apply-not-receive: coverage is reported ONLY after the durable commit of the event,
      // and of every event before it, has resolved — never on receive. Routed through the
      // cross-map min-barrier (NOT emitConfirmedApply directly), event by event: an event
      // proves delivery for ITS OWN map only, so it may advance this map's coverage but must
      // never license a device-wide ACK past another held map's coverage.
      if (isAllStored) this.applyMapCoverage(event.mapName, epochOfServerEvent(event));
    }
  }

  /** Runs `change`; the listeners of each of the maps are told once of what it did to it. */
  private together<T>(of: Iterable<{ mapName: string }>, change: () => T): T {
    const names = new Set(Array.from(of, ({ mapName }) => mapName));
    return together(
      Array.from(names).flatMap((name) => this.maps.get(name) ?? []),
      change,
    );
  }

  /**
   * Emit a confirmed-apply ACK for the highest server epoch this client has durably
   * applied. Per the apply-not-receive contract, callers MUST invoke this ONLY after
   * the covered server batch has been durably committed to IndexedDB. Where the storage
   * did not open nothing is, so nothing is confirmed and the cursor stays.
   *
   * ONLY `applyMapCoverage` may call this method. The confirmed-apply cursor is
   * device-wide while delivery evidence is per-map, so every ACK MUST pass through
   * the cross-map min-barrier — a direct call from any per-map code path (sync
   * response handler, live push event, future wire additions) would let a single
   * map's delivery license an ACK past another held map's coverage, reintroducing
   * the cross-map ACK-inflation resurrection vector the barrier exists to close.
   *
   * The cursor is cumulative-monotonic: a non-advancing (or zero) epoch is never sent.
   */
  private emitConfirmedApply(appliedEpoch: number): void {
    if (appliedEpoch <= this.lastAckedEpoch || !this.storage.isOpen) return;
    // Advance the local high-water-mark ONLY if the ACK actually went out. sendMessage
    // returns false when the socket cannot take it (disconnected / buffer full); if we
    // advanced regardless, that epoch's ACK would be dropped and never re-sent (the
    // cursor is cumulative-monotonic — a lower epoch is never re-emitted), leaving the
    // server's cursor stuck. A later applied epoch will re-attempt the ACK.
    if (this.sendMessage({ type: 'CLIENT_APPLY_ACK', cursor: appliedEpoch })) {
      this.lastAckedEpoch = appliedEpoch;
    }
  }

  public getHLC(): HLC {
    return this.hlc;
  }

  /**
   * The one path by which stamped server LWW records (a server event or a
   * Merkle walk leaf) reach a map and storage (TG-LWW-002).
   *
   * The storage gets them in the step that puts them into memory: a later write of one of
   * the keys is then the later one in storage too. A record that throws ends the step, but
   * not the storing of those before it. Several are stored whole or, if that fails, not at
   * all: memory then has them until a restart, and a sync brings them again after it.
   * @returns how many of the records changed their key in memory
   */
  private async applyServerLwwRecords(
    mapName: string,
    records: Array<{ key: string; record: LWWRecord<unknown> }>,
  ): Promise<number> {
    const writes = new Map<string, unknown>();
    let changed = 0;
    try {
      this.together([{ mapName }], () => {
        for (const { key, record } of records) {
          if (this.placeServerLwwRecord(mapName, key, record, undefined, writes)) changed++;
        }
      });
    } finally {
      if (writes.size > 1) await this.storage.batchPut(writes);
      else for (const [storageKey, value] of writes) await this.storage.put(storageKey, value);
    }
    return changed;
  }

  /**
   * The decision for a stamped server LWW record (TG-LWW-002), taken in one
   * synchronous step. A pending key keeps its local write and holds the
   * record; an unconfirmed key adopts it whatever its stamp; any other key
   * merges it by stamp, which compares two server stamps (TG-KEY-001).
   * `ownOpId` names the own op whose server record this is (a late stamp
   * entry). The record to persist is added to `writes`.
   * @returns true if the key's record in memory changed
   */
  private placeServerLwwRecord(
    mapName: string,
    key: string,
    record: LWWRecord<unknown>,
    ownOpId: string | undefined,
    writes: Map<string, unknown>,
  ): boolean {
    const localMap = this.maps.get(mapName);
    if (!(localMap instanceof LWWMap)) return false;
    const slot = inFlightPutSlot(mapName, key);
    if (this.isLwwPending(mapName, key)) {
      if (ownOpId !== undefined) {
        this.holdOwnLwwRecord(slot, record, ownOpId);
      } else {
        const held = this.lwwHeld.get(slot) ?? { removeSeen: false };
        held.server = laterLwwRecord(held.server, record);
        this.lwwHeld.set(slot, held);
      }
      return false;
    }
    if (this.lwwUnconfirmed.delete(slot)) localMap.adopt(key, record);
    else if (!localMap.merge(key, record)) return false;
    writes.set(`${mapName}:${key}`, record);
    return true;
  }

  /**
   * Helper method to apply a single server event to the local map.
   * Used by both SERVER_EVENT and SERVER_BATCH_EVENT handlers.
   */
  private async applyServerEvent(
    mapName: string,
    eventType: 'PUT' | 'REMOVE' | 'OR_ADD' | 'OR_REMOVE',
    key: string,
    record?: LWWRecord<unknown>,
    orRecord?: ORMapRecord<unknown>,
    orTag?: string,
  ): Promise<void> {
    const localMap = this.maps.get(mapName);
    if (localMap) {
      if (localMap instanceof LWWMap && record) {
        this.merkleSyncHandler.noteServerEvent(mapName, key, false);
        await this.applyServerLwwRecords(mapName, [{ key, record }]);
      } else if (localMap instanceof LWWMap && eventType === 'REMOVE') {
        // The server keeps no record for a removed LWW key, so the client drops
        // its record and leaf too rather than writing a tombstone (TG-LWW-001).
        // A pending local PUT keeps the key: the server orders writes by
        // arrival and that PUT has not arrived yet. Nothing is awaited until the
        // storage removal is issued, so no local write can slip in between.
        //
        // The event has no stamp, so nothing held for a pending key can be
        // ordered against it: every held record is dropped (TG-LWW-002).
        this.merkleSyncHandler.noteServerEvent(mapName, key, true);
        if (this.isLwwPending(mapName, key)) {
          this.lwwHeld.set(inFlightPutSlot(mapName, key), { removeSeen: true });
        }
        if (this.pendingPutKeys(mapName).has(key)) return;
        localMap.forget(key);
        this.lwwRestoreForgotten.get(mapName)?.add(key);
        // Always, also when memory held nothing: a restore may not have merged
        // the key yet while storage still holds it.
        try {
          await this.storage.remove(`${mapName}:${key}`);
        } catch (err) {
          logger.warn({ err, mapName, key }, 'Failed to remove a deleted record from storage');
        }
      } else if (localMap instanceof ORMap) {
        // The entries are named before the change, whose listeners may throw.
        if (eventType === 'OR_ADD' && orRecord) {
          // A tag removed here is not applied, so there is nothing a resync could keep.
          if (!localMap.isTombstoned(orRecord.tag)) {
            this.orMapStorage.note(mapName, orRecord.tag, key);
          }
          const entries = touchedEntries(key, false);
          this.orMapStorage.owe(mapName, entries);
          localMap.apply(key, orRecord);
          await this.orMapStorage.paid(mapName, entries);
        } else if (eventType === 'OR_REMOVE' && orTag) {
          this.orMapStorage.note(mapName, orTag, key);
          const entries = touchedEntries(key, true);
          this.orMapStorage.owe(mapName, entries);
          // Keyed, so the tombstone is attributed to the key it was removed from
          // and enters that key's Merkle leaf, as it does on the server (TG-MRK-001).
          localMap.applyTombstone(orTag, key);
          await this.orMapStorage.paid(mapName, entries);
        }
      }
    }
  }

  /**
   * Stores OR-Map entries a server change touched. Rejects if one could not be written,
   * and then the caller must not count the change as stored; while the map loads or is
   * being reset they are owed and this returns at once.
   */
  private async persistOrMap(mapName: string, entries: Entry[]): Promise<void> {
    this.orMapStorage.owe(mapName, entries);
    await this.orMapStorage.paid(mapName, entries);
  }

  /** The storage mutations of a local OR write, for the step that issues its commit. */
  public orMapCommitMutations(mapName: string, key: string, isRemove: boolean): StorageMutation[] {
    return this.orMapStorage.commitMutations(mapName, key, isRemove);
  }

  private startPruneTimer(): void {
    if (this.pruneTimer || this.closed) return;
    this.pruneTimer = unrefTimer(
      setInterval(() => {
        // A tick is skipped while an earlier run is still waiting on storage.
        // A map listener that throws from notify() fails the run; the tick has
        // no caller to report it to, so it is logged rather than left unhandled.
        if (this.pruneRunsQueued === 0) {
          this.enqueueExpiryPrune().catch((err) => {
            logger.warn({ err }, 'Expiry prune run failed');
          });
        }
      }, 1000),
    );
  }

  /**
   * Queues an expiry prune of one map, or of every open LWW map, behind any
   * prune already queued, and resolves once its storage removals have settled.
   */
  private enqueueExpiryPrune(mapName?: string): Promise<void> {
    this.pruneRunsQueued++;
    const run = this.pruneQueue
      .then(() => this.pruneExpiredMaps(mapName))
      .finally(() => {
        this.pruneRunsQueued--;
      });
    this.pruneQueue = run.catch(() => undefined);
    return run;
  }

  /**
   * Keys of `mapName` with a PUT the server has not taken yet: an op-log PUT
   * that is neither acknowledged nor refused, or a PUT whose `recordOperation`
   * has not reached the op log (its `set` already wrote memory).
   */
  private pendingPutKeys(mapName: string): Set<string> {
    const keys = new Set<string>();
    for (const op of this.opLog) {
      if (isPendingPut(op, mapName)) keys.add(op.key);
    }
    const prefix = inFlightPutSlot(mapName, '');
    for (const [slot, entries] of this.inFlightLww) {
      if (slot.startsWith(prefix) && entries.some((e) => e.put)) {
        keys.add(slot.slice(prefix.length));
      }
    }
    return keys;
  }

  /**
   * Whether `key` of `mapName` has an LWW op (PUT or REMOVE) the server has
   * not taken yet: an op-log op neither acknowledged nor refused, or one whose
   * `recordOperation` has not reached the op log. The one predicate every
   * server LWW record and every settle reads (TG-LWW-002).
   */
  private isLwwPending(mapName: string, key: string): boolean {
    return (
      this.inFlightLww.has(inFlightPutSlot(mapName, key)) ||
      this.outgoing.isPending(orderSlot({ mapName, key }))
    );
  }

  /**
   * Opens the set of keys a server REMOVE forgets while `mapName` is restored
   * from storage. Call it synchronously right after `registerMap`, and end it
   * with `endLwwMapRestore` whatever the restore's outcome.
   */
  public beginLwwMapRestore(mapName: string): void {
    this.lwwRestoreForgotten.set(mapName, new Set());
    let end!: () => void;
    this.lwwRestores.set(mapName, { ended: new Promise((done) => (end = done)), end });
  }

  public endLwwMapRestore(mapName: string): void {
    this.lwwRestoreForgotten.delete(mapName);
    this.lwwRestores.get(mapName)?.end();
    this.lwwRestores.delete(mapName);
  }

  /**
   * Resolves when `mapName` is restored or its restore has failed. A storage may also never
   * answer: after a few seconds the walk begins with what the map holds, and pulls more.
   */
  private async lwwRestored(mapName: string): Promise<void> {
    const restore = this.lwwRestores.get(mapName);
    if (!restore) return;
    const timer = unrefTimer(setTimeout(restore.end, LWW_RESTORE_WAIT_MS));
    await restore.ended;
    clearTimeout(timer);
  }

  /**
   * Whether the restore of `mapName` must not merge the stored record of `key`
   * (TG-LWW-001): a server REMOVE forgot the key after the restore read its key
   * list, or memory already holds the very record of a pending local write of the
   * key, PUT or REMOVE, which the stored record must not overwrite even with a
   * larger stamp — the server orders that write by arrival, after whatever
   * storage held. A pending write of an earlier session has not written memory;
   * only the restore brings it back, so it is merged by stamp like any other key.
   */
  public lwwRestoreSkips(mapName: string, key: string): boolean {
    if (this.lwwRestoreForgotten.get(mapName)?.has(key)) return true;
    const map = this.maps.get(mapName);
    const held = map instanceof LWWMap ? map.getRecord(key)?.timestamp : undefined;
    if (!held) return false;
    const isHeld = (stamp: Timestamp | undefined) =>
      stamp !== undefined && HLC.compare(stamp, held) === 0;
    return (
      (this.inFlightLww.get(inFlightPutSlot(mapName, key))?.some((e) => isHeld(e.stamp)) ??
        false) ||
      this.opLog.some(
        (op) => op.key === key && isPendingLww(op, mapName) && isHeld(op.record?.timestamp),
      )
    );
  }

  /**
   * Drops expired LWW records from memory and from storage (TG-TTL-002).
   *
   * A key with an unsynced PUT is kept: dropping it would let a walk pull the
   * server's older value back and show it until the PUT lands. It stays hidden
   * by `get` and goes on the first run after its acknowledgement.
   *
   * A leaf response may `put` a key while this run `remove`s it, and the two may
   * settle in either order. Memory is right either way; a record storage keeps
   * is expired, hidden on reload and dropped by the first run, and one storage
   * lost comes back with the next walk.
   */
  private async pruneExpiredMaps(only?: string): Promise<void> {
    const names = only !== undefined ? [only] : [...this.maps.keys()];
    for (const name of names) {
      const map = this.maps.get(name);
      if (!(map instanceof LWWMap)) continue;

      const pendingPuts = this.pendingPutKeys(name);
      const removedKeys = map.pruneExpired((key) => pendingPuts.has(String(key)));
      for (const key of removedKeys) {
        // Removals are awaited one by one, and meanwhile a local write or a
        // leaf merge may have stored the key anew; that record is not ours to
        // erase.
        if (map.getRecord(key) !== undefined) continue;
        try {
          await this.storage.remove(`${name}:${key}`);
        } catch (err) {
          // The record reloads expired, hidden by `get`, and the first run drops it.
          logger.warn(
            { err, mapName: name, key },
            'Failed to remove an expired record from storage',
          );
        }
      }
    }
  }

  /**
   * Tags of this client's local removes in `mapName` that the server has
   * neither acknowledged nor refused, grouped by the key they were removed from.
   *
   * Built in one pass over the op log so that a sync response covering many keys
   * costs one scan, not one per key.
   *
   * Read from the op log on every call and never stored: an op that is
   * acknowledged or refused stops contributing at once.
   */
  private getPendingRemoveTagsByKey(mapName: string): Map<string, string[]> {
    const tagsByKey = new Map<string, string[]>();
    for (const op of this.pendingOrOps(mapName)) {
      if (op.opType === 'OR_REMOVE' && op.orTag !== undefined) {
        const tags = tagsByKey.get(op.key);
        if (tags) tags.push(op.orTag);
        else tagsByKey.set(op.key, [op.orTag]);
      }
    }
    return tagsByKey;
  }

  /** The OR ops of `mapName` in the op log that the server has neither acknowledged nor refused. */
  private pendingOrOps(mapName: string): OpLogEntry[] {
    const pending: OpLogEntry[] = [];
    for (const op of this.opLog) {
      if (
        op.mapName === mapName &&
        (op.opType === 'OR_ADD' || op.opType === 'OR_REMOVE') &&
        !op.synced &&
        op.rejected !== true
      ) {
        pending.push(op);
      }
    }
    return pending;
  }

  /**
   * Authoritative full-snapshot REPLACE resync for `mapName`. The server has FORGOTTEN
   * or found this client REGRESSED, so an additive merge could re-admit a record whose
   * tombstone was already pruned. Everything the map held before its sync init was sent
   * is dropped, in memory and on disk; what changed since stays, because the server's
   * snapshot may lack it and no later walk of this connection brings it.
   *
   * No pending op is discarded, whatever its stamp: it was sent before the snapshot was
   * asked for or is still owed to the server, and comparing clocks does not show that
   * the server has it. A write made offline goes before the risk that an op the server
   * has forgotten brings a removed value back (TG-OR-009).
   *
   * A storage call that rejects aborts the resync with memory whole.
   */
  private async replaceOrMapFromSnapshot(mapName: string): Promise<void> {
    // Whatever epoch was sent before did not keep the server from asking for this: that
    // ACK was lost or refused, and the snapshot can end with the same epoch (TG-OR-010).
    this.lastAckedEpoch = 0;
    await this.orMapStorage.reset(mapName);
    logger.info({ mapName }, 'ORMap REPLACE resync: dropped the local state from before the init');
  }

  /**
   * Idempotently write the eager `:ormap` existence marker for `mapName` (once per
   * session) before owed entries are written; the local-write seam stamps the marker
   * transactionally inside `recordOperation` instead. Keeping BOTH durable-write seams
   * marked is what makes the held-set snapshot complete for the add-only class.
   */
  private async ensureOrMapMarker(mapName: string): Promise<void> {
    if (this.markedOrMaps.has(mapName)) return;
    await this.storage.setMeta(orMapMarkerKey(mapName), 1);
    this.markedOrMaps.add(mapName);
  }

  /**
   * @internal Logs a write of the application that was not stored. That the storage
   * never opened is said once, by the open itself.
   */
  public reportFailedCommit(details: Record<string, unknown>, message: string): void {
    this.storage.afterRejection((neverOpened) =>
      logger[neverOpened ? 'debug' : 'error'](details, message),
    );
  }

  /**
   * Closes the engine for good.
   */
  public close(): void {
    // What the application registered goes first, so a closed engine tells nobody
    // anything and keeps none of the application's closures alive.
    this.recordSyncStateTracker.dispose();
    this.writeRejectionEmitter.clear();
    this.closeConnection();
  }

  /**
   * Closes the connection and ends what runs on it. After it the engine is either
   * closed for good or, by `resetConnection()`, goes on with a new connection.
   */
  private closeConnection(): void {
    this.closed = true;
    clearTimeout(this.authAnswerTimer);
    this.forgetFailedSyncs();
    if (this.pruneTimer) {
      clearInterval(this.pruneTimer);
      this.pruneTimer = null;
    }

    // Cancel any pending grace timer before tearing down — prevents stale
    // timer callbacks from firing after the engine is closed or recreated.
    if (this.authRequiredGraceTimer) {
      clearTimeout(this.authRequiredGraceTimer);
      this.authRequiredGraceTimer = null;
    }

    this.webSocketManager.close();

    // Cancel pending overflow resubscribes so no QUERY_SUB is sent after close.
    this.queryManager.close();

    // Cancel pending Write Concern promises (delegates to WriteConcernManager)
    this.writeConcernManager.cancelAllWriteConcernPromises(new Error('SyncEngine closed'));

    // No disconnect event reports this end of the connection.
    this.lockManager.onConnectionLost();

    // Clean up SearchClient
    this.searchClient.close(new Error('SyncEngine closed'));

    // Clean up SqlClient
    this.sqlClient.close(new Error('SyncEngine closed'));

    // Clean up VectorSearchClient
    this.vectorSearchClient.close(new Error('SyncEngine closed'));

    // Clean up HybridSearchClient
    this.hybridSearchClient.close(new Error('SyncEngine closed'));

    this.clearResendTimer();
    this.stopOpLogReadWatch();
    this.orMapStorage.stopWatches();
    this.clearRefresh();
    this.stopExpiryRecovery();
    if (this.floorsTimer) clearTimeout(this.floorsTimer);
    this.floorsTimer = null;

    // One last attempt for every row that waits for its delete: at once, or after
    // the delete in flight.
    if (this.retireTimer) clearTimeout(this.retireTimer);
    this.retireTimer = null;
    this.failedRetireAttempts = 0;
    this.lastRetireAttemptDue = this.retireInFlight;
    this.drainRetiring();

    // The one place the sent-batch registry is emptied. Neither a lost
    // connection nor a new authentication does it: an ack for a batch sent
    // before either can still arrive and has to find its entry.
    this.inFlightBatches.clear();
    this.outgoing.reset();

    this.stateMachine.transition(SyncState.DISCONNECTED);
    logger.info('SyncEngine closed');
  }

  /**
   * Reset the state machine and connection.
   * Use after fatal errors to start fresh.
   */
  public resetConnection(): void {
    this.closeConnection();
    // Closing detaches the socket before closing it, so no disconnect event reports
    // the loss.
    this.handleConnectionLost();
    // The engine stays in use after a reset, and so do its open maps.
    this.closed = false;
    this.watchOpLogRead();
    this.orMapStorage.watchLoads();
    if ([...this.maps.values()].some((map) => map instanceof LWWMap)) {
      this.startPruneTimer();
    }
    this.stateMachine.reset();
    this.webSocketManager.reset();
    this.webSocketManager.connect();
  }

  // ============================================
  // Failover Support Methods
  // ============================================

  /**
   * Wait for a partition map update from the connection provider.
   * Used when an operation fails with NOT_OWNER error and needs
   * to wait for an updated partition map before retrying.
   *
   * @param timeoutMs - Maximum time to wait (default: 5000ms)
   * @returns Promise that resolves when partition map is updated or times out
   */
  public waitForPartitionMapUpdate(timeoutMs: number = 5000): Promise<void> {
    return new Promise((resolve) => {
      const timeout = setTimeout(resolve, timeoutMs);
      const connectionProvider = this.webSocketManager.getConnectionProvider();

      const handler = () => {
        clearTimeout(timeout);
        connectionProvider.off('partitionMapUpdated', handler);
        resolve();
      };

      connectionProvider.on('partitionMapUpdated', handler);
    });
  }

  /**
   * Wait for the connection to be available.
   * Used when an operation fails due to connection issues and needs
   * to wait for reconnection before retrying.
   *
   * @param timeoutMs - Maximum time to wait (default: 10000ms)
   * @returns Promise that resolves when connected or rejects on timeout
   */
  public waitForConnection(timeoutMs: number = 10000): Promise<void> {
    return new Promise((resolve, reject) => {
      const connectionProvider = this.webSocketManager.getConnectionProvider();

      // If already connected, resolve immediately
      if (connectionProvider.isConnected()) {
        resolve();
        return;
      }

      const timeout = setTimeout(() => {
        connectionProvider.off('connected', handler);
        reject(new Error('Connection timeout waiting for reconnection'));
      }, timeoutMs);

      const handler = () => {
        clearTimeout(timeout);
        connectionProvider.off('connected', handler);
        resolve();
      };

      connectionProvider.on('connected', handler);
    });
  }

  /**
   * Wait for a specific sync state.
   * Useful for waiting until fully connected and synced.
   *
   * @param targetState - The state to wait for
   * @param timeoutMs - Maximum time to wait (default: 30000ms)
   * @returns Promise that resolves when state is reached or rejects on timeout
   */
  public waitForState(targetState: SyncState, timeoutMs: number = 30000): Promise<void> {
    return new Promise((resolve, reject) => {
      // If already in target state, resolve immediately
      if (this.stateMachine.getState() === targetState) {
        resolve();
        return;
      }

      const timeout = setTimeout(() => {
        unsubscribe();
        reject(new Error(`Timeout waiting for state ${targetState}`));
      }, timeoutMs);

      const unsubscribe = this.stateMachine.onStateChange((event) => {
        if (event.to === targetState) {
          clearTimeout(timeout);
          unsubscribe();
          resolve();
        }
      });
    });
  }

  /**
   * Check if the connection provider is connected.
   * Convenience method for failover logic.
   */
  public isProviderConnected(): boolean {
    return this.webSocketManager.getConnectionProvider().isConnected();
  }

  /**
   * Get the connection provider for direct access.
   * Use with caution - prefer using SyncEngine methods.
   */
  public getConnectionProvider(): IConnectionProvider {
    return this.webSocketManager.getConnectionProvider();
  }

  private async resetMap(mapName: string): Promise<void> {
    const map = this.maps.get(mapName);
    // A name with no map in memory may still have OR entries on disk, so only an LWW
    // map is left out.
    if (map instanceof LWWMap) map.clear();
    else await this.orMapStorage.reset(mapName);
    this.markedOrMaps.delete(mapName);
    // What an OR-Map holds after its reset is stored again by the storage of the map.
    if (map instanceof ORMap) return;

    // Clear storage
    const allKeys = await this.storage.getAllKeys();
    const mapKeys = allKeys.filter((k) => k.startsWith(mapName + ':'));
    for (const key of mapKeys) {
      await this.storage.remove(key);
    }
    // The session guard was dropped above so a later write re-stamps the marker. The
    // reserved OR-Map meta (`:ormap` existence marker + `:tombstones` set, and the
    // attribution buckets emptied above) is left in place: the meta interface has no delete primitive (only setMeta, which
    // stores undefined rather than removing the key), and a lingering marker only
    // makes a fully-cleared map a self-healing PHANTOM in the next snapshot —
    // included with coverage 0, then cleared to nothing and its empty sync conveys
    // a covering epoch that advances coverage. Over-conservative, never incorrect,
    // and pre-existing for `:tombstones`. A real meta-delete (`removeMeta`) is
    // tracked as a follow-up rather than paid for with an adapter-wide cascade here.
    logger.info(
      { mapName, removedStorageCount: mapKeys.length },
      'Reset map: Cleared memory and storage',
    );
  }

  // ============ Heartbeat Methods (delegate to WebSocketManager) ============

  /**
   * Returns the last measured round-trip time in milliseconds.
   * Returns null if no PONG has been received yet. While a PONG waits behind a
   * long transfer in the server's queue, this reads that transfer time rather
   * than the link's round trip.
   */
  public getLastRoundTripTime(): number | null {
    return this.webSocketManager.getLastRoundTripTime();
  }

  /**
   * Returns true if the connection is considered healthy based on heartbeat.
   * A connection is healthy if it's online, authenticated, and its heartbeat has
   * not expired (TG-WS-003): expiry needs a PING outstanding and strictly more
   * than the timeout since the last inbound message of any type, not only a
   * PONG. So exactly the timeout still reads healthy, and with no PING
   * outstanding (the last one was answered, e.g. a backgrounded tab whose timer
   * has not ticked since) the connection reads healthy at any age.
   */
  public isConnectionHealthy(): boolean {
    return this.webSocketManager.isConnectionHealthy();
  }

  // ============ Backpressure Methods (delegated to BackpressureController) ============

  /**
   * Get the current number of pending (unsynced) operations.
   * Delegates to BackpressureController.
   */
  public getPendingOpsCount(): number {
    return this.backpressureController.getPendingOpsCount();
  }

  /**
   * Wait until a specific local op has been confirmed applied by the server.
   *
   * Resolves `'synced'` once the op identified by `opId` is acknowledged (the
   * server applied it). Acknowledged ops are flipped `synced=true` and then
   * spliced out of the in-memory `opLog` (see {@link handleOpAck}); therefore an
   * op that is **absent** from `opLog` has already been acked — that is treated
   * as `'synced'`, not as "unknown".
   *
   * Resolves `'offline'` the moment the client is not online with the op still
   * pending — so a caller (e.g. the MCP `mutate` tool) can fail fast with an
   * honest "queued locally, not yet durable" instead of blocking for the whole
   * timeout. Resolves `'timeout'` if the op stays pending past `timeoutMs` while
   * online (server slow / unreachable mid-flight).
   *
   * This is the authoritative "did the server take my write?" signal for plain
   * map writes. Per-op Write Concern promises only resolve when the server
   * returns per-op `results`, which the single-server OP_BATCH path does not — so
   * this op-log/ACK projection is the correct primitive for confirming a write.
   *
   * Resolves `'rejected'` when the server permanently refused the op. That check
   * runs FIRST, before the absent-op fast path described above, and it has to:
   * retirement deletes the refused op, so the fast path would otherwise read its
   * absence as an ack and report a refused write as synced — manufacturing
   * exactly the dishonesty the refusal registry exists to remove. The registry is
   * therefore consulted for an op that is gone, and the sticky flag on the entry
   * for an op still held (TG-SYNC-001 clause d).
   */
  public async waitForOpSynced(
    opId: string,
    timeoutMs: number,
  ): Promise<'synced' | 'offline' | 'timeout' | 'rejected'> {
    const deadline = Date.now() + timeoutMs;

    // Terminal refusals are consulted BEFORE the absent-op fast path below, and
    // the order is the whole point: retiring a refused op REMOVES it, so the fast
    // path would read the absence as "acked and compacted" and answer 'synced'
    // for a write the server explicitly refused.
    if (this.rejectedOps.has(opId)) return 'rejected';

    // Capture the op object ONCE by id, then poll ITS `synced` flag — do NOT
    // re-find by id each tick. The distinction matters for correctness:
    //
    //   - On ack, handleOpAck flips `synced = true` on this exact object BEFORE
    //     compacting it out of the array, so the captured reference observes the
    //     ack even after the splice.
    //   - When an op leaves opLog UNACKED — backpressure drop-oldest evicting an
    //     unsynced op — its `synced` flag stays false on this captured object. So
    //     we correctly report timeout/offline, never a false 'synced'. A
    //     re-find-by-id would instead see the op ABSENT and wrongly conclude it
    //     was acked — reporting a write as durable that the server never confirmed.
    //
    // If the op is already absent at this first lookup, it was acked + compacted
    // in the brief gap since recordOperation appended it (the fast-ack path — the
    // only way an op leaves opLog between append and this immediate check, since
    // drop/reset require backpressure buildup or a reconnect that cannot occur in
    // that window). That is a genuine ack ⇒ 'synced'.
    const op = this.outgoing.get(opId);
    if (!op) return 'synced';

    while (op.synced !== true) {
      // A refusal that lands while we wait is terminal: report it instead of
      // spinning to the deadline and calling a refused write a timeout.
      if (op.rejected === true || this.rejectedOps.has(opId)) return 'rejected';
      // Fail fast when offline with the op still pending: it will only sync on a
      // future reconnect, so there is nothing to wait for here.
      if (!this.isOnline()) return 'offline';
      if (Date.now() >= deadline) return 'timeout';
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    return 'synced';
  }

  /**
   * Get the current backpressure status.
   * Delegates to BackpressureController.
   */
  public getBackpressureStatus(): BackpressureStatus {
    return this.backpressureController.getBackpressureStatus();
  }

  /**
   * Returns true if writes are currently paused due to backpressure.
   * Delegates to BackpressureController.
   */
  public isBackpressurePaused(): boolean {
    return this.backpressureController.isBackpressurePaused();
  }

  /**
   * Subscribe to backpressure events. Delegates to BackpressureController.
   * The listener type narrows by event name (see overloads).
   * @returns Unsubscribe function
   */
  public onBackpressure(
    event: 'backpressure:high' | 'backpressure:low',
    listener: (event: BackpressureThresholdEvent) => void,
  ): () => void;
  public onBackpressure(
    event: 'operation:dropped',
    listener: (event: OperationDroppedEvent) => void,
  ): () => void;
  public onBackpressure(
    event: 'backpressure:paused' | 'backpressure:resumed',
    listener: () => void,
  ): () => void;
  public onBackpressure(
    event:
      | 'backpressure:high'
      | 'backpressure:low'
      | 'backpressure:paused'
      | 'backpressure:resumed'
      | 'operation:dropped',
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- implementation signature must be broad enough to cover all narrowing overloads
    listener: (event?: any) => void,
  ): () => void {
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- delegating across the overloaded boundary; runtime dispatch is purely by event string
    return this.backpressureController.onBackpressure(event as any, listener as any);
  }

  // ============================================
  // Write Concern Methods
  // ============================================

  /**
   * Register a pending Write Concern promise for an operation.
   * Delegates to WriteConcernManager.
   *
   * @param opId - Operation ID
   * @param timeout - Timeout in ms (default: 5000)
   * @returns Promise that resolves with the Write Concern result
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- write concern result is a raw server ACK payload whose shape depends on write concern level
  public registerWriteConcernPromise(opId: string, timeout: number = 5000): Promise<any> {
    return this.writeConcernManager.registerWriteConcernPromise(opId, timeout);
  }

  // ============================================
  // PN Counter Methods - Delegates to CounterManager
  // ============================================

  /**
   * Subscribe to counter updates from server.
   * Delegates to CounterManager.
   * @param name Counter name
   * @param listener Callback when counter state is updated. It may return the entries
   *   that are higher here, which are sent if the state answered a request
   * @returns Unsubscribe function
   */
  public onCounterUpdate(name: string, listener: CounterListener): () => void {
    return this.counterManager.onCounterUpdate(name, listener);
  }

  /**
   * Request initial counter state from server.
   * Delegates to CounterManager.
   * @param name Counter name
   */
  public requestCounter(name: string): void {
    this.counterManager.requestCounter(name);
  }

  /**
   * Sync local counter state to server.
   * Delegates to CounterManager.
   * @param name Counter name
   * @param state Counter state to sync
   */
  public syncCounter(name: string, state: PNCounterState): void {
    this.counterManager.syncCounter(name, state);
  }

  // ============================================
  // Event Journal Methods
  // ============================================

  /** Message listeners for journal and other generic messages */
  private messageListeners: Set<(message: unknown) => void> = new Set();

  /**
   * Subscribe to all incoming messages.
   * Used by EventJournalReader to receive journal events.
   *
   * @param event Event type (currently only 'message')
   * @param handler Message handler
   */
  public on(event: 'message', handler: (message: unknown) => void): void {
    if (event === 'message') {
      this.messageListeners.add(handler);
    }
  }

  /**
   * Unsubscribe from incoming messages.
   *
   * @param event Event type (currently only 'message')
   * @param handler Message handler to remove
   */
  public off(event: 'message', handler: (message: unknown) => void): void {
    if (event === 'message') {
      this.messageListeners.delete(handler);
    }
  }

  /**
   * Send a message to the server.
   * Public method for EventJournalReader and other components.
   *
   * @param message Message object to send
   */
  public send(message: unknown): void {
    this.sendMessage(message);
  }

  /**
   * Emit message to all listeners.
   * Called internally when a message is received.
   */
  private emitMessage(message: unknown): void {
    for (const listener of this.messageListeners) {
      try {
        listener(message);
      } catch (e) {
        logger.error({ err: e }, 'Message listener error');
      }
    }
  }

  // ============================================
  // Full-Text Search Methods - Delegates to SearchClient
  // ============================================

  /**
   * Perform a one-shot BM25 search on the server.
   * Delegates to SearchClient.
   *
   * @param mapName Name of the map to search
   * @param query Search query text
   * @param options Search options (limit, minScore, boost)
   * @returns Promise resolving to search results
   */
  public async search<T>(
    mapName: string,
    query: string,
    options?: SearchOptions,
  ): Promise<SearchResult<T>[]> {
    return this.searchClient.search<T>(mapName, query, options);
  }

  // ============================================
  // SQL Query API
  // ============================================

  /**
   * Execute a SQL query on the server via DataFusion.
   * Delegates to SqlClient.
   *
   * @param query SQL query string
   * @returns Promise resolving to { columns, rows }
   */
  public async sql(query: string): Promise<SqlQueryResult> {
    return this.sqlClient.sql(query);
  }

  // ============================================
  // Vector Search API
  // ============================================

  /**
   * Perform an ANN vector search on the server.
   * Delegates to VectorSearchClient.
   *
   * @param mapName Name of the map / HNSW index to search
   * @param queryVector Query vector as Float32Array or number[]
   * @param options Search options (k, efSearch, etc.)
   * @returns Promise resolving to ranked VectorSearchClientResult[]
   */
  public async vectorSearch(
    mapName: string,
    queryVector: Float32Array | number[],
    options?: VectorSearchClientOptions,
  ): Promise<VectorSearchClientResult[]> {
    return this.vectorSearchClient.vectorSearch(mapName, queryVector, options);
  }

  // ============================================
  // Hybrid Search API
  // ============================================

  /**
   * Perform a tri-hybrid search (exact + fullText + semantic via RRF) on the server.
   * Delegates to HybridSearchClient.
   *
   * @param mapName Name of the map to search
   * @param queryText Search query text
   * @param options Search options (methods, k, queryVector, etc.)
   * @returns Promise resolving to ranked HybridSearchClientResult[]
   */
  public async hybridSearch(
    mapName: string,
    queryText: string,
    options?: HybridSearchClientOptions,
  ): Promise<HybridSearchClientResult[]> {
    return this.hybridSearchClient.hybridSearch(mapName, queryText, options);
  }

  /**
   * Get the per-record sync-state tracker. Used by QueryHandle to project
   * sync-state snapshots filtered to its result-set keys, and by the
   * useSyncState React hook for ad-hoc per-key reads.
   */
  public getRecordSyncStateTracker(): RecordSyncStateTracker {
    return this.recordSyncStateTracker;
  }

  /**
   * Handle a per-operation refusal from the server (permission denied, schema
   * violation, oversized value, ...).
   *
   * A refusal the server marks `permanent` is terminal, and the op is retired:
   * retrying it can never succeed, so leaving it pending would re-send it
   * forever while `confirmWrite` reported a timeout. A refusal that is not
   * permanent is deliberately left alone — the op stays pending and the resend
   * timer sends it again, which is the correct handling of a transient failure.
   */
  private handleOpRejected(message: OpRejectedMessage): void {
    this.refuseOp(message.payload);
    if (message.payload.permanent === true) this.sendUnsent();
  }

  /** Applies a refusal, the server's or this client's own of an op it cannot send. */
  private refuseOp({ opId, reason, code, permanent }: OpRejectedMessage['payload']): void {
    // Release the Write Concern waiter on both dispositions: a caller blocked on
    // this op must learn the server said no, terminally or not. FIRE_AND_FORGET
    // is the honest achieved level — a refused op achieved nothing.
    this.writeConcernManager.resolveWriteConcernPromise(opId, {
      opId,
      success: false,
      achievedLevel: 'FIRE_AND_FORGET',
      error: reason,
    });

    // Absent `permanent` means a server that predates the per-op verdict
    // contract: read as retryable, which is this client's historical behaviour
    // and the safe direction (a retryable read of a terminal refusal wastes a
    // re-send; a terminal read of a transient one discards a good write).
    this.answeredSend(opId);
    if (permanent !== true) {
      logger.warn({ opId, reason, code }, 'Operation rejected by server (retryable)');
      return;
    }

    // Before the application is told, so its listener reads the rows without the write.
    this.queryManager.ownWriteRefused(opId);
    this.retireRejectedOp(opId, reason, code);
    // The server never had the op: the key ends on what the server sent
    // meanwhile, if anything (TG-LWW-002).
    const op = this.outgoing.get(opId);
    if (op && (op.opType === 'PUT' || op.opType === 'REMOVE')) {
      if (!this.isLwwPending(op.mapName, op.key)) {
        const writes = new Map<string, unknown>();
        this.settleLwwKey(op.mapName, op.key, writes, false);
        this.persistAdopted(writes);
      }
    }
  }

  /**
   * Retire an op the server permanently refused: flag it, record the refusal and
   * queue its row for deletion; once the row is deleted, the op is spliced out of
   * the op log and backpressure is released.
   *
   * That release is not decoration. When a server refuses every op of a flush it
   * sends the refusals and NO acknowledgement at all, so `handleOpAck` — the only
   * other place backpressure is released — never runs, and a client at the
   * high-water mark would stay pinned there with an empty pending set.
   */
  private retireRejectedOp(opId: string, reason: string, code?: number): void {
    // Idempotent and retroactive. Flushes are not serialised and the server
    // dispatches frames from several tasks, so the same op can be refused twice.
    // A duplicate must produce no second refusal record and no second durable
    // delete. A refused op whose id addresses no row stays in the op log, is sent
    // again, and is reported here each time it is refused.
    const alreadyRecorded = this.rejectedOps.has(opId);
    const op = this.outgoing.get(opId);
    if (alreadyRecorded && (this.retiring.has(opId) || !op)) {
      logger.debug({ opId }, 'Duplicate refusal for an already-retired op — ignored');
      return;
    }
    // By id: the op may be gone from memory, and its origin is the one it was issued under.
    this.opOrigins.notAccepted(opId);

    if (op) {
      // Sticky terminal flag, set on the SAME object the op log holds: an
      // in-flight waitForOpSynced captured this reference and observes the
      // refusal through it even after the splice below.
      op.rejected = true;
      this.outgoing.ended(op);
    } else {
      // A legitimate race, not an anomaly: the op may have been evicted by
      // drop-oldest backpressure.
      // The refusal is still true, so it is recorded rather than swallowed —
      // otherwise a later confirmWrite would answer for a write nobody refused.
      logger.debug({ opId, reason, code }, 'Refusal names an op the client no longer holds');
    }

    if (!alreadyRecorded) {
      // The op is passed along because this runs BEFORE the durable delete and
      // the splice below: the refused value can still be read off it here, and
      // nowhere later.
      this.recordRejection(opId, { mapName: op?.mapName, key: op?.key, reason, code }, op);
      logger.warn({ opId, reason, code }, 'Operation permanently refused');
    }

    if (!op) return;

    this.retireRows([opId]);
    if (!this.retiring.has(opId)) {
      // A delete addresses a durable row by its numeric auto-increment id, so a
      // non-numeric id cannot be deleted at all. Keep the op in memory, visibly
      // flagged, instead of splicing it away: nothing is silently skipped, and
      // confirmWrite still answers from the refusal registry. Throwing would
      // abandon the rest of the frame — a message handler, unlike a resync, has
      // no transaction to abort.
      logger.error(
        { opId },
        'Refused op has a non-numeric id and cannot be deleted durably — keeping it in memory, marked rejected',
      );
    }
  }

  /**
   * Record a terminal refusal, evicting the oldest entry once the registry is
   * full. Map iteration is insertion-ordered, so the first key is the oldest.
   *
   * The single point at which a refusal becomes visible to the application:
   * its one caller is guarded so that this runs exactly once per terminal
   * refusal, which is what makes "one event per refused write" a property of
   * the call graph rather than of listener bookkeeping.
   */
  private recordRejection(opId: string, record: RejectedOpRecord, op?: OpLogEntry): void {
    this.rejectedOps.set(opId, record);
    while (this.rejectedOps.size > SyncEngine.REJECTED_OPS_REGISTRY_LIMIT) {
      const oldest = this.rejectedOps.keys().next().value;
      if (oldest === undefined) break;
      this.rejectedOps.delete(oldest);
    }
    this.publishWriteRejection(opId, record, op);
  }

  /**
   * Present a terminal refusal to the application: emit it on
   * {@link SyncEngine.onWriteRejected} and mark the record conflicted for
   * `useSyncState`.
   *
   * Both happen here, at one site, so an application integrates the surface
   * once (or not at all) and still gets the per-record state for free.
   *
   * Synchronous and allocation-light on purpose: this runs inside the message
   * handler, before the durable delete is even queued, because the refused op
   * is the only place the attempted value can still be read from.
   */
  private publishWriteRejection(opId: string, record: RejectedOpRecord, op?: OpLogEntry): void {
    const { mapName, key, reason, code } = record;
    // Read the value out of the op now rather than handing out the op itself,
    // which is about to be deleted and spliced away.
    const attemptedValue = op?.record !== undefined ? op.record.value : op?.orRecord?.value;
    // The refused write's own clock, so the event's identity and the tracker's
    // supersede comparison both speak about the write rather than about when
    // the answer happened to arrive. A refusal naming an op the client no
    // longer holds has no such clock, and falls back to the observation time.
    const timestamp = op?.timestamp ?? this.hlc.now();

    const rejection: WriteRejection = {
      // The op id, always: on the retroactive path there is no op to build the
      // `mapName:key:millis:counter` form from, and an id derived from unknown
      // parts would collide with every other unknown-target refusal.
      id: opId,
      // Empty when the refusal names an op the client no longer holds — the
      // refusal is still true, only its target cannot be recovered.
      mapName: mapName ?? '',
      key: key ?? '',
      attemptedValue,
      cause: writeRejectionCauseFromCode(code),
      reason,
      // Keep-and-present: no path rolls a locally-applied write back because
      // the server refused it.
      keptLocally: true,
      // Always `false`: every refusal built here is for a write the server never
      // acknowledged. A write that was acknowledged and then lost by the server
      // is not detected by anything on the client yet, so no emitter can
      // truthfully say `true`, nor give `cause: 'write_lost'`.
      previouslyAcked: false,
      timestamp,
    };

    this.writeRejectionEmitter.emit(rejection);

    // Feed the per-record tracker only when the target is known: a slot keyed by
    // two empty strings would be a record no application can ever look up. Not
    // the event object: a listener has had it and may have changed it.
    if (mapName && key) {
      this.recordSyncStateTracker.onRejection({ mapName, key, timestamp });
    }
  }

  /**
   * Subscribe to writes the server permanently refused.
   *
   * @param listener Called once per refused write, synchronously.
   * @returns Unsubscribe function.
   */
  public onWriteRejected(listener: WriteRejectionListener): () => void {
    return this.writeRejectionEmitter.subscribe(listener);
  }

  /**
   * The terminal refusal recorded for `opId`, if the server permanently refused
   * that op in this session and the record has not yet been evicted.
   *
   * Session-scoped: refusals do not survive a reload, so after one a refused
   * record reads as synced while holding a value the server rejected. The
   * registry lives in memory only; nothing durable records a refusal, so a
   * caller that needs the answer across reloads must persist it itself.
   */
  public getOpRejection(opId: string): RejectedOpRecord | undefined {
    return this.rejectedOps.get(opId);
  }

  /** How many terminal refusals the registry currently retains (bounded). */
  public getRejectedOpCount(): number {
    return this.rejectedOps.size;
  }

  /**
   * Handle generic error message from server.
   */
  private handleError(message: ErrorMessage): void {
    const { code, message: errorMessage, details } = message.payload;
    if (this.syncRequestFailed(code, details)) return;
    logger.error({ code, message: errorMessage, details }, 'Server error received');
  }

  /**
   * Takes an error that names a request of a map's sync walk. The walk waits for that
   * answer, so the request is sent again (TG-SYNC-006), together with the others that
   * failed meanwhile and after a delay that grows while nothing is answered. A refusal
   * that a repeat cannot change is reported once per map, and the map stays as it is.
   * @returns whether the error names such a request
   */
  private syncRequestFailed(code: number, details: unknown): boolean {
    const { type, mapName, path } = (details ?? {}) as Record<string, string>;
    if (!SYNC_REQUEST.test(type)) return false;
    if (PERMANENT_SYNC_CODES.includes(code)) {
      if (!type.startsWith('OR')) this.merkleSyncHandler.requestRefused(mapName);
      if (!this.refusedSyncMaps.has(mapName)) {
        this.refusedSyncMaps.add(mapName);
        logger.error({ code, mapName }, 'Map sync refused');
      }
      return true;
    }
    // As it was, and not counted in the walk again. Only an OR init is built anew.
    const lastSyncTimestamp = this.lastSyncTimestamp;
    this.failedSyncs.set([type, mapName, path].join('\0'), () =>
      type === 'ORMAP_SYNC_INIT'
        ? void this.syncOrMap(mapName, this.connectionGeneration, true)
        : void this.sendMessage(
            path === undefined
              ? { type, mapName, lastSyncTimestamp }
              : { type, payload: { mapName, path } },
          ),
    );
    this.syncRepeatTimer ??= unrefTimer(
      setTimeout(
        () => {
          this.syncRepeatTimer = undefined;
          this.syncRepeatMs = Math.min(this.syncRepeatMs * 2, SYNC_REPEAT_MAX_MS);
          const repeats = [...this.failedSyncs.values()];
          this.failedSyncs.clear();
          logger.warn({ count: repeats.length }, 'Repeating failed sync requests');
          for (const again of repeats) again();
        },
        this.syncRepeatMs * (0.5 + Math.random() / 2),
      ),
    );
    return true;
  }
}

/** The longest the walk of an LWW map waits for the map's restore from storage. */
const LWW_RESTORE_WAIT_MS = 5000;

/** The first and the longest delay before failed sync requests are sent again. */
const SYNC_REPEAT_MIN_MS = 1000;
const SYNC_REPEAT_MAX_MS = 30_000;

/** The refusals of a sync request that sending it again cannot change. */
const PERMANENT_SYNC_CODES = [400, 403, 413, 422, 501];

/** The requests of a map's sync walk. */
const SYNC_REQUEST = /^(ORMAP_)?(SYNC_INIT|MERKLE_REQ_BUCKET)$/;

/** The answers to them. */
const SYNC_ANSWER = /^(ORMAP_)?SYNC_RESP_/;

/** Registry key of one map's key; NUL cannot occur in a map name. */
function inFlightPutSlot(mapName: string, key: string): string {
  return `${mapName}\u0000${key}`;
}

/** Whether op-log row id `a` was issued after `b`; false when either is not a decimal row id. */
function opIdAfter(a: string, b: string): boolean {
  const rowId = /^[0-9]+$/;
  return rowId.test(a) && rowId.test(b) && BigInt(a) > BigInt(b);
}

/** An op-log LWW op of `mapName` the server has neither acknowledged nor refused. */
function isPendingLww(op: OpLogEntry, mapName: string): boolean {
  return (
    op.mapName === mapName &&
    (op.opType === 'PUT' || op.opType === 'REMOVE') &&
    !op.synced &&
    op.rejected !== true
  );
}

/** The higher-stamped of two LWW records. */
function laterLwwRecord(
  a: LWWRecord<unknown> | undefined,
  b: LWWRecord<unknown> | undefined,
): LWWRecord<unknown> | undefined {
  if (!a) return b;
  if (!b) return a;
  return HLC.compare(b.timestamp, a.timestamp) > 0 ? b : a;
}

/**
 * The server's record of an own LWW op: its record (a tombstone for a REMOVE)
 * under the stamp the server minted for it.
 */
function lwwRecordUnderStamp(
  opType: OpLogEntry['opType'],
  record: LWWRecord<unknown> | undefined,
  timestamp: Timestamp,
): LWWRecord<unknown> | undefined {
  if (opType === 'REMOVE') return { value: null, timestamp };
  if (opType === 'PUT' && record) return { ...record, timestamp };
  return undefined;
}

/** An op-log PUT of `mapName` the server has neither acknowledged nor refused. */
function isPendingPut(op: OpLogEntry, mapName: string): boolean {
  return op.mapName === mapName && op.opType === 'PUT' && !op.synced && op.rejected !== true;
}
