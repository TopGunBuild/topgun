import type {
  IConnectionProvider,
  IConnection,
  ConnectionProviderEvent,
  ConnectionEventHandler,
  SingleServerProviderConfig,
} from '../types';
import { ConnectionReadyState, WebSocketConnection } from './WebSocketConnection';
import { logger } from '../utils/logger';
import { unrefTimer } from '../utils/unrefTimer';

/**
 * Default configuration values for SingleServerProvider.
 *
 * `maxReconnectAttempts` defaults to Infinity: for a real-time + offline product,
 * a server that is briefly gone (deploy window, laptop sleep, server-started-after-client)
 * is the NORMAL case, not a terminal one. Giving up after a finite budget silently
 * stops sync while the app still "works". The retry rate is bounded by the capped
 * backoff (~1 attempt / maxReconnectDelayMs), so unbounded attempts do not hammer the
 * server. Callers who genuinely want a bounded policy can set a finite
 * `maxReconnectAttempts`; exhaustion is then surfaced honestly via a
 * ReconnectExhaustedError 'error' event (see scheduleReconnect).
 */
const DEFAULT_CONFIG = {
  maxReconnectAttempts: Infinity,
  reconnectDelayMs: 1000,
  backoffMultiplier: 2,
  maxReconnectDelayMs: 30000,
};

/**
 * Emitted via the 'error' connection event when a caller-configured finite
 * `maxReconnectAttempts` budget is exhausted and the provider stops retrying.
 * Distinct from transient WebSocket 'error' events (which do NOT stop reconnect):
 * this is the honest, terminal "giving up" signal. SyncEngine maps it to
 * SyncState.ERROR so consumers can react instead of silently believing they are
 * still trying to reconnect. With the default Infinity budget this is never thrown.
 */
export class ReconnectExhaustedError extends Error {
  /** Marks this as the terminal give-up signal (survives cross-realm instanceof gaps). */
  readonly terminal = true;
  /** Number of reconnect attempts made before giving up. */
  readonly attempts: number;

  constructor(attempts: number, url: string) {
    super(
      `Reconnect budget exhausted after ${attempts} attempt(s) to ${url}; ` +
        `giving up (set maxReconnectAttempts: Infinity to retry indefinitely, ` +
        `or call resetConnection() to start a fresh budget).`,
    );
    this.name = 'ReconnectExhaustedError';
    this.attempts = attempts;
  }
}

/**
 * Adds the `tg_chunks=1` query pair, the client's opt-in to `CHUNK` framing of
 * large server messages (TG-WS-002), to a WebSocket URL. It works on the text
 * rather than through `URL`/`searchParams`, which would re-encode the other
 * pairs (`%20` to `+`, `~` to `%7E`) and could break a gateway that reads its own
 * parameter: every other byte is kept, the first existing `tg_chunks` pair is
 * replaced, and the pair is never added twice. A server built before chunking
 * ignores the query.
 */
export function withChunkCapability(url: string): string {
  const hash = url.indexOf('#');
  const base = hash === -1 ? url : url.slice(0, hash);
  const fragment = hash === -1 ? '' : url.slice(hash);
  const question = base.indexOf('?');

  if (question !== -1) {
    const pairs = base.slice(question + 1).split('&');
    const existing = pairs.findIndex(
      (pair) => pair === 'tg_chunks' || pair.startsWith('tg_chunks='),
    );
    if (existing !== -1) {
      pairs[existing] = 'tg_chunks=1';
      return `${base.slice(0, question + 1)}${pairs.join('&')}${fragment}`;
    }
  }

  const separator = question === -1 ? '?' : base.endsWith('?') || base.endsWith('&') ? '' : '&';
  return `${base}${separator}tg_chunks=1${fragment}`;
}

/**
 * The rewrite `connect()` calls, reached through an object so a test can
 * replace it (a direct call inside this module cannot be intercepted).
 */
export const chunkCapability = { withChunkCapability };

/**
 * SingleServerProvider implements IConnectionProvider for single-server mode.
 *
 * This is an adapter that wraps direct WebSocket connection handling,
 * providing the same interface used by ClusterClient for multi-node mode.
 */
