import type { Timestamp } from '@topgunbuild/core';
import { HLC, serialize, deserialize } from '@topgunbuild/core';
import type {
  IConnectionProvider,
  IConnection,
  ConnectionProviderEvent,
  ConnectionEventHandler,
} from '../types';
import { ConnectionReadyState } from './WebSocketConnection';
import { logger } from '../utils/logger';
import { MAX_FRAME_BYTES } from '../sync/opFrames';

/**
 * No-op IConnection for HTTP mode. Delegates send() to the provider's
 * internal queue so operations are flushed on the next HTTP poll cycle.
 */
class HttpConnection implements IConnection {
  constructor(private readonly provider: HttpSyncProvider) {}

  send(data: ArrayBuffer | Uint8Array | string): void {
    if (typeof data === 'string') {
      // Convert string to Uint8Array for the provider's send() method
      const encoder = new TextEncoder();
      this.provider.send(encoder.encode(data));
    } else {
      this.provider.send(data instanceof ArrayBuffer ? new Uint8Array(data) : data);
    }
  }

  close(): void {
    // HTTP connections are stateless; close is a no-op
  }

  get readyState(): number {
    return this.provider.isConnected() ? ConnectionReadyState.OPEN : ConnectionReadyState.CLOSED;
  }
}

/**
 * Configuration for HttpSyncProvider.
 */
export interface HttpSyncProviderConfig {
  /** HTTP URL of the TopGun server (e.g., 'http://localhost:8080') */
  url: string;
  /** Client identifier for the server to track HLC state */
  clientId: string;
  /** Hybrid Logical Clock instance for causality tracking */
  hlc: HLC;
  /** JWT auth token for Authorization header */
  authToken?: string;
  /** Polling interval in milliseconds (default: 5000) */
  pollIntervalMs?: number;
  /** HTTP request timeout in milliseconds (default: 30000) */
  requestTimeoutMs?: number;
  /** Map names to sync deltas for on each poll */
  syncMaps?: string[];
  /** Custom fetch implementation for testing or platform compatibility */
  fetchImpl?: typeof fetch;
}

/** From a `connect()` on a provider without one to the next `close()`. */
interface Session {
  /** The request in flight; a session has at most one. */
  inFlight?: Promise<void>;
  /** Fails the request in flight at once, whatever its `fetch` does. */
  endRequest?: (reason: Error) => void;
}

/** One engine frame of operations, and the bytes it was handed over in. */
interface OpsFrame {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- operation shapes vary by type (PUT, REMOVE, OR_ADD, etc.); serialized to msgpack before sending
  ops: any[];
  size: number;
}

/** The ids of `ops`; an op without one is left out. */
// eslint-disable-next-line @typescript-eslint/no-explicit-any -- operation shapes vary by type; only the id is read
const idsOf = (ops: any[]): string[] =>
  ops.map((op) => op?.id).filter((id) => typeof id === 'string' && id.length > 0);

/**
 * HTTP-based connection provider for serverless environments.
 *
 * Implements IConnectionProvider by translating WebSocket-style send() calls
 * into queued operations that are flushed via HTTP POST /sync at regular
 * polling intervals. Responses are translated back into synthetic message
 * events that SyncEngine understands.
 *
 * This provider is completely stateless on the server side -- each request
 * carries the client's HLC state and the server computes deltas without
 * maintaining per-client state.
 *
 * It recovers by itself: from `connect()` to `close()` it polls, whatever the
 * polls give, and the first answered one after a failure establishes the
 * connection again. Nothing but `close()` stops it.
 */
export class HttpSyncProvider implements IConnectionProvider {
  /**
   * Frames travel over HTTP polling, whose acknowledgement carries the last
   * operation id and never a level. Declaring it tells the engine not to demand
   * one before it retires the answered batch (TG-SYNC-004).
   */
  readonly transport = 'http' as const;

