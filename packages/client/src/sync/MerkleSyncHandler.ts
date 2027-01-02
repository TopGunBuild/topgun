import { LWWMap } from '@topgunbuild/core';
import type { IMerkleSyncHandler, MerkleSyncHandlerConfig } from './types';
import { logger } from '../utils/logger';
import { unrefTimer } from '../utils/unrefTimer';

/**
 * MerkleSyncHandler
 *
 * Handles Merkle tree synchronization protocol messages for LWWMap.
 * Manages sync state, root hash comparison, bucket traversal, and leaf merging.
 */
export class MerkleSyncHandler implements IMerkleSyncHandler {
  private readonly config: MerkleSyncHandlerConfig;
  private lastSyncTimestamp: number = 0;
  /** Accumulated sync stats per map, flushed after a quiet period */
  private syncStats = new Map<string, { count: number; timer: ReturnType<typeof setTimeout> }>();

  /** The walk of each map that has a request out on this connection. */
  private readonly walks = new Map<string, LwwWalk>();

  constructor(config: MerkleSyncHandlerConfig) {
    this.config = config;
  }

  /** The requests of the lost connection get no answer, and the next one walks anew. */
  public onConnectionLost(): void {
    this.walks.clear();
  }

  /**
   * A server event changed `key`. A leaf read before a remove can arrive after its event,
   * so while the map's walk runs a removed key is not taken from a leaf (TG-SYNC-006). If
   * the key was written again, that event brings it.
   */
  public noteServerEvent(mapName: string, key: string, isRemoved: boolean): void {
    const removed = this.walks.get(mapName)?.removed;
    if (isRemoved) removed?.add(key);
    else removed?.delete(key);
  }

  /** The refused request ends like an answered one. */
  public requestRefused(mapName: string): void {
    this.answered(mapName, this.walks.get(mapName));
  }

  /** Sends a request of the map's walk and counts it until its answer is applied. */
  private ask(mapName: string, message: object): boolean {
    const walk = this.walks.get(mapName) ?? { open: 0, removed: new Set() };
    walk.open += 1;
    this.walks.set(mapName, walk);
    return this.config.sendMessage(message);
  }

  /** An answer of `walk` is applied and what it asked for is counted. */
  private answered(mapName: string, walk: LwwWalk | undefined): void {
    if (!walk) return;
    walk.open -= 1;
    if (walk.open === 0 && this.walks.get(mapName) === walk) this.walks.delete(mapName);
  }

  /**
   * Handle SYNC_RESET_REQUIRED message from server.
   * Resets the map and triggers a fresh sync.
   */
  public async handleSyncResetRequired(payload: { mapName: string }): Promise<void> {
    const { mapName } = payload;
    const walk = this.walks.get(mapName);
    logger.warn({ mapName }, 'Sync Reset Required due to GC Age');
    await this.config.resetMap(mapName);
    // Trigger re-sync as fresh
    this.ask(mapName, {
      type: 'SYNC_INIT',
      mapName,
      lastSyncTimestamp: 0,
    });
    this.answered(mapName, walk);
  }

  /**
   * Handle SYNC_RESP_ROOT message from server.
   * Compares root hashes and requests buckets if mismatch detected.
   */
  public async handleSyncRespRoot(payload: {
    mapName: string;
    rootHash: number;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- server timestamp shape is implementation-defined (HLC or raw ms); passed through to onTimestampUpdate without inspection
    timestamp?: any;
  }): Promise<void> {
    const { mapName, timestamp } = payload;
    // Coerce BigInt — Rust server sends u64 hashes which MsgPack decodes as BigInt
    const rootHash = Number(payload.rootHash);
    const map = this.config.getMap(mapName);
    const walk = this.walks.get(mapName);
    if (map instanceof LWWMap) {
      // Compared while it is being loaded, the map would pull what this device holds
      // already. The map follows the server since its init, so it misses nothing meanwhile.
      await this.config.restored?.(mapName);
      // The server forgets the leaf of a key its sweep expired, so a client
      // root that still holds an expired leaf never matches. The prune and its
      // storage removal are awaited before the root is read, so the root the
      // walk starts from is one that a reload would also give (TG-TTL-002).
      await this.config.pruneExpired(mapName);
      const localRootHash = map.getMerkleTree().getRootHash();
      // The connection may be lost by now: the next one walks the map itself.
      if (this.walks.get(mapName) === walk) {
        // A root of 0 ends the walk: the server holds nothing this map could lack, and an
        // older server answers a request for its empty tree with no message.
        if (rootHash !== 0 && localRootHash !== rootHash) {
          logger.info(
            { mapName, localRootHash, remoteRootHash: rootHash },
            'Root hash mismatch, requesting buckets',
          );
          this.requestBucket(mapName, '');
        } else {
          logger.info({ mapName }, 'Nothing to pull for the map');
        }
      }
    }
    this.answered(mapName, walk);
    // Update HLC with server timestamp
    if (timestamp) {
      await this.config.onTimestampUpdate(timestamp);
    }
  }

