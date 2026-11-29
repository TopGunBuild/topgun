import type { HLC } from '@topgunbuild/core';
import type {
  IConnectionProvider,
  IConnection,
  ConnectionProviderEvent,
  ConnectionEventHandler,
} from '../types';
import { SingleServerProvider } from './SingleServerProvider';
import { HttpSyncProvider } from './HttpSyncProvider';
import { logger } from '../utils/logger';

/**
 * Configuration for AutoConnectionProvider.
 */
export interface AutoConnectionProviderConfig {
  /** Server URL (ws:// or http://) */
  url: string;
  /** Client identifier */
  clientId: string;
  /** Hybrid Logical Clock instance */
  hlc: HLC;
  /** Max WebSocket connection attempts before falling back to HTTP (default: 3) */
  maxWsAttempts?: number;
  /** JWT auth token */
  authToken?: string;
  /** Skip WebSocket and go HTTP-only */
  httpOnly?: boolean;
  /** HTTP polling interval in ms (default: 5000) */
  httpPollIntervalMs?: number;
  /** Map names to sync via HTTP */
  syncMaps?: string[];
  /** Custom fetch implementation for HTTP mode */
  fetchImpl?: typeof fetch;
  /**
   * Reconnect ceiling for the *persistent* WebSocket connection once WS is the
   * active transport (default: Infinity — retry indefinitely with capped backoff,
   * matching SingleServerProvider). This is independent of `maxWsAttempts`, which
   * only bounds the initial WS-vs-HTTP negotiation probe. Set a finite value for a
   * bounded policy; on exhaustion the WS sub-provider emits a terminal
   * ReconnectExhaustedError 'error' event.
   */
  maxReconnectAttempts?: number;
  /** Initial reconnect delay in ms for the persistent WS connection (default: 1000) */
  reconnectDelayMs?: number;
  /** Backoff multiplier for the persistent WS connection (default: 2) */
  backoffMultiplier?: number;
  /** Maximum reconnect delay in ms for the persistent WS connection (default: 30000) */
  maxReconnectDelayMs?: number;
}

/**
 * AutoConnectionProvider implements protocol negotiation by trying WebSocket
 * first and falling back to HTTP sync when WebSocket connection fails.
 *
 * This enables seamless deployment in both traditional server environments
 * (using WebSockets) and serverless environments (using HTTP polling).
 */
export class AutoConnectionProvider implements IConnectionProvider {
  private readonly config: AutoConnectionProviderConfig;
  private readonly maxWsAttempts: number;

  /** The active underlying provider */
  private activeProvider: IConnectionProvider | null = null;
  /** Whether we're using HTTP mode */
  private isHttpMode: boolean;
  /** Counts close() calls, so a connect() can tell that one came while it was waiting. */
  private closes = 0;

  private listeners: Map<ConnectionProviderEvent, Set<ConnectionEventHandler>> = new Map();

  constructor(config: AutoConnectionProviderConfig) {
    this.config = config;
    this.maxWsAttempts = config.maxWsAttempts ?? 3;
    this.isHttpMode = config.httpOnly ?? false;
  }

  /**
   * Connect using WebSocket first, falling back to HTTP after maxWsAttempts failures.
   * If httpOnly is true, skips WebSocket entirely.
   */
  async connect(): Promise<void> {
    if (this.isHttpMode) {
      await this.connectHttp();
      return;
    }

    // Try WebSocket first
    const closes = this.closes;
    const installed = this.activeProvider;
    const wsUrl = this.toWsUrl(this.config.url);
    const reconnectDelayMs = this.config.reconnectDelayMs ?? 1000;

    for (let attempt = 0; attempt < this.maxWsAttempts; attempt++) {
      // Probe with a single-shot provider: maxReconnectAttempts: 0 so a failed
      // probe never spins a background reconnect loop while we are still deciding
      // WS-vs-HTTP. On success we PROMOTE this exact socket to a resilient
      // persistent connection (no second connect), keeping its browser
      // online/offline listeners for instant network-return reconnect.
      const wsProvider = new SingleServerProvider({
        url: wsUrl,
        maxReconnectAttempts: 0,
        reconnectDelayMs,
        backoffMultiplier: this.config.backoffMultiplier,
        maxReconnectDelayMs: this.config.maxReconnectDelayMs,
      });

      try {
        await wsProvider.connect();
        this.assertNotClosedSince(closes);
        if (this.activeProvider !== installed) throw new Error('another connect() was first');

        // WebSocket connected: promote the probe to a resilient persistent
        // connection so it survives drops (deploys, sleeps, server bounces)
        // instead of giving up — the old maxReconnectAttempts: 1 abandoned WS
        // after a single failed reconnect. Default is Infinity (capped backoff).
        wsProvider.setMaxReconnectAttempts(this.config.maxReconnectAttempts ?? Infinity);
        this.activeProvider = wsProvider;
        this.proxyEvents(wsProvider);
        logger.info({ url: wsUrl }, 'AutoConnectionProvider: WebSocket connected');
        return;
        // eslint-disable-next-line @typescript-eslint/no-explicit-any -- caught error is typed as unknown; any is needed to access .message for the debug log during WS retry loop
      } catch (err: any) {
        // Close the failed probe so it cannot linger (defensive — with
        // maxReconnectAttempts: 0 there is no background timer, but this also
        // tears down the socket and any in-flight connect promise).
        await wsProvider.close().catch(() => {});
        logger.debug(
          { attempt: attempt + 1, maxAttempts: this.maxWsAttempts, err: err.message },
          'AutoConnectionProvider: WebSocket attempt failed',
        );
        this.assertNotClosedSince(closes);
        // An overlapping connect() installed a provider during the probe. A second
        // one in its place would leave it running with nobody to close it.
        if (this.activeProvider !== installed) return this.activeProvider?.connect();
      }
    }

    // WebSocket failed after all attempts, fall back to HTTP
    logger.info(
      { wsAttempts: this.maxWsAttempts, url: this.config.url },
      'AutoConnectionProvider: WebSocket failed, falling back to HTTP',
    );

    this.isHttpMode = true;
    await this.connectHttp();
  }

