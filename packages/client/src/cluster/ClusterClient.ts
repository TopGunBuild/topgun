/**
 * ClusterClient - Cluster-aware client wrapper
 *
 * Implements IConnectionProvider for SyncEngine abstraction.
 * Wraps the standard TopGunClient with cluster-aware routing capabilities.
 * Coordinates between ConnectionPool and PartitionRouter for optimal
 * request routing in a clustered environment.
 */

import {
  ClusterClientConfig,
  ConnectionPoolConfig,
  PartitionRouterConfig,
  CircuitBreakerConfig,
  DEFAULT_CONNECTION_POOL_CONFIG,
  DEFAULT_PARTITION_ROUTER_CONFIG,
  DEFAULT_CIRCUIT_BREAKER_CONFIG,
  NodeHealth,
  serialize,
} from '@topgunbuild/core';
import { ConnectionPool } from './ConnectionPool';
import { PartitionRouter } from './PartitionRouter';
import { logger } from '../utils/logger';
import { unrefTimer } from '../utils/unrefTimer';
import type { IConnectionProvider, IConnection } from '../types';

export interface ClusterClientEvents {
  connected: () => void;
  disconnected: (reason: string) => void;
  'partitionMap:ready': (version: number) => void;
  'routing:active': () => void;
  error: (error: Error) => void;
  'circuit:open': (nodeId: string) => void;
  'circuit:closed': (nodeId: string) => void;
  'circuit:half-open': (nodeId: string) => void;
}

/**
 * Circuit breaker state for a node.
 */
export interface CircuitState {
  /** Number of consecutive failures */
  failures: number;
  /** Timestamp of last failure */
  lastFailure: number;
  /** Current circuit state */
  state: 'closed' | 'open' | 'half-open';
}

/**
 * Routing metrics for monitoring smart routing effectiveness.
 */
export interface RoutingMetrics {
  /** Operations routed directly to partition owner */
  directRoutes: number;
  /** Operations falling back to any node (owner unavailable) */
  fallbackRoutes: number;
  /** Operations when partition map is missing/stale */
  partitionMisses: number;
  /** Total routing decisions made */
  totalRoutes: number;
}

/** One warning for each load of the module, however many clients are made. */
let warned = false;

export type ClusterRoutingMode = 'direct' | 'forward';

/**
 * ClusterClient implements IConnectionProvider for multi-node cluster mode.
 * It provides partition-aware routing and connection management.
 */
export class ClusterClient implements IConnectionProvider {
  /**
   * Every node connection of the pool is a WebSocket, and each node answers a
   * batch the way a single server does, so the engine may hold this provider's
   * acknowledgements to the WebSocket rule (TG-SYNC-004).
   */
  readonly transport = 'websocket' as const;

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- event listeners accept heterogeneous args depending on event type; a discriminated union per event would require one handler type per event
  private readonly listeners: Map<string, Set<(...args: any[]) => void>> = new Map();
  private readonly connectionPool: ConnectionPool;
  private readonly partitionRouter: PartitionRouter;
  private readonly config: ClusterClientConfig;
  private initialized: boolean = false;
  private routingActive: boolean = false;
  private readonly routingMetrics: RoutingMetrics = {
    directRoutes: 0,
    fallbackRoutes: 0,
    partitionMisses: 0,
    totalRoutes: 0,
  };

  // Circuit breaker state per node
  private readonly circuits: Map<string, CircuitState> = new Map();
  private readonly circuitBreakerConfig: CircuitBreakerConfig;

  // Debounce timer for partition map requests on reconnect
  private partitionMapRequestTimer: ReturnType<typeof setTimeout> | null = null;
  private static readonly PARTITION_MAP_REQUEST_DEBOUNCE_MS = 500;