  private readonly url: string;
  private readonly clientId: string;
  private readonly hlc: HLC;
  private readonly pollIntervalMs: number;
  private readonly requestTimeoutMs: number;
  private readonly syncMaps: string[];
  private readonly fetchImpl: typeof fetch;

  private authToken: string;
  private listeners: Map<ConnectionProviderEvent, Set<ConnectionEventHandler>> = new Map();
  private pollTimer: ReturnType<typeof setInterval> | null = null;

  /**
   * Queued operations to send on next poll, one entry per OP_BATCH (or CLIENT_OP)
   * the engine handed over. The boundaries are kept because the server answers a
   * whole request with one ack naming its last op, while the engine matches an
   * ack to the frame it sent; see the ack translation in doSyncRequest.
   */
  private pendingFrames: OpsFrame[] = [];
  /** The op that goes next got a 413 with other things beside it: now it goes without them. */
  private firstGoesAlone = false;
  /**
   * Op origin floors to report, the largest value seen per origin. Kept until a
   * request that carried a value at least as high succeeded: a floor is a promise
   * that stays true, so carrying it again costs nothing, and dropping it with a
   * failed request would lose it.
   */
  private pendingFloors = new Map<string, number>();
  /** Queued one-shot queries to send on next poll */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- query payload shape varies per query type; deserialized and dispatched at the handler layer
  private pendingQueries: any[] = [];
  /**
   * Ids of the ops queued here or in the request in flight. The engine flushes
   * on every establishment and resends what stays unanswered, while the same op
   * may still wait here behind a slow or failed request.
   */
  private heldOpIds: Set<string> = new Set();

  /** Per-map last sync timestamps for delta tracking */
  private lastSyncTimestamps: Map<string, Timestamp> = new Map();

  /** The open session; one that is not this is over, and nothing of it may act. */
  private session: Session | null = null;
  /** Whether the last HTTP request succeeded */
  private connected: boolean = false;
  /** Whether this session was connected before (for reconnected event) */
  private wasConnected: boolean = false;

  constructor(config: HttpSyncProviderConfig) {
    this.url = config.url.replace(/\/$/, ''); // Strip trailing slash
    this.clientId = config.clientId;
    this.hlc = config.hlc;
    this.authToken = config.authToken || '';
    this.pollIntervalMs = config.pollIntervalMs ?? 5000;
    this.requestTimeoutMs = config.requestTimeoutMs ?? 30000;
    this.syncMaps = config.syncMaps || [];
    this.fetchImpl = config.fetchImpl || globalThis.fetch.bind(globalThis);
  }

  /**
   * Start polling and send a first request at once, or join the one in flight.
   *
   * Rejects when that request fails, but the polling goes on: the connection is
   * established by the first answered poll. A caller that gives up after a
   * rejection must call `close()`, which is also what lets a Node process exit.
   *
   * On a connected provider it establishes the connection anew, so that a
   * listener attached since the last `connected` gets one of its own.
   */
  async connect(): Promise<void> {
    const session = (this.session ??= {});
    this.startPolling(session);
    if (this.connected) this.loseConnection(session);
    try {
      await this.request(session);
    } catch (err) {
      this.emit(session, 'error', err);
      throw err;
    }
  }

  /**
   * Get connection for a specific key.
   * Returns an HttpConnection that queues operations for the next poll cycle.
   */
  getConnection(_key: string): IConnection {
    return new HttpConnection(this);
  }

  /**
   * Get any available connection.
   * Returns an HttpConnection that queues operations for the next poll cycle.
   */
  getAnyConnection(): IConnection {
    return new HttpConnection(this);
  }

  /**
   * Check if connected (last HTTP request succeeded).
   */
  isConnected(): boolean {
    return this.connected;
  }

  /**
   * Get connected node IDs.
   * Returns ['http'] when connected, [] when not.
   */
  getConnectedNodes(): string[] {
    return this.connected ? ['http'] : [];
  }

