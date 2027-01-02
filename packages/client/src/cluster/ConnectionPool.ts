/**
 * ConnectionPool - Manages WebSocket connections to multiple cluster nodes
 *
 * Features:
 * - Maintains connections to all known cluster nodes
 * - Automatic reconnection with exponential backoff
 * - Health monitoring and status tracking
 * - Connection lifecycle management
 */

import {
  ConnectionPoolConfig,
  DEFAULT_CONNECTION_POOL_CONFIG,
  ConnectionState,
  NodeHealth,
} from '@topgunbuild/core';
import { serialize, deserialize } from '@topgunbuild/core';
import type { IConnection } from '../types';
import { WebSocketConnection } from '../connection/WebSocketConnection';
import { logger } from '../utils/logger';
import { isTooLarge } from '../sync/opFrames';
import { unrefTimer } from '../utils/unrefTimer';

export type ConnectionPoolEventType =
  | 'node:connected'
  | 'node:disconnected'
  | 'node:unreachable'
  | 'node:healthy'
  | 'node:unhealthy'
  | 'node:remapped'
  | 'message'
  | 'error';

export interface ConnectionPoolEvents {
  'node:connected': (nodeId: string) => void;
  'node:disconnected': (nodeId: string, reason: string) => void;
  /** An attempt ended that had not opened. */
  'node:unreachable': (nodeId: string) => void;
  'node:healthy': (nodeId: string) => void;
  'node:unhealthy': (nodeId: string, reason: string) => void;
  'node:remapped': (oldId: string, newId: string) => void;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- WebSocket message data is a raw msgpack-decoded object; type is narrowed per message.type at the handler layer
  message: (nodeId: string, message: any) => void;
  error: (nodeId: string, error: Error) => void;
}

interface NodeConnection {
  nodeId: string;
  endpoint: string;
  socket: WebSocket | null;
  cachedConnection: WebSocketConnection | null;
  state: ConnectionState;
  lastSeen: number;
  latencyMs: number;
  reconnectAttempts: number;
  /** Ends the wait for the next attempt, or an attempt that does not open. */
  timer: ReturnType<typeof setTimeout> | null;
  pendingMessages: Uint8Array[];
}

export class ConnectionPool {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- event listeners accept heterogeneous args depending on event type; a discriminated union per event would require one handler type per event name
  private readonly listeners: Map<string, Set<(...args: any[]) => void>> = new Map();
  private readonly config: ConnectionPoolConfig;
  private readonly connections: Map<string, NodeConnection> = new Map();
  private primaryNodeId: string | null = null;
  private healthCheckTimer: ReturnType<typeof setInterval> | null = null;

