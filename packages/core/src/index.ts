import { HLC, Timestamp } from './HLC';
import { LWWMap, LWWRecord } from './LWWMap';
import { ORMap, ORMapRecord, MergeKeyResult, ORMapSnapshot } from './ORMap';
import { MerkleTree } from './MerkleTree';
import { ORMapMerkleTree, ORMapMerkleNode } from './ORMapMerkleTree';
import { hashORMapLeaf, timestampToString, compareTimestamps } from './ORMapMerkle';
import { PNCounterImpl } from './PNCounter';
import type { PNCounter, PNCounterState, PNCounterStateObject, PNCounterConfig } from './PNCounter';
import { Ringbuffer } from './Ringbuffer';
import { EventJournalImpl, DEFAULT_EVENT_JOURNAL_CONFIG } from './EventJournal';
import type {
  EventJournal,
  EventJournalConfig,
  JournalEvent,
  JournalEventInput,
  JournalEventType,
  JournalEventListener,
} from './EventJournal';

export { HLC, LWWMap, ORMap, MerkleTree, ORMapMerkleTree, PNCounterImpl };
export { hashORMapLeaf, timestampToString, compareTimestamps };
export type { PNCounter, PNCounterState, PNCounterStateObject, PNCounterConfig };

// Event Journal exports
export { Ringbuffer, EventJournalImpl, DEFAULT_EVENT_JOURNAL_CONFIG };
export type {
  EventJournal,
  EventJournalConfig,
  JournalEvent,
  JournalEventInput,
  JournalEventType,
  JournalEventListener,
};

// Conflict Resolver exports
export {
  ConflictResolverDefSchema,
  validateResolverCode,
  BuiltInResolvers,
  RESOLVER_FORBIDDEN_PATTERNS,
  DEFAULT_RESOLVER_RATE_LIMITS,
  compareHLCTimestamps,
  deepMerge,
} from './ConflictResolver';
export type {
  MergeContext,
  MergeResult,
  ConflictResolverFn,
  ConflictResolverDef,
  ResolverRateLimitConfig,
  MergeRejection,
} from './ConflictResolver';

// Write rejection exports -- a write the server refused, presented rather than
// rolled back. Sited beside MergeRejection: both the client and the React
// bindings import it.
export type { WriteRejection, WriteRejectionCause } from './WriteRejection';

export * from './utils/hash';
export * from './serializer';
export { MAX_VALUE_LEVELS, toStorable } from './storable';
export * from './predicate';
export * from './security';
export * from './schemas';
export type { Timestamp, LWWRecord, ORMapRecord, MergeKeyResult, ORMapSnapshot, ORMapMerkleNode };

// Re-export heartbeat types for convenience
export type { PingMessage, PongMessage } from './schemas';

// Write Concern exports
export {
  WriteConcern,
  WriteOptions,
  WriteResult,
  PendingWrite,
  WRITE_CONCERN_ORDER,
  DEFAULT_WRITE_CONCERN_TIMEOUT,
  isWriteConcernAchieved,
  getHighestWriteConcernLevel,
} from './types/WriteConcern';
export type { WriteConcernValue } from './schemas';

// Cluster types exports
export type {
  NodeStatus,
  NodeInfo,
  PartitionInfo,
  PartitionMap,
  // PartitionMapMessage comes from schemas barrel (cluster-schemas.ts)
  PartitionMapRequestMessage,
  PartitionChange,
  PartitionMapDeltaMessage,
  NotOwnerError,
  StaleMapError,
  RoutingError,
  ConnectionPoolConfig,
  PartitionRouterConfig,
  ClusterClientConfig,
  CircuitBreakerConfig,
  ConnectionState,
  NodeHealth,
  ClusterEvents,
  // Migration types
  PartitionMigration,
  MigrationConfig,
  MigrationStatus,
  MigrationMetrics,
  MigrationStartMessage,
  MigrationChunkMessage,
  MigrationChunkAckMessage,
  MigrationCompleteMessage,
  MigrationVerifyMessage,
  MigrationMessage,
  // Replication types
  WriteOptions as ClusterWriteOptions,
  ReadOptions as ClusterReadOptions,
  ReplicationConfig,
  ReplicationTask,
  ReplicationLag,
  ReplicationHealth,
  ReplicationResult,
  ReplicationMessage,
  ReplicationBatchMessage,
  ReplicationAckMessage,
  ReplicationBatchAckMessage,
  ReplicationProtocolMessage,
} from './types/cluster';
export {
  DEFAULT_CONNECTION_POOL_CONFIG,
  DEFAULT_PARTITION_ROUTER_CONFIG,
  DEFAULT_CIRCUIT_BREAKER_CONFIG,
  PARTITION_COUNT,
  DEFAULT_BACKUP_COUNT,
  // Migration exports
  PartitionState,
  DEFAULT_MIGRATION_CONFIG,
  // Replication exports
  ConsistencyLevel,
  DEFAULT_REPLICATION_CONFIG,
} from './types/cluster';

// From the file, not from the `./query` barrel, which would bring the unpublished query engine along.
export { SortedMap } from './query/ds/SortedMap';

// Base64URL utilities
export { encodeBase64Url, decodeBase64Url } from './utils/base64url';

// Vector serialization utilities
export { vectorToBytes, bytesToVector } from './utils/vector';

// Compare utilities
export { compareValues } from './utils/compare';

// Logger utilities
export { logger } from './utils/logger';
export type { Logger } from './utils/logger';

// Full-Text Search exports
export {
  // Tokenizer
  Tokenizer as FTSTokenizer,
  ENGLISH_STOPWORDS,
  porterStem,
  // Inverted Index
  InvertedIndex as FTSInvertedIndex,
  // BM25 Scorer
  BM25Scorer,
  // Full-Text Index (high-level integration)
  FullTextIndex,
} from './fts';
export type {
  // Types
  TokenizerOptions as FTSTokenizerOptions,
  TermInfo,
  Posting,
  BM25Options,
  ScoredDocument,
  FullTextIndexConfig,
  SearchOptions as FTSSearchOptions,
  SearchResult as FTSSearchResult,
  SerializedIndex,
} from './fts';

// Search utilities exports
export { ReciprocalRankFusion, SearchCursor, DEFAULT_CURSOR_MAX_AGE_MS } from './search';
export type {
  RankedResult,
  RRFConfig,
  MergedResult,
  SearchCursorData,
  CursorableResult,
} from './search';

// Debug utilities exports
export {
  CRDTDebugger,
  getCRDTDebugger,
  resetCRDTDebugger,
  SearchDebugger,
  getSearchDebugger,
  resetSearchDebugger,
} from './debug';
export type {
  CRDTSnapshot,
  ConflictInfo,
  DebugStatistics,
  OperationQueryOptions,
  BM25DebugInfo,
  ExactMatchDebugInfo,
  RRFDebugInfo,
  VectorDebugInfo,
  SearchResultDebug,
  SearchIndexStats,
  SearchTiming,
  SearchDebugInfo,
} from './debug';

// Deterministic Simulation Testing (DST) exports
export {
  VirtualClock,
  RealClock,
  SeededRNG,
  VirtualNetwork,
  InvariantChecker,
  CRDTInvariants,
  ScenarioRunner,
} from './testing';
export type {
  ClockSource,
  NetworkConfig,
  Message,
  Invariant,
  InvariantResult,
  ScenarioConfig,
  ScenarioResult,
} from './testing';