  /**
   * Subscribe to connection events.
   */
  on(event: ConnectionProviderEvent, handler: ConnectionEventHandler): void {
    if (!this.listeners.has(event)) {
      this.listeners.set(event, new Set());
    }
    this.listeners.get(event)!.add(handler);
  }

  /**
   * Unsubscribe from connection events.
   */
  off(event: ConnectionProviderEvent, handler: ConnectionEventHandler): void {
    this.listeners.get(event)?.delete(handler);
  }

  /**
   * Send data via the HTTP sync provider.
   *
   * Deserializes the msgpackr binary to extract the message type and routes:
   * - OP_BATCH / CLIENT_OP: queued as operations for next poll
   * - AUTH: silently ignored (auth via HTTP header)
   * - SYNC_INIT: silently ignored (HTTP uses timestamp-based deltas)
   * - QUERY_SUB: queued as one-shot query for next poll
   * - All other types: silently dropped with debug log
   */
  send(data: ArrayBuffer | Uint8Array, _key?: string): void {
    try {
      // eslint-disable-next-line @typescript-eslint/no-explicit-any -- msgpack-decoded WebSocket message has no fixed TS type at the receive boundary; type is narrowed per message.type in the switch below
      const message = deserialize<any>(data instanceof ArrayBuffer ? new Uint8Array(data) : data);

      switch (message.type) {
        case 'OP_BATCH':
          if (message.payload?.ops?.length > 0) {
            this.queueFrame(message.payload.ops, data.byteLength);
          }
          this.keepFloors(message.payload?.opOriginFloors);
          break;

        case 'CLIENT_OP':
          if (message.payload) {
            this.queueFrame([message.payload], data.byteLength);
          }
          break;

        case 'AUTH':
          // Auth handled via HTTP Authorization header, ignore
          break;

        case 'SYNC_INIT':
          // HTTP uses timestamp-based deltas, not Merkle sync, ignore
          break;

        case 'QUERY_SUB':
          if (message.payload) {
            this.pendingQueries.push({
              queryId: message.payload.requestId || `q-${Date.now()}`,
              mapName: message.payload.mapName || message.mapName,
              filter: message.payload.query?.where || message.payload.where,
              limit: message.payload.query?.limit || message.payload.limit,
            });
          }
          break;

        default:
          logger.debug(
            { type: message.type },
            'HTTP sync provider: unsupported message type dropped',
          );
          break;
      }
    } catch (err) {
      logger.warn({ err }, 'HTTP sync provider: failed to deserialize message');
    }
  }

  /** Keep each floor of a floors frame, merged by max with what is kept. */
  private keepFloors(floors: unknown): void {
    if (typeof floors !== 'object' || floors === null) return;
    for (const [origin, floor] of Object.entries(floors)) {
      if (typeof floor !== 'number') continue;
      const kept = this.pendingFloors.get(origin);
      if (kept === undefined || floor > kept) this.pendingFloors.set(origin, floor);
    }
  }

  /**
   * Queue the ops of one engine frame, unless every one of them is held already.
   * A frame held in part is queued whole: the ack of a frame cut down to its
   * other ops would retire the engine's whole frame, and with it a held op that
   * was meanwhile answered without a verdict.
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- operation shapes vary by type (PUT, REMOVE, OR_ADD, etc.)
  private queueFrame(ops: any[], size: number): void {
    const ids = idsOf(ops);
    if (ids.length === ops.length && ids.every((id) => this.heldOpIds.has(id))) return;
    ids.forEach((id) => this.heldOpIds.add(id));
    this.pendingFrames.push({ ops, size });
  }

  /**
   * Establish the connection anew. No-op without a session (before `connect()`
   * and after `close()`). Neither the queued ops nor the request in flight are
   * given up: the server may have applied that request already.
   */
  forceReconnect(): void {
    if (!this.session) return;
    this.connect().catch((err) => {
      logger.error({ err }, 'HttpSyncProvider forceReconnect failed');
    });
  }