export class SingleServerProvider implements IConnectionProvider {
  /**
   * Frames travel over one WebSocket, where the acknowledgement of a real batch
   * always carries the level it reached. Declaring it lets the engine refuse an
   * acknowledgement-shaped frame that carries none (TG-SYNC-004).
   */
  readonly transport = 'websocket' as const;

  private readonly url: string;
  private readonly config: Required<SingleServerProviderConfig>;
  private ws: WebSocket | null = null;
  private reconnectAttempts: number = 0;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private connectionTimeoutId: ReturnType<typeof setTimeout> | null = null;
  private isClosing: boolean = false;
  /** The attempt that runs. Every connect() made meanwhile gets its promise. */
  private attempt: { promise: Promise<void>; reject: (err: Error) => void } | null = null;
  private listeners: Map<ConnectionProviderEvent, Set<ConnectionEventHandler>> = new Map();
  private onlineHandler: (() => void) | null = null;
  private offlineHandler: (() => void) | null = null;

  constructor(config: SingleServerProviderConfig) {
    this.url = config.url;
    this.config = {
      url: config.url,
      maxReconnectAttempts: config.maxReconnectAttempts ?? DEFAULT_CONFIG.maxReconnectAttempts,
      reconnectDelayMs: config.reconnectDelayMs ?? DEFAULT_CONFIG.reconnectDelayMs,
      backoffMultiplier: config.backoffMultiplier ?? DEFAULT_CONFIG.backoffMultiplier,
      maxReconnectDelayMs: config.maxReconnectDelayMs ?? DEFAULT_CONFIG.maxReconnectDelayMs,
      listenNetworkEvents: config.listenNetworkEvents ?? true,
    };

    this.setupNetworkListeners();
  }

  /**
   * Connect to the WebSocket server. While an attempt runs, this joins it; a wait for the
   * next attempt ends and the attempt is made now.
   */
  async connect(): Promise<void> {
    if (this.isConnected()) return;
    if (this.attempt) return this.attempt.promise;

    // A connect after close() reopens the provider: its network listeners come
    // back, and so does reconnecting, before the offline check below, whose
    // 'online' event is what retries the attempt.
    this.isClosing = false;
    if (this.onlineHandler === null) this.setupNetworkListeners();
    this.release('Replaced by a new attempt');

    let resolve!: () => void;
    let reject!: (err: Error) => void;
    const promise = new Promise<void>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    this.attempt = { promise, reject };

    // Skip connection attempt when browser reports no network —
    // the 'online' event listener will trigger forceReconnect() when network returns
    if (this.isOffline()) {
      this.failSoon('Browser is offline — skipping connection attempt');
      return promise;
    }

    try {
      // The opened URL carries the chunk opt-in; getUrl() keeps returning the
      // configured one. A rewrite that throws (an exotic URL) falls back to the
      // configured URL, i.e. to whole-message framing, rather than failing.
      let openUrl = this.url;
      try {
        openUrl = chunkCapability.withChunkCapability(this.url);
      } catch (err) {
        logger.debug({ err, url: this.url }, 'Chunk opt-in not added to the URL');
      }
      const ws = new WebSocket(openUrl);
      this.ws = ws;
      ws.binaryType = 'arraybuffer';

      this.connectionTimeoutId = unrefTimer(
        setTimeout(
          () => this.lose(`Connection timeout to ${this.url}`),
          this.config.reconnectDelayMs * 5, // 5x initial delay as connection timeout
        ),
      );

      // Only the socket the provider holds may speak. One it has released can still
      // deliver what was on its way, and that would be taken for the state, or for an
      // answer, of the connection that took its place.
      ws.onopen = () => {
        if (this.ws !== ws) return;
        this.clearTimers();
        this.attempt = null;
        this.reconnectAttempts = 0;
        logger.info({ url: this.url }, 'SingleServerProvider connected');
        this.emit('connected', 'default');
        resolve();
      };

      ws.onerror = (error) => {
        if (this.ws !== ws) return;
        logger.error({ err: error, url: this.url }, 'SingleServerProvider WebSocket error');
        this.emit('error', error);
        // An error before the socket opened is the end of the attempt: not every client
        // fires 'close' after it. One on an open socket is left to onclose.
        if (this.ws === ws && this.attempt) this.lose('WebSocket connection failed');
      };

      ws.onclose = (event) => {
        if (this.ws !== ws) return;
        logger.info({ url: this.url, code: event.code }, 'SingleServerProvider disconnected');
        this.lose(`WebSocket closed before open (code ${event.code})`);
      };

      ws.onmessage = (event) => {
        if (this.ws === ws) this.emit('message', 'default', event.data);
      };
    } catch (error) {
      // Synchronous construction failure (e.g. invalid URL). Schedule a retry too.
      this.failSoon(error instanceof Error ? error : String(error));
    }
    return promise;
  }