  constructor(config: ClusterClientConfig) {
    if (!config.seedNodes?.length) throw new Error('ClusterClient needs at least one seed node');
    this.config = { ...config, routingMode: config.routingMode ?? 'direct' };
    if (!warned) {
      warned = true;
      logger.warn(
        'Cluster mode is experimental: see https://topgun.build/docs/reference/client#cluster-mode for what it does not do yet',
      );
    }

    // Initialize circuit breaker config
    this.circuitBreakerConfig = {
      ...DEFAULT_CIRCUIT_BREAKER_CONFIG,
      ...config.circuitBreaker,
    };

    // Initialize connection pool
    const poolConfig: ConnectionPoolConfig = {
      ...DEFAULT_CONNECTION_POOL_CONFIG,
      ...config.connectionPool,
    };
    this.connectionPool = new ConnectionPool(poolConfig);

    // Initialize partition router
    const routerConfig: PartitionRouterConfig = {
      ...DEFAULT_PARTITION_ROUTER_CONFIG,
      fallbackMode: this.config.routingMode === 'direct' ? 'error' : 'forward',
      ...config.routing,
    };
    this.partitionRouter = new PartitionRouter(this.connectionPool, routerConfig);

    this.setupEventHandlers();
  }

  // ============================================
  // Event Emitter Methods (browser-compatible)
  // ============================================

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- listener args are heterogeneous per event type; a generic per-event discriminated union would require one overload per event name
  public on(event: string, listener: (...args: any[]) => void): this {
    if (!this.listeners.has(event)) {
      this.listeners.set(event, new Set());
    }
    this.listeners.get(event)!.add(listener);
    return this;
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- listener args are heterogeneous per event type; mirrors the on() signature to allow safe add/remove of the same reference
  public off(event: string, listener: (...args: any[]) => void): this {
    this.listeners.get(event)?.delete(listener);
    return this;
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- emit spreads heterogeneous args per event type; rest param accepts any to allow forwarding without per-event overloads
  public emit(event: string, ...args: any[]): boolean {
    const eventListeners = this.listeners.get(event);
    if (!eventListeners || eventListeners.size === 0) {
      return false;
    }
    for (const listener of eventListeners) {
      try {
        listener(...args);
      } catch (err) {
        logger.error({ event, err }, 'Error in event listener');
      }
    }
    return true;
  }

  public removeAllListeners(event?: string): this {
    if (event) {
      this.listeners.delete(event);
    } else {
      this.listeners.clear();
    }
    return this;
  }

  // ============================================
  // IConnectionProvider Implementation
  // ============================================

  /**
   * Connect to cluster nodes (IConnectionProvider interface).
   * Alias for start() method.
   */
  public async connect(): Promise<void> {
    return this.start();
  }

  /**
   * Get connection for a specific key (IConnectionProvider interface).
   * Routes to partition owner based on key hash when smart routing is enabled.
   * @throws Error if not connected
   */
  public getConnection(key: string): IConnection {
    if (!this.isConnected()) {
      throw new Error('ClusterClient not connected');
    }

    this.routingMetrics.totalRoutes++;

    // If not in direct routing mode or routing not active, use fallback
    if (this.config.routingMode !== 'direct' || !this.routingActive) {
      this.routingMetrics.fallbackRoutes++;
      return this.getFallbackConnection();
    }

    // Try to route to partition owner
    const routing = this.partitionRouter.route(key);

    // No partition map available
    if (!routing) {
      this.routingMetrics.partitionMisses++;
      logger.debug({ key }, 'No partition map available, using fallback');
      return this.getFallbackConnection();
    }

    const owner = routing.nodeId;

    // Check if owner is connected
    if (!this.connectionPool.isNodeConnected(owner)) {
      this.routingMetrics.fallbackRoutes++;
      logger.debug({ key, owner }, 'Partition owner not connected, using fallback');
      // Request partition map refresh since owner might have changed
      this.requestPartitionMapRefresh();
      return this.getFallbackConnection();
    }

    // Get connection to owner
    const connection = this.connectionPool.getConnection(owner);
    if (!connection) {
      this.routingMetrics.fallbackRoutes++;
      logger.debug({ key, owner }, 'Could not get connection to owner, using fallback');
      return this.getFallbackConnection();
    }

    this.routingMetrics.directRoutes++;
    return connection;
  }

  /**
   * Get fallback connection when owner is unavailable.
   * @throws Error if no connection available
   */
  private getFallbackConnection(): IConnection {
    const conn = this.connectionPool.getAnyHealthyConnection();
    if (!conn?.connection) {
      throw new Error('No healthy connection available');
    }
    return conn.connection;
  }

  /**
   * Request a partition map refresh in the background.
   * Called when routing to an unknown/disconnected owner.
   */
  private requestPartitionMapRefresh(): void {
    this.partitionRouter.refreshPartitionMap().catch((err) => {
      logger.error({ err }, 'Failed to refresh partition map');
    });
  }

  /**
   * Debounce partition map requests to prevent flooding when multiple nodes
   * reconnect simultaneously. Coalesces rapid requests into a single request
   * sent to the most recently connected node.
   */
  private debouncedPartitionMapRequest(nodeId: string): void {
    if (this.partitionMapRequestTimer) {
      clearTimeout(this.partitionMapRequestTimer);
    }
    this.partitionMapRequestTimer = unrefTimer(
      setTimeout(() => {
        this.partitionMapRequestTimer = null;
        this.requestPartitionMapFromNode(nodeId);
      }, ClusterClient.PARTITION_MAP_REQUEST_DEBOUNCE_MS),
    );
  }

  /**
   * Request partition map from a specific node.
   * Called on node connection via debounced handler.
   */
  private requestPartitionMapFromNode(nodeId: string): void {
    const socket = this.connectionPool.getConnection(nodeId);
    if (socket) {
      logger.debug({ nodeId }, 'Requesting partition map from node');
      socket.send(
        serialize({
          type: 'PARTITION_MAP_REQUEST',
          payload: {
            currentVersion: this.partitionRouter.getMapVersion(),
          },
        }),
      );
    }
  }

  /**
   * Check if at least one connection is active (IConnectionProvider interface).
   */
  public isConnected(): boolean {
    return this.connectionPool.getConnectedNodes().length > 0;
  }

  /**
   * Send data via the appropriate connection (IConnectionProvider interface).
   * Routes based on key if provided.
   */
  public send(data: ArrayBuffer | Uint8Array, key?: string): void {
    if (!this.isConnected()) {
      throw new Error('ClusterClient not connected');
    }

    const socket = key ? this.getConnection(key) : this.getAnyConnection();
    socket.send(data);
  }

  /**
   * Send data with automatic retry and rerouting on failure.
   * @param data - Data to send
   * @param key - Optional key for routing
   * @param options - Retry options
   * @throws Error after max retries exceeded
   */
  public async sendWithRetry(
    data: ArrayBuffer | Uint8Array,
    key?: string,
    options: {
      maxRetries?: number;
      retryDelayMs?: number;
      retryOnNotOwner?: boolean;
    } = {},
  ): Promise<void> {
    const { maxRetries = 3, retryDelayMs = 100, retryOnNotOwner = true } = options;

    let lastError: Error | null = null;
    let nodeId: string | null = null;

    for (let attempt = 0; attempt < maxRetries; attempt++) {
      try {
        // Get the target node for circuit breaker tracking
        if (key && this.routingActive) {
          const routing = this.partitionRouter.route(key);
          nodeId = routing?.nodeId ?? null;
        }

        // Check circuit breaker
        if (nodeId && !this.canUseNode(nodeId)) {
          logger.debug({ nodeId, attempt }, 'Circuit open, using fallback');
          nodeId = null; // Force fallback
        }

        // Get connection and send
        const socket =
          key && nodeId ? this.connectionPool.getConnection(nodeId) : this.getAnyConnection();

        if (!socket) {
          throw new Error('No connection available');
        }

        socket.send(data);

        // Record success if using a specific node
        if (nodeId) {
          this.recordSuccess(nodeId);
        }

        return; // Success
      } catch (error) {
        lastError = error as Error;

        // Record failure if using a specific node
        if (nodeId) {
          this.recordFailure(nodeId);
        }

        // eslint-disable-next-line @typescript-eslint/no-explicit-any -- error is caught as unknown; cast to any to access non-standard .code property present on network errors
        const errorCode = (error as any)?.code;

        // Check if error is retryable
        if (this.isRetryableError(error)) {
          logger.debug({ attempt, maxRetries, errorCode, nodeId }, 'Retryable error, will retry');

          // Handle specific error types
          if (errorCode === 'NOT_OWNER' && retryOnNotOwner) {
            // Wait for partition map update
            await this.waitForPartitionMapUpdateInternal(2000);
          } else if (errorCode === 'CONNECTION_CLOSED' || !this.isConnected()) {
            // Wait for reconnection
            await this.waitForConnectionInternal(5000);
          }

          // Small delay before retry
          await this.delay(retryDelayMs * (attempt + 1)); // Exponential backoff
          continue;
        }

        // Non-retryable error, fail immediately
        throw error;
      }
    }

    throw new Error(`Operation failed after ${maxRetries} retries: ${lastError?.message}`);
  }

  /**
   * Check if an error is retryable.
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- error is caught as unknown in catch blocks; any is required to access .code and .message for retryability classification
  private isRetryableError(error: any): boolean {
    const code = error?.code;
    const message = error?.message || '';

    return (
      code === 'NOT_OWNER' ||
      code === 'CONNECTION_CLOSED' ||
      code === 'TIMEOUT' ||
      code === 'ECONNRESET' ||
      message.includes('No active connections') ||
      message.includes('No connection available') ||
      message.includes('No healthy connection')
    );
  }

  /**
   * Wait for partition map update.
   */
  private waitForPartitionMapUpdateInternal(timeoutMs: number): Promise<void> {
    return new Promise((resolve) => {
      const timeout = setTimeout(resolve, timeoutMs);

      const handler = () => {
        clearTimeout(timeout);
        this.off('partitionMapUpdated', handler);
        resolve();
      };

      this.on('partitionMapUpdated', handler);
    });
  }

  /**
   * Wait for at least one connection to be available.
   */
  private waitForConnectionInternal(timeoutMs: number): Promise<void> {
    return new Promise((resolve, reject) => {
      if (this.isConnected()) {
        resolve();
        return;
      }

      const timeout = setTimeout(() => {
        this.off('connected', handler);
        reject(new Error('Connection timeout'));
      }, timeoutMs);

      const handler = () => {
        clearTimeout(timeout);
        this.off('connected', handler);
        resolve();
      };

      this.on('connected', handler);
    });
  }

  /**
   * Helper delay function.
   */
  private delay(ms: number): Promise<void> {
    return new Promise((resolve) => setTimeout(resolve, ms));
  }

  // ============================================
  // Cluster-Specific Methods
  // ============================================

  /**
   * Initialize cluster connections. `waits` puts the first back-off before them.
   */
  public async start(waits = false): Promise<void> {
    if (this.initialized) return;
    this.initialized = true;

    logger.info({ seedNodes: this.config.seedNodes }, 'Starting cluster client');

    // Connect to seed nodes
    for (let i = 0; i < this.config.seedNodes.length; i++) {
      const endpoint = this.config.seedNodes[i];
      const nodeId = `seed-${i}`; // Temporary ID until we get real ID from handshake
      void this.connectionPool.addNode(nodeId, endpoint, waits);
    }

    // Start health monitoring
    this.connectionPool.startHealthCheck();

    // Start periodic partition map refresh
    this.partitionRouter.startPeriodicRefresh();

    // Wait for first partition map
    await this.waitForPartitionMap();
  }

  /**
   * Send directly to partition owner
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- message shape varies by operation type; msgpack serialization happens after routing so the message is still an untyped object here
  public sendDirect(key: string, message: any): boolean {
    const route = this.partitionRouter.routeToConnection(key);
    if (!route) {
      logger.warn({ key }, 'No route available for key');
      return false;
    }

    // Add routing metadata
    const routedMessage = {
      ...message,
      _routing: {
        partitionId: this.partitionRouter.getPartitionId(key),
        mapVersion: this.partitionRouter.getMapVersion(),
      },
    };

    route.connection.send(serialize(routedMessage));
    return true;
  }

  /**
   * Send to primary node for server-side forwarding
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- message shape varies by operation type; forwarded as-is to primary node before serialization
  public sendForward(message: any): boolean {
    return this.connectionPool.sendToPrimary(message);
  }

  /**
   * Send batch of operations with routing.
   *
   * Each `OP_BATCH` frame a connection accepted is reported through
   * `onBatchSent` before this method returns. A node acknowledges a frame by the
   * id of its last operation only, so the engine can attribute that
   * acknowledgement to the right operations only if it knows which ids travelled
   * together: an acknowledgement from one node must not retire an operation that
   * went to another (TG-SYNC-004).
   */
  public sendBatch(
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- batch message shape varies by operation type; msgpack serialization happens after routing so each message is still an untyped object
    operations: Array<{ key: string; message: any }>,
    onBatchSent?: (opIds: string[]) => void,
  ): Map<string, boolean> {
    const results = new Map<string, boolean>();

    if (this.config.routingMode === 'direct' && this.routingActive) {
      // Group by target node, tracking per-key routing decisions for metrics.
      const nodeMessages = new Map<
        string,
        // eslint-disable-next-line @typescript-eslint/no-explicit-any -- message shape varies by operation type; grouped before serialization so element type is untyped at this layer
        Array<{ key: string; message: any; isDirect: boolean }>
      >();

      for (const { key, message } of operations) {
        this.routingMetrics.totalRoutes++;
        const routing = this.partitionRouter.route(key);

        let nodeId: string;
        let isDirect: boolean;

        if (routing && this.connectionPool.isNodeConnected(routing.nodeId)) {
          nodeId = routing.nodeId;
          isDirect = true;
          this.routingMetrics.directRoutes++;
        } else if (!routing) {
          // No partition map entry for this key
          nodeId = 'primary';
          isDirect = false;
          this.routingMetrics.partitionMisses++;
        } else {
          // Owner not connected — fall back to any healthy node
          nodeId = 'primary';
          isDirect = false;
          this.routingMetrics.fallbackRoutes++;
        }

        if (!nodeMessages.has(nodeId)) {
          nodeMessages.set(nodeId, []);
        }
        nodeMessages.get(nodeId)!.push({ key, message, isDirect });
      }

      // Send to each node
      for (const [nodeId, messages] of nodeMessages) {
        let success: boolean;
        if (nodeId === 'primary') {
          success = this.connectionPool.sendToPrimary({
            type: 'OP_BATCH',
            payload: { ops: messages.map((m) => m.message) },
          });
          if (success) onBatchSent?.(messages.map((m) => m.message.id));
        } else {
          success = this.connectionPool.send(nodeId, {
            type: 'OP_BATCH',
            payload: { ops: messages.map((m) => m.message) },
          });
          if (success) onBatchSent?.(messages.map((m) => m.message.id));
        }

        for (const { key } of messages) {
          results.set(key, success);
        }
      }
    } else {
      // Forward all to primary (fallback or forward mode)
      const success = this.connectionPool.sendToPrimary({
        type: 'OP_BATCH',
        payload: { ops: operations.map((o) => o.message) },
      });
      if (success) onBatchSent?.(operations.map((o) => o.message.id));

      this.routingMetrics.totalRoutes += operations.length;
      this.routingMetrics.fallbackRoutes += operations.length;

      for (const { key } of operations) {
        results.set(key, success);
      }
    }

    return results;
  }

  /**
   * Get connection pool health status
   */
  public getHealthStatus(): Map<string, NodeHealth> {
    return this.connectionPool.getHealthStatus();
  }

  /**
   * Get partition router stats
   */
  public getRouterStats(): ReturnType<PartitionRouter['getStats']> {
    return this.partitionRouter.getStats();
  }

  /**
   * Get routing metrics for monitoring smart routing effectiveness.
   */
  public getRoutingMetrics(): RoutingMetrics {
    return { ...this.routingMetrics };
  }

  /**
   * Reset routing metrics counters.
   * Useful for monitoring intervals.
   */
  public resetRoutingMetrics(): void {
    this.routingMetrics.directRoutes = 0;
    this.routingMetrics.fallbackRoutes = 0;
    this.routingMetrics.partitionMisses = 0;
    this.routingMetrics.totalRoutes = 0;
  }

  /**
   * Check if cluster routing is active
   */
  public isRoutingActive(): boolean {
    return this.routingActive;
  }

  /**
   * Get list of connected nodes
   */
  public getConnectedNodes(): string[] {
    return this.connectionPool.getConnectedNodes();
  }

  /**
   * Check if cluster client is initialized
   */
  public isInitialized(): boolean {
    return this.initialized;
  }

  /**
   * Force refresh of partition map
   */
  public async refreshPartitionMap(): Promise<void> {
    await this.partitionRouter.refreshPartitionMap();
  }

  /**
   * Ends every connection and plans the seeds anew in one step, so that no `close()` can fall
   * in between. They wait as after any loss: a server can cause this again and again.
   */
  public forceReconnect(): void {
    if (this.initialized) this.backToSeeds('Reconnecting');
  }

  /**
   * Shutdown cluster client (IConnectionProvider interface).
   */
  public async close(): Promise<void> {
    if (this.partitionMapRequestTimer) {
      clearTimeout(this.partitionMapRequestTimer);
      this.partitionMapRequestTimer = null;
    }
    this.partitionRouter.close();
    this.initialized = false;
    this.routingActive = false;
    await this.connectionPool.close();
    logger.info('Cluster client closed');
  }

  // ============================================
  // Internal Access for Tests
  // ============================================

  /**
   * Get the connection pool
   * @internal
   */
  public getConnectionPool(): ConnectionPool {
    return this.connectionPool;
  }

  /**
   * Get the partition router
   * @internal
   */
  public getPartitionRouter(): PartitionRouter {
    return this.partitionRouter;
  }

  /**
   * Get any healthy connection (IConnectionProvider interface).
   * @throws Error if not connected
   */
  public getAnyConnection(): IConnection {
    const conn = this.connectionPool.getAnyHealthyConnection();
    if (!conn?.connection) {
      throw new Error('No healthy connection available');
    }
    return conn.connection;
  }

  /**
   * Get any healthy connection, or null if none available.
   * Use this for optional connection checks.
   */
  public getAnyConnectionOrNull(): IConnection | null {
    const conn = this.connectionPool.getAnyHealthyConnection();
    return conn?.connection ?? null;
  }

  // ============================================
  // Circuit Breaker Methods
  // ============================================

  /**
   * Get circuit breaker state for a node.
   */
  public getCircuit(nodeId: string): CircuitState {
    let circuit = this.circuits.get(nodeId);
    if (!circuit) {
      circuit = { failures: 0, lastFailure: 0, state: 'closed' };
      this.circuits.set(nodeId, circuit);
    }
    return circuit;
  }

  /**
   * Check if a node can be used (circuit not open).
   */
  public canUseNode(nodeId: string): boolean {
    const circuit = this.getCircuit(nodeId);

    if (circuit.state === 'closed') {
      return true;
    }

    if (circuit.state === 'open') {
      // Check if reset timeout elapsed
      if (Date.now() - circuit.lastFailure > this.circuitBreakerConfig.resetTimeoutMs) {
        circuit.state = 'half-open';
        logger.debug({ nodeId }, 'Circuit breaker half-open, allowing test request');
        this.emit('circuit:half-open', nodeId);
        return true; // Allow one test request
      }
      return false;
    }

    // half-open: allow requests
    return true;
  }

  /**
   * Record a successful operation to a node.
   * Resets circuit breaker on success.
   */
  public recordSuccess(nodeId: string): void {
    const circuit = this.getCircuit(nodeId);
    const wasOpen = circuit.state !== 'closed';

    circuit.failures = 0;
    circuit.state = 'closed';

    if (wasOpen) {
      logger.info({ nodeId }, 'Circuit breaker closed after success');
      this.emit('circuit:closed', nodeId);
    }
  }

  /**
   * Record a failed operation to a node.
   * Opens circuit breaker after threshold failures.
   */
  public recordFailure(nodeId: string): void {
    const circuit = this.getCircuit(nodeId);
    circuit.failures++;
    circuit.lastFailure = Date.now();

    if (circuit.failures >= this.circuitBreakerConfig.failureThreshold) {
      if (circuit.state !== 'open') {
        circuit.state = 'open';
        logger.warn({ nodeId, failures: circuit.failures }, 'Circuit breaker opened');
        this.emit('circuit:open', nodeId);
      }
    }
  }

  /**
   * Get all circuit breaker states.
   */
  public getCircuitStates(): Map<string, CircuitState> {
    return new Map(this.circuits);
  }

  /**
   * Reset circuit breaker for a specific node.
   */
  public resetCircuit(nodeId: string): void {
    this.circuits.delete(nodeId);
    logger.debug({ nodeId }, 'Circuit breaker reset');
  }

  /**
   * Reset all circuit breakers.
   */
  public resetAllCircuits(): void {
    this.circuits.clear();
    logger.debug('All circuit breakers reset');
  }

  // ============================================
  // Private Methods
  // ============================================

  /**
   * The nodes of the last map may all be gone for good, and then only a seed knows the others.
   * The loss is told last, so that a listener can close or reset what was planned.
   */
  private backToSeeds(reason: string): void {
    void this.close();
    void this.start(true);
    this.emit('disconnected', reason);
  }

  private setupEventHandlers(): void {
    // Connection pool events
    this.connectionPool.on('node:connected', (nodeId: string) => {
      logger.debug({ nodeId }, 'Node connected');

      // Always request partition map on node connection (may be stale after reconnect).
      // Debounce to prevent flooding when multiple nodes reconnect simultaneously.
      this.debouncedPartitionMapRequest(nodeId);

      if (this.connectionPool.getConnectedNodes().length === 1) {
        this.emit('connected');
      }
    });

    this.connectionPool.on('node:disconnected', (nodeId: string, reason: string) => {
      logger.debug({ nodeId, reason }, 'Node disconnected');
      if (!this.isConnected()) this.backToSeeds(reason);
    });

    this.connectionPool.on('node:unreachable', () => {
      if (!this.isConnected() && !this.connectionPool.isOpening()) {
        this.emit('disconnected', 'No node can be reached');
      }
    });

    this.connectionPool.on('node:unhealthy', (nodeId: string, reason: string) => {
      logger.warn({ nodeId, reason }, 'Node unhealthy');
    });

    this.connectionPool.on('error', (nodeId: string, error: Error) => {
      this.emit('error', error);
    });

    // Forward messages from connection pool
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- WebSocket message data is a raw binary/string payload; type is narrowed after msgpack decode in the message handler
    this.connectionPool.on('message', (nodeId: string, data: any) => {
      this.emit('message', nodeId, data);
    });

    // Partition router events
    this.partitionRouter.on('partitionMap:updated', (version: number, _changesCount: number) => {
      if (!this.routingActive && this.partitionRouter.hasPartitionMap()) {
        this.routingActive = true;
        logger.info({ version }, 'Direct routing activated');
        this.emit('routing:active');
      }
      this.emit('partitionMap:ready', version);
      // Emit IConnectionProvider compatible event
      this.emit('partitionMapUpdated');
      // The map may have replaced the last connected node, which the pool drops in silence.
      if (!this.isConnected()) this.emit('disconnected', 'No node of the map is connected');
    });

    this.partitionRouter.on(
      'routing:miss',
      (partitionId: number, expected: string, actual: string) => {
        logger.debug({ partitionId, expected, actual }, 'Routing miss detected');
        this.emit('routing:miss', partitionId, expected, actual);
      },
    );
  }

  private async waitForPartitionMap(timeoutMs: number = 10000): Promise<void> {
    if (this.partitionRouter.hasPartitionMap()) {
      this.routingActive = true;
      return;
    }

    return new Promise((resolve) => {
      const timeout = unrefTimer(
        setTimeout(() => {
          this.partitionRouter.off('partitionMap:updated', onUpdate);
          // Don't reject - fallback mode will be used
          if (this.initialized) logger.warn('Partition map not received, using fallback routing');
          resolve();
        }, timeoutMs),
      );

      const onUpdate = () => {
        clearTimeout(timeout);
        this.partitionRouter.off('partitionMap:updated', onUpdate);
        this.routingActive = true;
        resolve();
      };

      this.partitionRouter.once('partitionMap:updated', onUpdate);
    });
  }
}
