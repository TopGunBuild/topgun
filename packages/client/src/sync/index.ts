/**
 * Sync module - Handles WebSocket/connection, backpressure, and query operations for SyncEngine
 *
 * This module extracts connection management, backpressure, and query management from SyncEngine:
 * - WebSocketManager: Manages WebSocket lifecycle, heartbeat, reconnection
 * - BackpressureController: Manages flow control for pending operations
 * - QueryManager: Manages query subscriptions and local query execution
 * - TopicManager: Manages topic (pub/sub) subscriptions and offline queueing
 * - LockManager: Manages distributed lock acquisition and release
 * - WriteConcernManager: Manages write concern promise tracking
 * - CounterManager: Manages PN counter subscriptions and sync
 * - SearchClient: Manages full-text search operations
 */

// Types
export type {
  IWebSocketManager,
  WebSocketManagerConfig,
  IBackpressureController,
  BackpressureControllerConfig,
  IQueryManager,
  QueryManagerConfig,
  LiveSearchSubscription,
  ITopicManager,
  TopicManagerConfig,
  ILockManager,
  LockManagerConfig,
  IWriteConcernManager,
  WriteConcernManagerConfig,
  ICounterManager,
  CounterListener,
  CounterManagerConfig,
  ISearchClient,
  SearchClientConfig,
  SearchResult,
  ISqlClient,
  SqlClientConfig,
  SqlQueryResult,
  IVectorSearchClient,
  VectorSearchClientConfig,
  VectorSearchClientOptions,
  VectorSearchClientResult,
  IHybridSearchClient,
  HybridSearchClientConfig,
  HybridSearchClientOptions,
  HybridSearchClientResult,
  HybridSearchMethod,
  IMerkleSyncHandler,
  MerkleSyncHandlerConfig,
  IORMapSyncHandler,
  ORMapSyncHandlerConfig,
  IMessageRouter,
  MessageRouterConfig,
  MessageHandler,
} from './types';

// Implementation
export { WebSocketManager } from './WebSocketManager';
export { BackpressureController } from './BackpressureController';
export { QueryManager } from './QueryManager';
export { TopicManager } from './TopicManager';
export { LockManager } from './LockManager';
export { WriteConcernManager } from './WriteConcernManager';
export { CounterManager } from './CounterManager';
export { SearchClient } from './SearchClient';
export { SqlClient } from './SqlClient';
export { VectorSearchClient } from './VectorSearchClient';
export { HybridSearchClient } from './HybridSearchClient';
export { MerkleSyncHandler } from './MerkleSyncHandler';
export { ORMapSyncHandler } from './ORMapSyncHandler';
export { MessageRouter } from './MessageRouter';
export {
  registerClientMessageHandlers,
  CLIENT_MESSAGE_TYPES,
  type MessageHandlerDelegates,
  type ManagerDelegates,
} from './ClientMessageHandlers';