  /**
   * Handle SYNC_RESP_BUCKETS message from server.
   * Compares bucket hashes and requests mismatched buckets.
   */
  public handleSyncRespBuckets(payload: {
    mapName: string;
    path: string;
    buckets: Record<string, number>;
  }): void {
    const { mapName, path, buckets } = payload;
    const map = this.config.getMap(mapName);
    const walk = this.walks.get(mapName);
    if (map instanceof LWWMap) {
      const tree = map.getMerkleTree();
      const localBuckets = tree.getBuckets(path);
      for (const [bucketKey, remoteHash] of Object.entries(buckets)) {
        const localHash = localBuckets[bucketKey] || 0;
        if (localHash !== remoteHash) {
          this.requestBucket(mapName, path + bucketKey);
        }
      }
    }
    this.answered(mapName, walk);
  }

  private requestBucket(mapName: string, path: string): void {
    this.ask(mapName, { type: 'MERKLE_REQ_BUCKET', payload: { mapName, path } });
  }

  /**
   * Handle SYNC_RESP_LEAF message from server.
   * Hands the leaf records to the engine's server-record path.
   */
  public async handleSyncRespLeaf(payload: {
    mapName: string;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- LWWRecord value type is erased at the sync protocol layer; record is handed to the engine's applyServerLwwRecords without inspection
    records: Array<{ key: string; record: any }>;
  }): Promise<void> {
    const { mapName } = payload;
    const map = this.config.getMap(mapName);
    const walk = this.walks.get(mapName);
    if (map instanceof LWWMap) {
      const records = payload.records.filter(({ key }) => !walk?.removed.has(key));
      const updateCount = await this.config.applyServerLwwRecords(mapName, records);
      if (updateCount > 0) {
        // Aggregate sync stats and flush after a quiet period to avoid per-leaf log spam
        const existing = this.syncStats.get(mapName);
        if (existing) {
          existing.count += updateCount;
          clearTimeout(existing.timer);
        }
        // eslint-disable-next-line @typescript-eslint/no-explicit-any -- timer field is set immediately after this line; undefined cast to any avoids requiring a non-null assertion on the optional timer field
        const stats = existing ?? { count: updateCount, timer: undefined as any };
        if (!existing) this.syncStats.set(mapName, stats);
        stats.timer = unrefTimer(
          setTimeout(() => {
            logger.info({ mapName, count: stats.count }, 'Synced records from server');
            this.syncStats.delete(mapName);
          }, 100),
        );
      }
    }
    this.answered(mapName, walk);
  }

  /**
   * Send SYNC_INIT message to server to start sync.
   * Encapsulates sync init message construction.
   * @returns whether an init was handed to the transport
   */
  public sendSyncInit(mapName: string, lastSyncTimestamp: number): boolean {
    this.lastSyncTimestamp = lastSyncTimestamp;
    logger.info({ mapName }, 'Starting Merkle sync for LWWMap');
    return this.ask(mapName, {
      type: 'SYNC_INIT',
      mapName,
      lastSyncTimestamp,
    });
  }

  /**
   * Get the last sync timestamp for debugging/testing.
   */
  public getLastSyncTimestamp(): number {
    return this.lastSyncTimestamp;
  }
}

/** The walk of one map on one connection. */
interface LwwWalk {
  /** The sync init and the bucket requests without an applied answer. */
  open: number;
  /** The keys a server event removed since the walk began. */
  removed: Set<string>;
}