  private isOffline(): boolean {
    return globalThis.navigator?.onLine === false;
  }

  private clearTimers(): void {
    if (this.reconnectTimer) clearTimeout(this.reconnectTimer);
    if (this.connectionTimeoutId) clearTimeout(this.connectionTimeoutId);
    this.reconnectTimer = null;
    this.connectionTimeoutId = null;
  }

  /**
   * Gives up the socket, the attempt and the timers there are, so that the next ones are
   * the only ones. It does not wait for the closing handshake, which can take 20 s and
   * more on a dead network.
   */
  private release(reason: string | Error): void {
    this.clearTimers();
    const { ws, attempt } = this;
    this.ws = null;
    this.attempt = null;
    try {
      ws?.close();
    } catch {
      // Closing a socket that is still connecting can throw.
    }
    attempt?.reject(reason instanceof Error ? reason : new Error(reason));
  }

  /**
   * Ends an attempt that has no socket in a later step, as one with a socket ends. Told
   * within connect(), an application that connects again on each loss would call itself.
   */
  private failSoon(reason: string | Error): void {
    this.connectionTimeoutId = setTimeout(() => this.lose(reason), 0);
  }

  /** The connection was lost, or the attempt failed or was skipped: says so and tries again. */
  private lose(reason: string | Error): void {
    this.release(reason);
    this.emit('disconnected', 'default');
    this.scheduleReconnect();
  }

  /**
   * Get connection for a specific key.
   * In single-server mode, key is ignored.
   */
  getConnection(_key: string): IConnection {
    if (!this.ws || !this.isConnected()) {
      throw new Error('Not connected');
    }
    return new WebSocketConnection(this.ws);
  }

  /**
   * Get any available connection.
   */
  getAnyConnection(): IConnection {
    return this.getConnection('');
  }

  /**
   * Check if connected.
   */
  isConnected(): boolean {
    // Not `WebSocket.OPEN`: the global may be missing until a polyfill is loaded, and a
    // replacement of it may lack the constants.
    return this.ws?.readyState === ConnectionReadyState.OPEN;
  }