  /**
   * Close the HTTP sync provider.
   * Ends the session: no request, event or timer of it follows. Frames the server
   * did not answer are dropped here; the engine's op log still holds their writes.
   */
  async close(): Promise<void> {
    const session = this.session;
    this.session = null;
    this.stopPolling();
    this.pendingFrames = [];
    this.pendingQueries = [];
    this.firstGoesAlone = false;
    this.heldOpIds.clear();
    this.connected = false;
    this.wasConnected = false;
    session?.endRequest?.(new Error('HttpSyncProvider closed'));
    logger.info({ url: this.url }, 'HttpSyncProvider closed');
  }

  /**
   * Update the auth token (e.g., after token refresh).
   */
  setAuthToken(token: string): void {
    this.authToken = token;
  }

  /**
   * The request in flight, or a new one.
   *
   * @param follows made at once after an answered one, and not by the poll
   */
  private request(session: Session, follows = false): Promise<void> {
    if (this.session !== session) return Promise.reject(new Error('HttpSyncProvider closed'));
    return (session.inFlight ??= this.doSyncRequest(session, follows));
  }

  /**
   * Send an HTTP sync request with queued operations and receive deltas.
   *
   * A request carries at least one frame and as many as stay within the bound of one
   * together: the server refuses a body above 2 MiB whole, and the same frames would
   * go first in the next request. One large op leaves no room for the queries.
   */
  private async doSyncRequest(session: Session, follows: boolean): Promise<void> {
    const isAlone = this.firstGoesAlone;
    let size = 0;
    const past = this.pendingFrames.findIndex(
      (frame, i) => ((size += frame.size) > MAX_FRAME_BYTES || isAlone) && i > 0,
    );
    const frames = this.pendingFrames.splice(0, past < 0 ? Infinity : past);
    const operations = frames.flatMap((frame) => frame.ops);
    const queries =
      isAlone || frames[0]?.size > MAX_FRAME_BYTES ? [] : this.pendingQueries.splice(0);
    // What the bound left out goes at once after the answer.
    let goesOn = this.pendingFrames.length + this.pendingQueries.length > 0;
    const floors = isAlone ? {} : Object.fromEntries(this.pendingFloors);
    const syncMaps = isAlone ? [] : this.syncMaps;

    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- HTTP sync response is a msgpack-decoded object with optional fields
    let syncResponse: any;
    try {
      syncResponse = await this.exchange(session, operations, queries, floors, syncMaps);
    } catch (err) {
      if (this.session === session) {
        const [opId] = operations.length + queries.length === 1 ? idsOf(operations) : [];
        const is413 = opId !== undefined && (err as { status?: number }).status === 413;
        // The rest of the body may be what was too much. Without it the op is judged.
        const isTooLarge = is413 && syncMaps.length + Object.keys(floors).length === 0;
        this.firstGoesAlone = isAlone ? !isTooLarge : is413 && !isTooLarge;
        // The same ops go first in the next request. The server refuses a request
        // over its budget without taking tokens, so repeating it whole is what
        // gets it through; an empty probe in its place would spend them.
        if (!isTooLarge) this.pendingFrames.unshift(...frames);
        // Before the events, here and below: a connect() from one of their
        // handlers must not join a request that is over.
        session.inFlight = undefined;
        if (isTooLarge) {
          // Too large alone, the op would be refused for ever, whoever has the smaller
          // limit: the server or a proxy before it.
          this.heldOpIds.delete(opId);
          this.emitRefusal(session, opId, `HTTP 413 for a write of ${frames[0].size} bytes`, 413);
        }
        if (this.session === session) this.loseConnection(session);
      }
      throw err;
    }

    if (this.session === session) {
      this.firstGoesAlone = false;
      // A floor that rose while the request was in flight stays for the next one.
      for (const [origin, floor] of Object.entries(floors)) {
        if ((this.pendingFloors.get(origin) ?? Infinity) <= floor)
          this.pendingFloors.delete(origin);
      }
      // What was answered is the engine's again: an op the answer gives no
      // verdict on is handed over once more when it is due.
      this.heldOpIds = new Set(this.pendingFrames.flatMap((frame) => idsOf(frame.ops)));
      const queued = this.pendingFrames.length;
      this.translate(session, syncResponse, frames, operations, queries);
      // What the engine sends upon an ack goes at once too, once per poll: an application
      // that writes one key all the time would else make request after request.
      goesOn ||= !follows && this.pendingFrames.length > queued;
    }
    if (this.session !== session) throw new Error('HttpSyncProvider closed');

    session.inFlight = undefined;
    if (!this.connected) {
      const recovered = this.wasConnected;
      this.connected = true;
      this.wasConnected = true;
      this.emit(session, 'connected', 'http');
      if (recovered) this.emit(session, 'reconnected', 'http');
    }
    if (goesOn && this.session === session && !session.inFlight) this.poll(session, true);
  }