  constructor(config: Partial<ConnectionPoolConfig> = {}) {
    this.config = {
      ...DEFAULT_CONNECTION_POOL_CONFIG,
      ...config,
    };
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

  /**
   * Add a node to the connection pool. One that `waits` is tried after the first back-off.
   */
  public async addNode(nodeId: string, endpoint: string, waits = false): Promise<void> {
    if (this.connections.has(nodeId)) {
      const existing = this.connections.get(nodeId)!;
      if (existing.endpoint !== endpoint) {
        // Endpoint changed, reconnect. In this step: a close() in between would miss the new node.
        void this.removeNode(nodeId);
      } else {
        return; // Already connected
      }
    }

    // Check if an existing connection has the same endpoint under a different ID
    // (e.g., seed-0 needs to be remapped to the server-assigned node ID)
    for (const [existingId, existingConn] of this.connections) {
      if (existingConn.endpoint === endpoint && existingId !== nodeId) {
        this.remapNodeId(existingId, nodeId);
        return;
      }
    }

    const connection: NodeConnection = {
      nodeId,
      endpoint,
      socket: null,
      cachedConnection: null,
      state: 'DISCONNECTED',
      lastSeen: 0,
      latencyMs: 0,
      reconnectAttempts: 0,
      timer: null,
      pendingMessages: [],
    };

    this.connections.set(nodeId, connection);

    // Set first node as primary
    if (!this.primaryNodeId) {
      this.primaryNodeId = nodeId;
    }

    if (waits) this.scheduleReconnect(connection);
    else this.connect(connection);
  }

  /**
   * Remove a node from the connection pool
   */
  public async removeNode(nodeId: string): Promise<void> {
    const connection = this.connections.get(nodeId);
    if (!connection) return;

    this.release(connection);
    this.connections.delete(nodeId);

    // Update primary if needed
    if (this.primaryNodeId === nodeId) {
      this.primaryNodeId =
        this.connections.size > 0 ? (this.connections.keys().next().value ?? null) : null;
    }

    logger.info({ nodeId }, 'Node removed from connection pool');
  }

  /**
   * Remap a node from one ID to another, preserving the existing connection.
   * Used when the server-assigned node ID differs from the temporary seed ID.
   */
  public remapNodeId(oldId: string, newId: string): void {
    const connection = this.connections.get(oldId);
    if (!connection) return;

    // Transfer the entry under the new key
    connection.nodeId = newId;
    this.connections.delete(oldId);
    this.connections.set(newId, connection);

    // Update primary if the remapped node was primary
    if (this.primaryNodeId === oldId) {
      this.primaryNodeId = newId;
    }

    logger.info({ oldId, newId }, 'Node ID remapped');
    this.emit('node:remapped', oldId, newId);
  }

  /**
   * Get connection for a specific node
   */
  public getConnection(nodeId: string): IConnection | null {
    const connection = this.connections.get(nodeId);
    if (
      !connection ||
      (connection.state !== 'CONNECTED' && connection.state !== 'AUTHENTICATED') ||
      !connection.socket
    ) {
      return null;
    }
    if (!connection.cachedConnection) {
      connection.cachedConnection = new WebSocketConnection(connection.socket);
    }
    return connection.cachedConnection;
  }

  /**
   * Get primary connection (first/seed node)
   */
  public getPrimaryConnection(): IConnection | null {
    if (!this.primaryNodeId) return null;
    return this.getConnection(this.primaryNodeId);
  }

  /**
   * Get any healthy connection
   */
  public getAnyHealthyConnection(): { nodeId: string; connection: IConnection } | null {
    for (const [nodeId, conn] of this.connections) {
      if ((conn.state === 'CONNECTED' || conn.state === 'AUTHENTICATED') && conn.socket) {
        if (!conn.cachedConnection) {
          conn.cachedConnection = new WebSocketConnection(conn.socket);
        }
        return { nodeId, connection: conn.cachedConnection };
      }
    }
    return null;
  }

  /**
   * Send message to a specific node
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- message shape varies by operation type; serialized to msgpack binary before sending so the type is erased at this layer
  public send(nodeId: string, message: any): boolean {
    const connection = this.connections.get(nodeId);
    if (!connection) {
      logger.warn({ nodeId }, 'Cannot send: node not in pool');
      return false;
    }

    const data = serialize(message);
    if (isTooLarge(data, message.type)) return false;

    // Send immediately when the socket is open. Connections that have completed
    // auth (AUTHENTICATED) or are on an auth-optional server (CONNECTED) are
    // both ready to send application frames.
    if (
      (connection.state === 'AUTHENTICATED' || connection.state === 'CONNECTED') &&
      connection.socket?.readyState === WebSocket.OPEN
    ) {
      connection.socket.send(data);
      return true;
    }

    // Queue message for later (e.g., still connecting or authenticating)
    if (connection.pendingMessages.length < 1000) {
      connection.pendingMessages.push(data);
      return true;
    }

    logger.warn({ nodeId }, 'Message queue full, dropping message');
    return false;
  }

  /**
   * Send message to primary node, or to a connected one while the primary is away
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- message shape varies by operation type; forwarded as-is to primary node before serialization
  public sendToPrimary(message: any): boolean {
    if (!this.primaryNodeId) {
      logger.warn('No primary node available');
      return false;
    }
    const nodeId = this.isNodeConnected(this.primaryNodeId)
      ? this.primaryNodeId
      : this.getConnectedNodes()[0];
    return this.send(nodeId ?? this.primaryNodeId, message);
  }

  /**
   * Get health status for all nodes
   */
  public getHealthStatus(): Map<string, NodeHealth> {
    const status = new Map<string, NodeHealth>();
    for (const [nodeId, conn] of this.connections) {
      status.set(nodeId, {
        nodeId,
        state: conn.state,
        lastSeen: conn.lastSeen,
        latencyMs: conn.latencyMs,
        reconnectAttempts: conn.reconnectAttempts,
      });
    }
    return status;
  }

  /**
   * Get list of connected node IDs
   */
  public getConnectedNodes(): string[] {
    return Array.from(this.connections.entries())
      .filter(([_, conn]) => conn.state === 'CONNECTED' || conn.state === 'AUTHENTICATED')
      .map(([nodeId]) => nodeId);
  }

  /**
   * Get all node IDs
   */
  public getAllNodes(): string[] {
    return Array.from(this.connections.keys());
  }

  /**
   * Check if an attempt to reach a node has not ended yet
   */
  public isOpening(): boolean {
    return Array.from(this.connections.values()).some((conn) => conn.state === 'CONNECTING');
  }

  /**
   * Check if node has an open WebSocket connection
   */
  public isNodeConnected(nodeId: string): boolean {
    const conn = this.connections.get(nodeId);
    return conn?.state === 'CONNECTED' || conn?.state === 'AUTHENTICATED';
  }

  /**
   * Check if connected to a specific node.
   * Alias for isNodeConnected() for IConnectionProvider compatibility.
   */
  public isConnected(nodeId: string): boolean {
    return this.isNodeConnected(nodeId);
  }

  /**
   * Start health monitoring
   */
  public startHealthCheck(): void {
    if (this.healthCheckTimer) return;

    this.healthCheckTimer = unrefTimer(
      setInterval(() => {
        this.performHealthCheck();
      }, this.config.healthCheckIntervalMs),
    );
  }

  /**
   * Stop health monitoring
   */
  public stopHealthCheck(): void {
    if (this.healthCheckTimer) {
      clearInterval(this.healthCheckTimer);
      this.healthCheckTimer = null;
    }
  }

  /**
   * Close all connections and cleanup.
   * Every node is dropped before the first `await`, so that nodes added in the same step stay.
   */
  public async close(): Promise<void> {
    this.stopHealthCheck();

    const nodeIds = Array.from(this.connections.keys());
    await Promise.all(nodeIds.map((nodeId) => this.removeNode(nodeId)));
  }

  // ============================================
  // Private Methods
  // ============================================

  /** Makes an attempt. Only `addNode` and `scheduleReconnect` call it. */
  private connect(connection: NodeConnection): void {
    connection.state = 'CONNECTING';
    logger.info({ nodeId: connection.nodeId, endpoint: connection.endpoint }, 'Connecting to node');

    let socket: WebSocket | null = null;

    // Only the node's current socket speaks for it. A socket the pool has
    // dropped keeps receiving until its closing handshake completes, and
    // the node may by then be connected again under the same id. A late
    // frame forwarded from here would be read as an answer on the new
    // connection: an acknowledgement of a batch sent on the old one would
    // be matched against batches the new one sent (TG-SYNC-004). Every path
    // that drops a socket goes through `release`, which clears
    // `connection.socket`, so comparing identities covers them all.
    const isCurrent = () => connection.socket === socket;

    // The end of the socket, opened or not. Not every client fires 'close' after an error
    // before the open, and on a dead network neither comes.
    const lose = () => {
      if (!isCurrent()) return;
      const wasOpen = connection.state !== 'CONNECTING';
      this.release(connection);
      if (wasOpen) this.emit('node:disconnected', connection.nodeId, 'Connection closed');
      else this.emit('node:unreachable', connection.nodeId);
      this.scheduleReconnect(connection);
    };

    try {
      socket = new WebSocket(connection.endpoint);
      socket.binaryType = 'arraybuffer';
    } catch (error) {
      logger.error({ nodeId: connection.nodeId, error }, 'Failed to connect');
      // In a later step: told in this one, who connects again on each loss would call itself.
      connection.timer = unrefTimer(setTimeout(lose, 0));
      return;
    }
    connection.socket = socket;
    connection.timer = unrefTimer(setTimeout(lose, this.config.connectionTimeoutMs));

    socket.onopen = () => {
      if (!isCurrent()) return;
      this.clearTimer(connection);
      connection.state = 'CONNECTED';
      connection.reconnectAttempts = 0;
      connection.lastSeen = Date.now();
      logger.info({ nodeId: connection.nodeId }, 'Connected to node');
      this.emit('node:connected', connection.nodeId);
      this.flushPendingMessages(connection);
    };

    socket.onmessage = (event) => {
      if (!isCurrent()) return;
      connection.lastSeen = Date.now();
      this.handleMessage(connection.nodeId, event);
    };

    socket.onerror = (error) => {
      if (!isCurrent()) return;
      logger.error({ nodeId: connection.nodeId, error }, 'WebSocket error');
      this.emit(
        'error',
        connection.nodeId,
        error instanceof Error ? error : new Error('WebSocket error'),
      );
      if (connection.state === 'CONNECTING') lose();
    };

    socket.onclose = lose;
  }

  private clearTimer(connection: NodeConnection): void {
    if (connection.timer) clearTimeout(connection.timer);
    connection.timer = null;
  }

  /** Gives up the socket and the timer of a node; nothing the socket still tells is heard. */
  private release(connection: NodeConnection): void {
    this.clearTimer(connection);
    const { socket } = connection;
    connection.socket = null;
    connection.cachedConnection = null;
    connection.state = 'DISCONNECTED';
    try {
      socket?.close();
    } catch {
      // Closing a socket that is still connecting can throw.
    }
  }

  private handleMessage(nodeId: string, event: MessageEvent): void {
    const connection = this.connections.get(nodeId);
    if (!connection) return;

    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- message is a msgpack-decoded or JSON-parsed object; type is narrowed per message.type in the switch below
    let message: any;
    try {
      if (event.data instanceof ArrayBuffer) {
        message = deserialize(new Uint8Array(event.data));
      } else {
        message = JSON.parse(event.data);
      }
    } catch (e) {
      logger.error({ nodeId, error: e }, 'Failed to parse message');
      return;
    }

    // Handle auth-related side effects (state tracking and pending message flush)
    if (message.type === 'AUTH_ACK') {
      connection.state = 'AUTHENTICATED';
      logger.info({ nodeId }, 'Authenticated with node');
      this.emit('node:healthy', nodeId);
      this.flushPendingMessages(connection);
    }

    if (message.type === 'AUTH_FAIL') {
      // The socket stays open until the server closes it.
      logger.error({ nodeId, error: message.error }, 'Authentication failed');
    }

    if (message.type === 'PONG') {
      if (message.timestamp) {
        connection.latencyMs = Date.now() - message.timestamp;
      }
    }

    // Forward all messages to listeners, PONG too: the engine's heartbeat waits for it
    this.emit('message', nodeId, message);
  }

  private flushPendingMessages(connection: NodeConnection): void {
    if (!connection.socket) return;
    const socket = connection.socket;
    const pending = connection.pendingMessages;
    connection.pendingMessages = [];

    for (const data of pending) {
      if (socket.readyState === WebSocket.OPEN) {
        socket.send(data);
      }
    }

    if (pending.length > 0) {
      logger.debug(
        { nodeId: connection.nodeId, count: pending.length },
        'Flushed pending messages',
      );
    }
  }

  /** Plans the next attempt of a node, the one way to another attempt whatever ended the last. */
  private scheduleReconnect(connection: NodeConnection): void {
    // Who was told of the loss may have dropped the node, or opened it again.
    if (this.connections.get(connection.nodeId) !== connection || connection.timer) return;
    const { nodeId } = connection;

    // Check max attempts
    if (connection.reconnectAttempts >= this.config.maxReconnectAttempts) {
      connection.state = 'FAILED';
      logger.error(
        { nodeId, attempts: connection.reconnectAttempts },
        'Max reconnect attempts reached',
      );
      this.emit('node:unhealthy', nodeId, 'Max reconnect attempts reached');
      return;
    }

    // Calculate backoff delay, with jitter (0.5x to 1.5x) as for a single server
    const { reconnectDelayMs, maxReconnectDelayMs } = this.config;
    const backoff = reconnectDelayMs * Math.pow(2, connection.reconnectAttempts);
    const delay = Math.min(backoff, maxReconnectDelayMs) * (0.5 + Math.random());

    connection.state = 'RECONNECTING';
    connection.reconnectAttempts++;

    logger.info({ nodeId, delay, attempt: connection.reconnectAttempts }, 'Scheduling reconnect');

    connection.timer = unrefTimer(setTimeout(() => this.connect(connection), delay));
  }

  private performHealthCheck(): void {
    const now = Date.now();

    for (const [nodeId, connection] of this.connections) {
      // Skip nodes that are not authenticated
      if (connection.state !== 'AUTHENTICATED') continue;

      // Check staleness
      const timeSinceLastSeen = now - connection.lastSeen;
      if (timeSinceLastSeen > this.config.healthCheckIntervalMs * 3) {
        logger.warn({ nodeId, timeSinceLastSeen }, 'Node appears stale, sending ping');
      }

      // Send ping
      if (connection.socket?.readyState === WebSocket.OPEN) {
        connection.socket.send(
          serialize({
            type: 'PING',
            timestamp: now,
          }),
        );
      }
    }
  }
}