  /** A close() during the probe ends the attempt: nothing may be started for it. */
  private assertNotClosedSince(closes: number): void {
    if (this.closes !== closes) throw new Error('AutoConnectionProvider closed');
  }

  /**
   * Connect using HTTP sync provider. One that is active already polls by itself,
   * also after a failed connect, so it is used again rather than joined by another.
   */
  private async connectHttp(): Promise<void> {
    if (this.activeProvider?.transport === 'http') {
      await this.activeProvider.connect();
      return;
    }
    const httpUrl = this.toHttpUrl(this.config.url);
    const httpProvider = new HttpSyncProvider({
      url: httpUrl,
      clientId: this.config.clientId,
      hlc: this.config.hlc,
      authToken: this.config.authToken,
      pollIntervalMs: this.config.httpPollIntervalMs,
      syncMaps: this.config.syncMaps,
      fetchImpl: this.config.fetchImpl,
    });

    // Proxy events before connect so listeners capture the 'connected' event
    this.activeProvider = httpProvider;
    this.proxyEvents(httpProvider);

    await httpProvider.connect();

    logger.info({ url: httpUrl }, 'AutoConnectionProvider: HTTP connected');
  }

  getConnection(key: string): IConnection {
    if (!this.activeProvider) {
      throw new Error('Not connected');
    }
    return this.activeProvider.getConnection(key);
  }

  getAnyConnection(): IConnection {
    if (!this.activeProvider) {
      throw new Error('Not connected');
    }
    return this.activeProvider.getAnyConnection();
  }

  isConnected(): boolean {
    return this.activeProvider?.isConnected() ?? false;
  }

  getConnectedNodes(): string[] {
    return this.activeProvider?.getConnectedNodes() ?? [];
  }

  on(event: ConnectionProviderEvent, handler: ConnectionEventHandler): void {
    if (!this.listeners.has(event)) {
      this.listeners.set(event, new Set());
    }
    this.listeners.get(event)!.add(handler);

    // If we already have an active provider, register on it too
    if (this.activeProvider) {
      this.activeProvider.on(event, handler);
    }
  }

  off(event: ConnectionProviderEvent, handler: ConnectionEventHandler): void {
    this.listeners.get(event)?.delete(handler);

    if (this.activeProvider) {
      this.activeProvider.off(event, handler);
    }
  }

  send(data: ArrayBuffer | Uint8Array, key?: string): void {
    if (!this.activeProvider) {
      throw new Error('Not connected');
    }
    this.activeProvider.send(data, key);
  }

  /**
   * Force reconnect by delegating to the active provider.
   */
  forceReconnect(): void {
    if (this.activeProvider) {
      this.activeProvider.forceReconnect();
    }
  }

  /**
   * Close the active underlying provider.
   */
  async close(): Promise<void> {
    this.closes += 1;
    const closing = this.activeProvider;
    // Cleared before the wait: a connect() made meanwhile installs its own.
    this.activeProvider = null;
    await closing?.close();
  }

  /**
   * The transport of the provider chosen by `connect()`, `undefined` while none
   * is active (before `connect()` has chosen one and after `close()`).
   *
   * Taken from the active provider rather than from the HTTP-mode flag: that
   * flag is already set for an HTTP-only configuration that has not connected
   * yet, and says nothing about a provider being active.
   */
  get transport(): 'websocket' | 'http' | undefined {
    return this.activeProvider?.transport;
  }

  /**
   * Whether currently using HTTP mode.
   */
  isUsingHttp(): boolean {
    return this.isHttpMode;
  }

  /**
   * Proxy events from the underlying provider to our listeners.
   */
  private proxyEvents(provider: IConnectionProvider): void {
    const events: ConnectionProviderEvent[] = [
      'connected',
      'disconnected',
      'reconnected',
      'message',
      'partitionMapUpdated',
      'error',
    ];

    for (const event of events) {
      const handlers = this.listeners.get(event);
      if (handlers) {
        for (const handler of handlers) {
          provider.on(event, handler);
        }
      }
    }
  }

  /**
   * Convert a URL to WebSocket URL format.
   */
  private toWsUrl(url: string): string {
    return url.replace(/^http:\/\//, 'ws://').replace(/^https:\/\//, 'wss://');
  }

  /**
   * Convert a URL to HTTP URL format.
   */
  private toHttpUrl(url: string): string {
    return url.replace(/^ws:\/\//, 'http://').replace(/^wss:\/\//, 'https://');
  }
}