  /** Makes a request that nobody waits for. */
  private poll(session: Session, follows = false): void {
    this.request(session, follows).catch((err) => {
      logger.debug({ err }, 'HTTP sync poll failed');
    });
  }

  /** Tells the engine that an op was refused for good, as the WebSocket transport does. */
  private emitRefusal(session: Session, opId: string, reason: string, code?: number): void {
    const payload = { opId, reason, permanent: true, ...(code !== undefined && { code }) };
    this.emit(session, 'message', 'http', serialize({ type: 'OP_REJECTED', payload }));
  }

  /**
   * One request and its decoded answer. Everything else throws: a transport
   * failure, a non-OK status, an undecodable body, no complete answer within
   * `requestTimeoutMs`, `close()`.
   */
  private async exchange(
    session: Session,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- operation shapes vary by type
    operations: any[],
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- query shapes vary by type
    queries: any[],
    floors: Record<string, number>,
    mapNames: string[],
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- HTTP sync response is a msgpack-decoded object with optional fields
  ): Promise<any> {
    // Build syncMaps with lastSyncTimestamp per map
    const syncMaps = mapNames.map((mapName) => ({
      mapName,
      lastSyncTimestamp: this.lastSyncTimestamps.get(mapName) || {
        millis: 0,
        counter: 0,
        nodeId: '',
      },
    }));

    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- request body is a dynamic object assembled from optional fields; serialized to msgpack before sending
    const requestBody: any = {
      clientId: this.clientId,
      clientHlc: this.hlc.now(),
    };

    if (operations.length > 0) {
      requestBody.operations = operations;
    }
    if (syncMaps.length > 0) {
      requestBody.syncMaps = syncMaps;
    }
    if (queries.length > 0) {
      requestBody.queries = queries;
    }
    if (Object.keys(floors).length > 0) {
      requestBody.opOriginFloors = floors;
    }

    const bodyBytes = serialize(requestBody);
    // Create a fresh ArrayBuffer copy for fetch body compatibility
    const bodyBuffer = new ArrayBuffer(bodyBytes.byteLength);
    new Uint8Array(bodyBuffer).set(bodyBytes);

    const controller = new AbortController();
    const answer = async () => {
      const response = await this.fetchImpl(`${this.url}/sync`, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/x-msgpack',
          Authorization: `Bearer ${this.authToken}`,
        },
        body: bodyBuffer,
        signal: controller.signal,
      });
      if (!response.ok) {
        throw Object.assign(
          new Error(`HTTP sync request failed: ${response.status} ${response.statusText}`),
          { status: response.status },
        );
      }
      const decoded = deserialize(new Uint8Array(await response.arrayBuffer()));
      if (typeof decoded !== 'object' || decoded === null) {
        throw new Error('HTTP sync response is not an object');
      }
      return decoded;
    };

    let timeoutId: ReturnType<typeof setTimeout> | undefined;
    // Raced rather than left to the abort signal, which a fetch implementation may
    // ignore, and covering the body: while this request is in flight no other is
    // made, so one that never ended would end the polling. The race also takes
    // the result, and the rejection, of an answer that comes after its end.
    const ended = new Promise<never>((_resolve, reject) => {
      const endRequest = (reason: Error) => {
        reject(reason);
        controller.abort();
      };
      session.endRequest = endRequest;
      timeoutId = setTimeout(
        () => endRequest(new Error('HTTP sync request timed out')),
        this.requestTimeoutMs,
      );
    });
    try {
      return await Promise.race([answer(), ended]);
    } finally {
      clearTimeout(timeoutId);
    }
  }

  /**
   * Translate an answer into the messages the engine understands, in sections: an
   * exception in one is logged and the others still run. The request was answered
   * either way, and its acks in particular must not be lost to a bad record.
   */
  private translate(
    session: Session,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- HTTP sync response is a msgpack-decoded object with optional fields; type is narrowed by checking each field below
    syncResponse: any,
    frames: OpsFrame[],
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- operation shapes vary by type
    operations: any[],
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- query shapes vary by type
    queries: any[],
  ): void {
    const section = (name: string, run: () => void) => {
      try {
        run();
      } catch (err) {
        logger.error({ err, section: name }, 'HTTP sync: part of an answer was not processed');
      }
    };

    // Update server HLC
    section('serverHlc', () => {
      if (syncResponse.serverHlc) {
        this.hlc.update(syncResponse.serverHlc);
      }
    });

    section('errors', () => {
      // Per-op refusals, translated into the same OP_REJECTED frames the
      // WebSocket transport delivers, so SyncEngine sees ONE verdict model on both
      // transports and retirement needs no second code path.
      //
      // `context` names the request item an entry is attributed to, and the two
      // halves of a `/sync` response both write into it: the operations half puts
      // an operation id there, the queries half puts a query id there (an RBAC read
      // denial, a malformed cursor). Branching on presence alone would translate a
      // denied READ into a refusal of a write that was never refused, so the
      // translation is narrowed to ids THIS request actually sent as operations.
      // Every other entry — batch-level, or attributed to a query — is left exactly
      // as it was before per-op refusals existed: ignored by this provider.
      //
      // The two id namespaces are disjoint by construction (op ids are stringified
      // op-log integers, query ids are UUIDs or `q-<millis>`), but that is a
      // convention rather than a type, so an id claimed by both sets is ambiguous
      // and is never retired.
      //
      // An operation-attributed entry is always a permanent verdict: the server
      // fold attributes nothing else to a single operation. These are emitted
      // BEFORE the acknowledgement below, which is what preserves
      // refusal-before-ack ordering on this transport (TG-SYNC-002). A response
      // carrying refusals and no `ack` at all is normal, not a hang: the refusals
      // are then the whole exchange.
      if (Array.isArray(syncResponse.errors)) {
        const sentOpIds = new Set(idsOf(operations));
        const sentQueryIds = new Set<string>(
          queries
            .map((query) => query?.queryId)
            .filter((id): id is string => typeof id === 'string' && id.length > 0),
        );
        for (const error of syncResponse.errors) {
          const opId = error?.context;
          if (typeof opId !== 'string' || opId.length === 0) continue;
          if (sentQueryIds.has(opId)) {
            if (sentOpIds.has(opId)) {
              logger.warn(
                { context: opId },
                'HTTP sync provider: error context names both an operation and a query, not retiring',
              );
            }
            continue;
          }
          if (!sentOpIds.has(opId)) continue;
          this.emitRefusal(
            session,
            opId,
            typeof error.message === 'string' ? error.message : 'Rejected by server',
            typeof error.code === 'number' ? error.code : undefined,
          );
        }
      }
    });

    section('ack', () => {
      // Process operation acknowledgments. A results-less ack naming the request's
      // last op says the server accepted every op of the request (TG-SYNC-001), so
      // it is true of each engine frame the request carried, and is delivered as
      // one ack per frame: the engine retires an op only through an ack whose
      // lastId is the last op of a frame it sent; every other field of the ack is
      // kept on each of them. Any other ack is passed on as is.
      const ack = syncResponse.ack;
      if (
        ack &&
        !ack.results &&
        typeof ack.lastId === 'string' &&
        ack.lastId === operations[operations.length - 1]?.id
      ) {
        for (const { ops } of frames) {
          this.emit(
            session,
            'message',
            'http',
            serialize({ type: 'OP_ACK', payload: { ...ack, lastId: ops[ops.length - 1]?.id } }),
          );
        }
      } else if (ack) {
        this.emit(
          session,
          'message',
          'http',
          serialize({
            type: 'OP_ACK',
            payload: ack,
          }),
        );
      }
    });

    // Process deltas as server events
    for (const delta of Array.isArray(syncResponse.deltas) ? syncResponse.deltas : []) {
      section('delta', () => {
        // Emit each record as a server event
        for (const record of delta.records) {
          this.emit(
            session,
            'message',
            'http',
            serialize({
              type: 'SERVER_EVENT',
              payload: {
                mapName: delta.mapName,
                key: record.key,
                record: record.record,
                eventType: record.eventType,
              },
            }),
          );
        }
        // Only now: a delta cut short by a broken record or a close() is asked for again.
        if (this.session === session) {
          this.lastSyncTimestamps.set(delta.mapName, delta.serverSyncTimestamp);
        }
      });
    }

    // Process query results
    section('queryResults', () => {
      for (const result of syncResponse.queryResults ?? []) {
        this.emit(
          session,
          'message',
          'http',
          serialize({
            type: 'QUERY_RESP',
            payload: {
              requestId: result.queryId,
              results: result.results,
              hasMore: result.hasMore,
              nextCursor: result.nextCursor,
            },
          }),
        );
      }
    });
  }

  /**
   * The connection is lost, and the queries with it: the engine subscribes every
   * registered query again on the next establishment, so one sent again from here
   * would travel beside its own re-subscription.
   */
  private loseConnection(session: Session): void {
    this.pendingQueries = [];
    if (!this.connected) return;
    this.connected = false;
    this.emit(session, 'disconnected', 'http');
  }

  /**
   * Start the polling loop.
   */
  private startPolling(session: Session): void {
    if (this.pollTimer) return;

    // Deliberately ref'd. On this transport the polling interval is the only
    // thing that says "the client is open": there is no socket between polls.
    // An open WebSocket client holds a Node process through its socket handle;
    // an open HTTP client has to hold it the same way, or a process that only
    // listens for changes would exit in the gap between two polls. close()
    // clears it (stopPolling), and then nothing of this provider is left.
    this.pollTimer = setInterval(() => {
      if (!session.inFlight) this.poll(session);
    }, this.pollIntervalMs);
  }

  /**
   * Stop the polling loop.
   */
  private stopPolling(): void {
    if (this.pollTimer) {
      clearInterval(this.pollTimer);
      this.pollTimer = null;
    }
  }

  /**
   * Emit an event to all listeners, for as long as it is true: a handler may close
   * the provider, or make an announced connection obsolete, ahead of the others.
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- emit spreads heterogeneous args per event type (connected/disconnected pass nodeId string; error passes Error); rest param accepts any
  private emit(session: Session, event: ConnectionProviderEvent, ...args: any[]): void {
    const announces = event === 'connected' || event === 'reconnected';
    for (const handler of this.listeners.get(event) ?? []) {
      if (this.session !== session || (announces && !this.connected)) return;
      try {
        handler(...args);
      } catch (err) {
        logger.error({ err, event }, 'Error in HttpSyncProvider event handler');
      }
    }
  }
}