  /**
   * Get connected node IDs.
   * Single-server mode returns ['default'] when connected.
   */
  getConnectedNodes(): string[] {
    return this.isConnected() ? ['default'] : [];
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
   * Send data via the WebSocket connection.
   * In single-server mode, key parameter is ignored.
   */
  send(data: ArrayBuffer | Uint8Array, _key?: string): void {
    if (!this.ws || !this.isConnected()) {
      throw new Error('Not connected');
    }
    this.ws.send(data);
  }

  /**
   * Close the WebSocket connection.
   */
  async close(): Promise<void> {
    this.isClosing = true;
    this.teardownNetworkListeners();

    this.release('Provider closed');
    logger.info({ url: this.url }, 'SingleServerProvider closed');
  }

  /**
   * Emit an event to all listeners.
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- emit spreads heterogeneous args per event type (connected/disconnected pass nodeId; error passes Error); rest param accepts any
  private emit(event: ConnectionProviderEvent, ...args: any[]): void {
    const handlers = this.listeners.get(event);
    if (handlers) {
      for (const handler of handlers) {
        try {
          handler(...args);
        } catch (err) {
          logger.error({ err, event }, 'Error in SingleServerProvider event handler');
        }
      }
    }
  }

  /**
   * Schedule a reconnection attempt with exponential backoff.
   */
  private scheduleReconnect(): void {
    // Who was just told of the loss may have closed the provider or connected again.
    if (this.isClosing || this.attempt) return;
    this.clearTimers();

    // When browser reports offline, don't schedule reconnects —
    // the 'online' event listener will call forceReconnect() when network returns
    if (this.isOffline() && this.config.listenNetworkEvents) {
      logger.info(
        { url: this.url },
        'Browser offline — waiting for online event instead of polling',
      );
      return;
    }

    if (this.reconnectAttempts >= this.config.maxReconnectAttempts) {
      logger.error(
        { attempts: this.reconnectAttempts, url: this.url },
        'SingleServerProvider max reconnect attempts reached — giving up',
      );
      // Terminal, typed signal so SyncEngine can transition to SyncState.ERROR
      // instead of leaving the client silently parked in DISCONNECTED.
      this.emit('error', new ReconnectExhaustedError(this.reconnectAttempts, this.url));
      return;
    }

    const delay = this.calculateBackoffDelay();
    logger.info(
      { delay, attempt: this.reconnectAttempts, url: this.url },
      `SingleServerProvider scheduling reconnect in ${delay}ms`,
    );

    this.reconnectTimer = unrefTimer(
      setTimeout(() => {
        this.reconnectAttempts++;
        this.connect().then(
          () => this.emit('reconnected', 'default'),
          (err) => logger.error({ err }, 'SingleServerProvider reconnection failed'),
        );
      }, delay),
    );
  }

  /**
   * Calculate backoff delay with exponential increase.
   */
  private calculateBackoffDelay(): number {
    const { reconnectDelayMs, backoffMultiplier, maxReconnectDelayMs } = this.config;
    let delay = reconnectDelayMs * Math.pow(backoffMultiplier, this.reconnectAttempts);
    delay = Math.min(delay, maxReconnectDelayMs);

    // Add jitter (0.5x to 1.5x)
    delay = delay * (0.5 + Math.random());

    return Math.floor(delay);
  }

  /**
   * Force-close the current WebSocket and immediately schedule reconnection.
   * Unlike close(), this does NOT set isClosing and preserves reconnect behavior.
   * Resets the reconnect counter so the full backoff budget is available.
   *
   * The disconnect is told at once: it does not wait for the closing handshake.
   */
  forceReconnect(): void {
    this.reconnectAttempts = 0;
    this.isClosing = false;
    this.lose('Reconnecting');
  }

  /**
   * Get the WebSocket URL this provider connects to.
   */
  getUrl(): string {
    return this.url;
  }

  /**
   * Get current reconnection attempt count.
   */
  getReconnectAttempts(): number {
    return this.reconnectAttempts;
  }

  /**
   * Reset reconnection counter.
   * Called externally after successful authentication.
   */
  resetReconnectAttempts(): void {
    this.reconnectAttempts = 0;
  }

  /**
   * Update the reconnect ceiling at runtime.
   *
   * Used by AutoConnectionProvider to promote a single-shot WebSocket *probe*
   * (built with maxReconnectAttempts: 0 so it never spins a background loop while
   * negotiating WS-vs-HTTP) into a *resilient persistent* connection once the
   * probe succeeds — without opening a second socket.
   */
  setMaxReconnectAttempts(maxReconnectAttempts: number): void {
    this.config.maxReconnectAttempts = maxReconnectAttempts;
  }

  /**
   * Listen for browser 'online' event to trigger instant reconnect
   * when network comes back. Only active in browser environments.
   */
  private setupNetworkListeners(): void {
    if (!this.config.listenNetworkEvents) return;
    if (typeof globalThis.addEventListener !== 'function') return;

    this.onlineHandler = () => {
      if (this.isClosing) return;
      if (this.isConnected()) return;

      logger.info({ url: this.url }, 'Network online detected — forcing reconnect');
      this.forceReconnect();
    };

    this.offlineHandler = () => {
      if (this.isClosing) return;
      if (!this.isConnected()) return;

      logger.info({ url: this.url }, 'Network offline detected — disconnecting immediately');
      this.forceReconnect();
    };

    globalThis.addEventListener('online', this.onlineHandler);
    globalThis.addEventListener('offline', this.offlineHandler);
  }

  /**
   * Remove browser network event listeners.
   */
  private teardownNetworkListeners(): void {
    if (typeof globalThis.removeEventListener === 'function') {
      if (this.onlineHandler) {
        globalThis.removeEventListener('online', this.onlineHandler);
        this.onlineHandler = null;
      }
      if (this.offlineHandler) {
        globalThis.removeEventListener('offline', this.offlineHandler);
        this.offlineHandler = null;
      }
    }
  }
}
