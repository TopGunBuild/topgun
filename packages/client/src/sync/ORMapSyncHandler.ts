import { ORMap, serialize } from '@topgunbuild/core';
import type { ORMapMerkleTree, ORMapRecord } from '@topgunbuild/core';
import type { IORMapSyncHandler, ORMapSyncHandlerConfig } from './types';
import { logger } from '../utils/logger';
import { together } from '../utils/together';
import { MAX_FRAME_BYTES, MAX_OP_BYTES, orderSlot } from './opFrames';

/**
 * What an op holds beside its record, key and map name, and more. A record whose op the
 * client refused as too large must not reach the others in a push instead.
 */
const OP_FIELDS_BYTES = 1024;

/** What a push carries of one key. */
interface PushEntry {
  key: string;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- ORMapRecord value type is erased at the diff protocol layer; records are passed through to the server without inspection
  records: ORMapRecord<any>[];
  tombstones: string[];
}

/**
 * ORMapSyncHandler
 *
 * Handles Merkle tree synchronization protocol messages for ORMap.
 * Manages sync state, root hash comparison, bucket traversal, leaf merging,
 * and bidirectional diff exchange.
 */
export class ORMapSyncHandler implements IORMapSyncHandler {
  private readonly config: ORMapSyncHandlerConfig;
  private lastSyncTimestamp: number = 0;
  /** The Merkle walk in progress per map name; see {@link WalkState}. */
  private readonly walks = new Map<string, WalkState>();
  /** The keys with a record that no push can carry, by map. */
  private readonly leftOut = new Set<string>();

  constructor(config: ORMapSyncHandlerConfig) {
    this.config = config;
  }

  /**
   * Handle ORMAP_SYNC_RESP_ROOT message from server.
   * Compares root hashes and requests buckets if mismatch detected.
   */
  public async handleORMapSyncRespRoot(payload: {
    mapName: string;
    rootHash: number;
    coveringEpoch?: number;
    fullResync?: boolean;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- server timestamp shape is implementation-defined (HLC or raw ms); passed through to onTimestampUpdate without inspection
    timestamp?: any;
  }): Promise<void> {
    const { mapName, rootHash, coveringEpoch, fullResync, timestamp } = payload;
    const map = this.config.getMap(mapName);
    if (map instanceof ORMap) {
      // Read before the first await, as the bucket and leaf handlers do.
      const generationAtEntry = this.walkFor(mapName).generation;
      if (fullResync) {
        // Authoritative REPLACE resync: the server has FORGOTTEN or found this
        // client REGRESSED, so an incremental delta could re-admit a record whose
        // tombstone was already pruned (the server no longer holds the per-tag
        // epoch to suppress it). Drop what the map held before its sync init, then
        // pull the full server snapshot: the walk of the now almost empty local tree
        // transfers the server's entire state. Pending ops all stay: they are in the
        // server's hands or still owed to it, and the snapshot does not say which. The
        // covering epoch is confirmed only after the snapshot leaves are durably
        // applied, which is what admits this client again (TG-OR-010).
        await this.config.onFullResync(mapName);
        if (this.outlivedItsConnection(mapName, generationAtEntry)) {
          // The connection this root arrived on was replaced while the local
          // state was being dropped. A request sent now would reach the next
          // connection outside the walk its own root opens, and its answer
          // would be taken for one of that walk's, ending the count one
          // response early (TG-MRK-002). The next connection syncs the map anew.
          logger.info({ mapName }, 'ORMap full-resync root outlived its connection; not pulling');
          return;
        }
        logger.info({ mapName }, 'ORMap full-resync REPLACE: dropped local state');
      } else {
        this.config.onIncrementalRoot?.(mapName);
      }
      const localTree = map.getMerkleTree();
      if (rootHash === 0 && !fullResync) {
        // A zero root means the server holds no leaf for this map at all, so it
        // attributes no tombstone to any key. Mirror that: nothing else would
        // ever clear an attribution the server no longer has.
        const keys = localKeysUnder(localTree, '');
        const changedKeys: string[] = [];
        this.resetKeyTombstonesToPending(map, keys, this.pendingRemoveLookup(mapName), changedKeys);
        await this.persistAttributionIfChanged(mapName, changedKeys);
        if (this.outlivedItsConnection(mapName, generationAtEntry)) {
          // A push would reach a server that never said it lacks these keys, and
          // a confirm would be acknowledged on the next connection for a root
          // that connection never served (TG-MRK-002).
          logger.info({ mapName }, 'ORMap zero root outlived its connection; not comparing');
          return;
        }
        // There is no walk to push from: the server answers a request for its
        // empty tree with no message.
        await this.pushORMapDiff(mapName, keys, map);
      }
      const localRootHash = localTree.getRootHash();

      if (rootHash !== 0 && (fullResync || localRootHash !== rootHash)) {
        logger.info(
          { mapName, localRootHash, remoteRootHash: rootHash },
          'ORMap root hash mismatch, requesting buckets',
        );
        this.openWalk(mapName, coveringEpoch, fullResync);
        this.config.sendMessage({
          type: 'ORMAP_MERKLE_REQ_BUCKET',
          payload: { mapName, path: '' },
        });
        // Empty-diff liveness does NOT apply here: the roots differ, so the
        // client does not yet hold the covering-epoch tombstone set. It ACKs the
        // covering epoch only once the walk this request opens has drained.
      } else if (!this.outlivedItsConnection(mapName, generationAtEntry)) {
        // Asked again, because the push above can end in the loss of the connection.
        logger.info(
          { mapName },
          localRootHash === rootHash ? 'ORMap is in sync' : 'ORMap is empty on the server',
        );
        // A zero root ends the walk here: the server holds no tombstone this
        // client could lack.
        // Empty diff: the roots match, and a root is a function of every key's
        // records and attributed tombstones, so this client holds the state the
        // server's walk snapshot holds. The epoch a response conveys never
        // postdates the snapshot its round's walk descends by, so every
        // tombstone stamped at or below it is in that state, and confirming it
        // cannot let the server prune one this client lacks (TG-MRK-002).
        // Confirm it now so an up-to-date client still advances its cursor
        // instead of pinning the server low-water-mark.
        this.confirmCoveringEpoch(mapName, coveringEpoch);
      }
    }
    // Update HLC with server timestamp
    if (timestamp) {
      await this.config.onTimestampUpdate(timestamp);
    }
  }

  /**
   * ACK the conveyed covering epoch after the client has durably applied the
   * matching OR-Map sync data for `mapName`. A no-op when the server conveyed no
   * epoch (nothing stamped yet). The underlying device-wide ACK is
   * cumulative-monotonic AND gated by the cross-map min-barrier (see
   * `SyncEngine.applyMapCoverage`) — this call reports only THIS map's coverage,
   * it does not by itself guarantee a CLIENT_APPLY_ACK is sent.
   */
  private confirmCoveringEpoch(mapName: string, coveringEpoch?: number): void {
    if (typeof coveringEpoch === 'number' && Number.isFinite(coveringEpoch) && coveringEpoch > 0) {
      this.config.onCoveringEpochApplied(mapName, coveringEpoch);
    }
  }

  /**
   * The connection the current walks ran on is gone.
   *
   * Every walk is moved to a new generation at once, without waiting for the
   * next sync init: an invocation still parked on storage is stale from this
   * moment, so whatever it does after it resumes cannot be counted into a walk
   * of the next connection, nor send a request on it ahead of that walk.
   */
  public onConnectionLost(): void {
    for (const [mapName, walk] of this.walks) {
      this.walks.set(mapName, newWalkState(walk.generation + 1));
    }
  }

  private walkFor(mapName: string): WalkState {
    let walk = this.walks.get(mapName);
    if (!walk) {
      walk = newWalkState(0);
      this.walks.set(mapName, walk);
    }
    return walk;
  }

  /**
   * Capture, synchronously at handler entry, which walk a bucket or leaf
   * response belongs to.
   *
   * The transport does not await handlers and one handler serves every
   * connection, so a response parked on storage can outlive the connection it
   * arrived on and finish inside the walk of the next one. The generation read
   * here, before the invocation first yields, is the only thing that still
   * tells the two apart at that point.
   *
   * A response that arrives while nothing is outstanding answers no request of
   * the current walk (a late frame of a walk a new sync init has replaced, or
   * one after the walk already drained). What it carries cannot be placed in
   * the walk's accounting, so the generation is voided: nothing is confirmed
   * for the map until the next sync init.
   */
  private enterWalk(mapName: string): WalkEntry {
    const walk = this.walkFor(mapName);
    const counted = walk.outstanding > 0;
    if (!counted) {
      walk.voided = true;
    }
    return { generation: walk.generation, counted };
  }

  /**
   * Whether the connection an invocation arrived on has been replaced since it
   * read `generation` at entry. Past this point the invocation must not send,
   * count or confirm: whatever it sends would go out on the next connection,
   * outside the walk that connection opens.
   */
  private outlivedItsConnection(mapName: string, generation: number): boolean {
    return this.walkFor(mapName).generation !== generation;
  }

  /** The walk an invocation may still account to, or nothing if it is stale or uncounted. */
  private walkOfEntry(mapName: string, entry: WalkEntry): WalkState | undefined {
    const walk = this.walkFor(mapName);
    // An invocation that entered under an earlier generation accounts to no
    // walk: its epoch and its completion belong to one that no longer exists,
    // and must neither lower nor shorten the current one.
    if (walk.generation !== entry.generation) return undefined;
    return entry.counted ? walk : undefined;
  }

  /** One more ORMAP_MERKLE_REQ_BUCKET of the map's walk is out. */
  private countRequest(mapName: string): void {
    this.walkFor(mapName).outstanding += 1;
  }

  /**
   * Count the request that opens a walk and bound the walk by the epoch its
   * root conveyed. A root without a usable epoch voids the walk: there is then
   * no bound under which its leaves could be confirmed.
   */
  private openWalk(mapName: string, rootEpoch?: number, isFullResync = false): void {
    const walk = this.walkFor(mapName);
    walk.outstanding += 1;
    walk.isFullResync = isFullResync;
    foldEpoch(walk, rootEpoch);
  }

  private foldLeafEpoch(mapName: string, entry: WalkEntry, coveringEpoch?: number): void {
    const walk = this.walkOfEntry(mapName, entry);
    if (!walk) return;
    foldEpoch(walk, coveringEpoch);
    walk.foldedLeaf = true;
  }

  /**
   * The end of a bucket or leaf invocation: its merges and persists are done
   * and every request it sent has been counted, so its own request is no
   * longer outstanding.
   */
  private leaveWalk(mapName: string, entry: WalkEntry, threw: boolean): void {
    const walk = this.walkOfEntry(mapName, entry);
    if (!walk) return;
    if (threw) {
      // Part of this response may not have reached disk, so the walk can never
      // claim to hold everything up to its epoch.
      walk.failed = true;
    }
    walk.outstanding -= 1;

    // Confirm only a drained walk. An epoch acknowledged while part of the
    // walk is still outstanding moves this client's cursor on the server, which
    // may then prune a tombstone this client has not applied yet; the value
    // that tombstone removed would come back on this client's next push
    // (TG-MRK-002).
    if (walk.outstanding !== 0 || walk.failed || walk.voided || !walk.foldedLeaf) return;
    const confirmed = walk.minEpoch;
    walk.minEpoch = undefined;
    walk.foldedLeaf = false;
    this.confirmCoveringEpoch(mapName, confirmed);
  }

  /**
   * Handle ORMAP_SYNC_RESP_BUCKETS message from server.
   * Compares bucket hashes and requests mismatched buckets.
   * Also pushes local data that server doesn't have.
   */
  public async handleORMapSyncRespBuckets(payload: {
    mapName: string;
    path: string;
    buckets: Record<string, number>;
  }): Promise<void> {
    // Read before the first await: see `enterWalk`.
    const entry = this.enterWalk(payload.mapName);
    let threw = false;
    try {
      await this.applyBucketsResponse(payload, entry);
    } catch (error) {
      threw = true;
      throw error;
    } finally {
      this.leaveWalk(payload.mapName, entry, threw);
    }
  }

  private async applyBucketsResponse(
    payload: {
      mapName: string;
      path: string;
      buckets: Record<string, number>;
    },
    entry: WalkEntry,
  ): Promise<void> {
    const { mapName, path, buckets } = payload;
    const map = this.config.getMap(mapName);
    if (map instanceof ORMap) {
      const tree = map.getMerkleTree();
      const localBuckets = tree.getBuckets(path);

      // A child the server lists with hash 0 is the residue of an emptied
      // bucket and means exactly what an unlisted child means: the server holds
      // nothing there. Both loops read this one normalised view, so such a
      // child is never requested (the server answers a request for an empty
      // path with no message at all) and is treated as absent below.
      const serverBuckets = new Map<string, number>();
      for (const [bucketKey, remoteHash] of Object.entries(buckets)) {
        if (remoteHash !== 0) serverBuckets.set(bucketKey, remoteHash);
      }

      for (const [bucketKey, remoteHash] of serverBuckets) {
        const localHash = localBuckets[bucketKey] || 0;
        if (localHash !== remoteHash) {
          const newPath = path + bucketKey;
          this.countRequest(mapName);
          this.config.sendMessage({
            type: 'ORMAP_MERKLE_REQ_BUCKET',
            payload: { mapName, path: newPath },
          });
        }
      }

      // Every key this client holds below a child the server holds nothing under. The
      // walk never descends into such a child, so this response speaks for all of them,
      // whatever the depth.
      const localOnlyKeys = Object.entries(localBuckets)
        .filter(([bucketKey, localHash]) => localHash !== 0 && !serverBuckets.has(bucketKey))
        .flatMap(([bucketKey]) => localKeysUnder(tree, path + bucketKey));
      // The server attributes no tombstone to any key there. Drop the mirrored
      // attribution first: a key held in the tree only by tombstones the server no
      // longer has would otherwise keep its bucket different on every later walk.
      const changedKeys: string[] = [];
      this.resetKeyTombstonesToPending(
        map,
        localOnlyKeys,
        this.pendingRemoveLookup(mapName),
        changedKeys,
      );
      await this.persistAttributionIfChanged(mapName, changedKeys);

      // The next walk repeats a push a lost connection made this response skip.
      if (this.outlivedItsConnection(mapName, entry.generation)) return;
      if (!this.walkFor(mapName).isFullResync) {
        await this.pushORMapDiff(mapName, localOnlyKeys, map);
      }
    }
  }

  /**
   * Handle ORMAP_SYNC_RESP_LEAF message from server.
   * Merges leaf entries into local map and pushes local diff back.
   */
  public async handleORMapSyncRespLeaf(payload: {
    mapName: string;
    path?: string;
    coveringEpoch?: number;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- records in the leaf entries are raw ORMapRecord objects decoded from msgpack; value type is erased at the sync protocol layer
    entries: Array<{ key: string; records: any[]; tombstones: string[] }>;
  }): Promise<void> {
    // Read before the first await: see `enterWalk`.
    const entry = this.enterWalk(payload.mapName);
    let threw = false;
    try {
      await this.applyLeafResponse(payload, entry);
    } catch (error) {
      threw = true;
      throw error;
    } finally {
      this.leaveWalk(payload.mapName, entry, threw);
    }
  }

  private async applyLeafResponse(
    payload: {
      mapName: string;
      path?: string;
      coveringEpoch?: number;
      // eslint-disable-next-line @typescript-eslint/no-explicit-any -- records in the leaf entries are raw ORMapRecord objects decoded from msgpack; value type is erased at the sync protocol layer
      entries: Array<{ key: string; records: any[]; tombstones: string[] }>;
    },
    walkEntry: WalkEntry,
  ): Promise<void> {
    const { mapName, path, coveringEpoch, entries } = payload;
    const map = this.config.getMap(mapName);
    if (map instanceof ORMap) {
      // The keys this client holds under the leaf's path. A leaf response lists every
      // key the server holds there, so a local key it leaves out has no leaf on the
      // server and therefore no server-attributed tombstone. Without a path the
      // response's scope is unknown and no absence can be inferred from it.
      const localKeysInScope =
        typeof path === 'string' ? localKeysUnder(map.getMerkleTree(), path) : [];
      const { healedKeys, hasChanged } = await this.mergeAndStore(
        map,
        mapName,
        entries,
        localKeysInScope,
      );
      // What was merged is the server's state as of a connection that is gone: it is
      // stored, or dropped by the full resync that answered the next one, and this
      // response pushes and confirms nothing more.
      if (this.outlivedItsConnection(mapName, walkEntry.generation)) return;

      // The leaf entries (including their tombstone tags) are now durably
      // applied. Their epoch is not confirmed here: it only lowers the walk's
      // bound, and the walk confirms once, when its last response has ended.
      this.foldLeafEpoch(mapName, walkEntry, coveringEpoch);

      if (this.walkFor(mapName).isFullResync) return;
      // Now push, each key whole, the keys of which this client holds something the
      // leaf does not list, those the leaf leaves out included. A healed key is such a
      // key by its tombstone, and goes whether or not it holds a live record. What the
      // leaf has just brought is not sent back: a push has no answer, so a device that
      // pulls a large map would hear nothing while the server works its echo off, and
      // take the connection for dead.
      const listed = new Map(entries.map((entry) => [entry.key, entry]));
      const keysToPush = Array.from(new Set([...listed.keys(), ...localKeysInScope])).filter(
        (key) => holdsMoreThan(map, key, listed.get(key)),
      );
      if (!hasChanged && keysToPush.length === 0) {
        // Both sides list the same, yet their hashes differ, or the walk had not come
        // here: the server's index lacks what its leaf shows, because a push was cut after
        // it had changed the server's memory. Only the next write of the keys stores it and
        // lets the other devices find it, so they go again, those of a remove too.
        await this.pushORMapDiff(mapName, [...listed.keys()], map, new Set(listed.keys()));
        return;
      }
      await this.pushORMapDiff(mapName, keysToPush, map, healedKeys);
    }
  }

  /**
   * Handle ORMAP_DIFF_RESPONSE message from server.
   * Merges diff entries into local map.
   */
  public async handleORMapDiffResponse(payload: {
    mapName: string;
    coveringEpoch?: number;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- records in the diff response are raw ORMapRecord objects decoded from msgpack; value type is erased at the sync protocol layer
    entries: Array<{ key: string; records: any[]; tombstones: string[] }>;
  }): Promise<void> {
    const { mapName, coveringEpoch, entries } = payload;
    const map = this.config.getMap(mapName);
    if (map instanceof ORMap) {
      // Read before the first await, as the bucket and leaf handlers do.
      const generationAtEntry = this.walkFor(mapName).generation;
      const { healedKeys } = await this.mergeAndStore(map, mapName, entries);
      if (this.outlivedItsConnection(mapName, generationAtEntry)) return;

      // The diff entries (including tombstone tags) are now durably applied —
      // confirm the covering epoch so the server's cursor advances.
      this.confirmCoveringEpoch(mapName, coveringEpoch);

      // A diff response is otherwise the end of the exchange and nothing is
      // pushed after it. The one exception is a key the server still serves a
      // record for under a tag this client has tombstoned: only this client can
      // hand that tombstone back, so those keys, and no others, are pushed.
      if (healedKeys.size > 0) {
        await this.pushORMapDiff(mapName, Array.from(healedKeys), map, healedKeys);
      }
    }
  }

  /**
   * Merges the entries of one response, in one step, and stores what they changed.
   *
   * Every change is handed to the storage in that step too, before anything is awaited.
   * Left for later it would be lost to it: once the connection is replaced a response
   * stops, memory already equals the server, and the next root confirms an epoch whose
   * tombstones no storage entry holds (TG-MRK-002). For the same reason a malformed record
   * that throws ends the merge, but not the storing of what was merged. The listeners of the
   * map are told once, at the end of the merge.
   *
   * @param covered the keys the response speaks for; one it has no entry for is held by
   * the server in no form
   * @returns `healedKeys`: the keys the server serves a record for under a tag this client
   * has tombstoned, each of which is pushed even if it holds no live record here; and
   * `hasChanged`: whether the response brought this device anything
   */
  private async mergeAndStore(
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- ORMap value type is erased at the sync handler layer
    map: ORMap<any, any>,
    mapName: string,
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- as above, for the records of the response
    entries: Array<{ key: string; records: any[]; tombstones: string[] }>,
    covered: string[] = [],
  ): Promise<{ healedKeys: Set<string>; hasChanged: boolean }> {
    const pendingFor = this.pendingRemoveLookup(mapName);
    const healedKeys = new Set<string>();
    const mergedKeys = new Set<string>();
    const changedKeys: string[] = [];
    let added = 0;
    let updated = 0;
    const thrown: unknown[] = [];
    try {
      together([map], () => {
        for (const { key, records, tombstones } of entries) {
          mergedKeys.add(key);
          if (this.mirrorKeyTombstones(map, key, tombstones, pendingFor, changedKeys, records)) {
            healedKeys.add(key);
          }
          const result = map.mergeKey(key, records, tombstones);
          added += result.added;
          updated += result.updated;
        }
        const omitted = covered.filter((key) => !mergedKeys.has(key));
        this.resetKeyTombstonesToPending(map, omitted, pendingFor, changedKeys);
      });
    } catch (err) {
      thrown.push(err);
    }
    await Promise.all([
      this.persistAttributionIfChanged(mapName, changedKeys),
      ...Array.from(mergedKeys, (key) => this.config.persistKey(mapName, key)),
    ]);
    if (thrown.length > 0) throw thrown[0];
    if (added > 0 || updated > 0) {
      logger.info({ mapName, added, updated }, 'Merged ORMap records from server');
    }
    return { healedKeys, hasChanged: added + updated + changedKeys.length > 0 };
  }

  /**
   * The un-acknowledged local remove tags per key for one handler invocation.
   *
   * The op log is read at most once per invocation, on the first key that asks,
   * however many keys the response covers: a reset can span every key of the
   * map, and a read per key would make it keys times op-log entries. The result
   * is held only by the returned closure, so the next invocation reads the op
   * log again and an op acknowledged in between is no longer pending.
   */
  private pendingRemoveLookup(mapName: string): PendingRemoveLookup {
    let byKey: Map<string, string[]> | undefined;
    return (key) => {
      byKey ??= this.config.getPendingRemoveTagsByKey(mapName);
      return byKey.get(key) ?? NO_TAGS;
    };
  }

  /**
   * Make the server's tombstone set for `key` this client's attributed set,
   * keeping the tags of this client's removes the server has not acknowledged
   * yet (it cannot report a remove it has not applied).
   *
   * Must run BEFORE the entry's `mergeKey`: every attributed tag is then already
   * suppressed map-wide when the records are merged, so a record carrying one is
   * never admitted and no subscriber is shown a value that is being removed.
   *
   * This is a replace, not a union: a tag the server no longer attributes to the
   * key leaves the attributed set (it stays suppressed map-wide), which is what
   * lets the key's leaf match the server's (TG-MRK-001).
   *
   * One kind of tag is kept although the server does not attribute it: the tag
   * of a record the server serves as LIVE for this key while this client already
   * holds that tag as a tombstone. A tag is created once, by one add, so a live
   * server record under a tag tombstoned here can only mean the server no longer
   * holds that tombstone: it acknowledged the remove and lost it (an unclean
   * shutdown before the remove reached disk), it refused the remove, or it pruned
   * the tombstone and then applied a late replay of the add, which it stores under
   * this client's tag (TG-OR-009). Nobody
   * but a client that still holds the tombstone can give it back, so the tag
   * stays attributed to the key that serves it live and the caller pushes that
   * key. This cannot make two different states compare equal: the client leaf
   * holds the tag as a tombstone where the server leaf holds it as a live
   * record, so the leaves differ until the push lands, and agree afterwards.
   *
   * The map-wide set is read BEFORE this key's set is replaced. Read afterwards
   * it would also hold the tags this very call attributes (the server's own and
   * the pending ones), and a remove the server simply has not received yet
   * would be mistaken for one it lost.
   *
   * The key is appended to `changedKeys` if its attributed set changes, before the map's
   * listeners hear of it: one that throws must not hide the change.
   *
   * @returns whether a tag was kept because the server serves it live
   */
  private mirrorKeyTombstones(
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- ORMap value type is erased at the sync handler layer
    map: ORMap<any, any>,
    key: string,
    serverTombstones: Iterable<string>,
    pendingFor: PendingRemoveLookup,
    changedKeys: string[],
    serverLiveRecords: ReadonlyArray<{ tag: string }> = [],
  ): boolean {
    const next = new Set(serverTombstones);
    for (const tag of pendingFor(key)) {
      next.add(tag);
    }
    let healed = false;
    for (const record of serverLiveRecords) {
      if (map.isTombstoned(record.tag)) {
        next.add(record.tag);
        healed = true;
      }
    }
    if (!sameTags(map.getKeyTombstones(key), next)) changedKeys.push(key);
    map.setKeyTombstones(key, next);
    return healed;
  }

  /**
   * The server's view shows no leaf for these keys, so it attributes no
   * tombstone to them: each key keeps only the tags of this client's own
   * not-yet-acknowledged removes. The map-wide suppression set is untouched, so
   * a tag dropped here stays removed.
   *
   * Every key whose attributed set changed is appended to `changedKeys`.
   */
  private resetKeyTombstonesToPending(
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- ORMap value type is erased at the sync handler layer
    map: ORMap<any, any>,
    keys: string[],
    pendingFor: PendingRemoveLookup,
    changedKeys: string[],
  ): void {
    for (const key of keys) {
      this.mirrorKeyTombstones(map, key, [], pendingFor, changedKeys);
    }
  }

  /**
   * Persist the per-key attribution of the keys this invocation changed it for.
   * Separate from the record/tombstone persist because attribution changes on
   * responses that add and update nothing, and an unchanged walk must not write
   * at all. Only the changed keys are handed over, so that storage is rewritten
   * for them and not for the whole map.
   *
   * The map-wide tombstone set always goes with it, named first: a response brings a
   * tombstone only as part of a key's attribution, and the attribution goes again once
   * the server has pruned the tombstone. Held by the bucket alone, the tag would then
   * leave the disk, and after a restart a pending add of it would show the removed
   * value and push it back to everyone (TG-OR-009).
   *
   * A rejection is not caught here: it propagates out of the handler exactly as
   * a failed record or tombstone persist does, so the covering epoch that
   * follows is not confirmed on top of attribution that never reached disk.
   */
  private async persistAttributionIfChanged(mapName: string, changedKeys: string[]): Promise<void> {
    if (changedKeys.length > 0) {
      await Promise.all([
        this.config.persistTombstones(mapName),
        this.config.persistKeyTombstones(mapName, changedKeys),
      ]);
    }
  }

  /**
   * Push local ORMap diff to server for the given keys.
   * Sends local records, and for each key only the tombstones attributed to it.
   *
   * A record whose op has no answer yet is left out: its op brings it. The server
   * recognizes the op when it comes again, but not the record, and would store a value
   * that was removed meanwhile anew, for everyone (TG-OR-009). Once the op has ended,
   * whichever way, the next walk pushes the record if the server lacks it.
   *
   * A key with no record to push is skipped unless it is in `alwaysPush`: its
   * entry then carries no record and only the key's attributed tombstones,
   * which is what lets the server drop a record it should no longer hold.
   *
   * It goes in bounded messages. A key that does not fit one is spread over several:
   * the server adds what comes to what it has, so each may carry any part of the key.
   */
  public async pushORMapDiff(
    mapName: string,
    keys: string[],
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- ORMap value type is erased at the sync handler layer; actual V type lives in the map instance generic at TopGunClient level
    map: ORMap<any, any>,
    alwaysPush?: ReadonlySet<string>,
  ): Promise<void> {
    const push = (list: PushEntry[]) => ({
      type: 'ORMAP_PUSH_DIFF',
      payload: { mapName, entries: list },
    });
    // Sizes add up, but for the 4 bytes by which the header of a long list is longer.
    const sizeOf = (value: unknown) => serialize(value).length;
    const emptySize = sizeOf(push([])) + 4;
    let entries: PushEntry[] = [];
    let size = emptySize;
    const send = () => {
      if (entries.length > 0) this.config.sendMessage(push(entries));
      entries = [];
      size = emptySize;
    };

    for (const key of keys) {
      const largest = MAX_OP_BYTES - OP_FIELDS_BYTES - emptySize - sizeOf(key);
      // Without the expired ones: the server stamps what it stores anew, so one that it
      // lost would come back for everyone with its whole TTL ahead of it.
      const records = map
        .getRecords(key)
        .filter(({ tag }) => !this.config.isPending?.(orderSlot({ mapName, key, orTag: tag })))
        .map((record) => ({ record, bytes: sizeOf(record) }))
        .filter(({ bytes }) => bytes <= largest || this.leaveOut(mapName, key, bytes));
      // Only the tombstones attributed to this key. The server unions whatever
      // an entry carries into that key's own set without filtering, so sending
      // the map-wide set would make every key's set depend on push history,
      // which no client can reproduce.
      const tombstones = Array.from(map.getKeyTombstones(key), (tag) => ({
        tag,
        bytes: sizeOf(tag),
      }));
      if (records.length === 0 && !alwaysPush?.has(key)) continue;

      const items = [...records, ...tombstones];
      const entrySize = sizeOf({ key, records: [], tombstones: [] }) + 8;
      if (size + items.reduce((sum, { bytes }) => sum + bytes, entrySize) > MAX_FRAME_BYTES) send();
      const start = () => {
        const entry: PushEntry = { key, records: [], tombstones: [] };
        entries.push(entry);
        size += entrySize;
        return entry;
      };
      let entry = start();
      for (const item of items) {
        if (
          size + item.bytes > MAX_FRAME_BYTES &&
          entry.records.length + entry.tombstones.length > 0
        ) {
          send();
          entry = start();
        }
        if ('tag' in item) entry.tombstones.push(item.tag);
        else entry.records.push(item.record);
        size += item.bytes;
      }
    }
    send();
    logger.debug({ mapName, keyCount: keys.length }, 'Pushed ORMap diff to server');
  }

  /** Says once per key that a record stays on this device: no message can carry it. */
  private leaveOut(mapName: string, key: string, size: number): false {
    const slot = `${mapName}\0${key}`;
    if (!this.leftOut.has(slot)) {
      this.leftOut.add(slot);
      logger.warn(
        { mapName, key, size, limit: MAX_OP_BYTES },
        'A record larger than the server takes was left out of the sync of its map',
      );
    }
    return false;
  }

  /**
   * Send ORMAP_SYNC_INIT message to server to start sync.
   * Encapsulates sync init message construction.
   * @returns whether an init was handed to the transport
   */
  public sendSyncInit(mapName: string, lastSyncTimestamp: number): boolean {
    this.lastSyncTimestamp = lastSyncTimestamp;
    // A sync init starts a new walk: nothing of an earlier connection or round
    // survives it, and a response still being handled from before it is stale.
    this.walks.set(mapName, newWalkState((this.walks.get(mapName)?.generation ?? 0) + 1));
    const map = this.config.getMap(mapName);
    if (!(map instanceof ORMap)) return false;
    logger.info({ mapName }, 'Starting Merkle sync for ORMap');
    const tree = map.getMerkleTree();
    const rootHash = tree.getRootHash();

    // Build bucket hashes for all non-empty buckets at depth 0
    const bucketHashes: Record<string, number> = tree.getBuckets('');

    return this.config.sendMessage({
      type: 'ORMAP_SYNC_INIT',
      mapName,
      rootHash,
      bucketHashes,
      lastSyncTimestamp,
      // Report the client's confirmed-apply cursor so the server can detect a
      // REGRESSED replica (claim < stored cursor) and route it to a full resync.
      claimedEpoch: this.config.getClaimedEpoch(),
    });
  }

  /**
   * Get the last sync timestamp for debugging/testing.
   */
  public getLastSyncTimestamp(): number {
    return this.lastSyncTimestamp;
  }
}

/**
 * Every key the tree holds at or below `path`.
 *
 * The tree, not the map's key list, is the source: a key with no records left
 * but tombstones still attributed to it lives only in the tree, and those are
 * exactly the keys whose attribution an absence must be able to clear.
 */
function localKeysUnder(tree: ORMapMerkleTree, path: string): string[] {
  const start = tree.getNode(path);
  if (!start) return [];

  const keys: string[] = [];
  const pending = [start];
  for (let node = pending.pop(); node !== undefined; node = pending.pop()) {
    if (node.entries) {
      for (const key of node.entries.keys()) keys.push(key);
    }
    if (node.children) {
      for (const child of Object.values(node.children)) pending.push(child);
    }
  }
  return keys;
}

/**
 * One map's Merkle walk: the requests sent since the last sync init and the
 * lowest covering epoch their responses (the opening root included) conveyed.
 */
interface WalkState {
  /** Raised by every sync init; tells a response of an earlier walk from one of this walk. */
  generation: number;
  /** ORMAP_MERKLE_REQ_BUCKET requests sent whose response has not finished being handled. */
  outstanding: number;
  minEpoch: number | undefined;
  /** Whether a leaf has contributed: a walk that applied no leaf has nothing to confirm. */
  foldedLeaf: boolean;
  /** A response of the walk threw while being handled. */
  failed: boolean;
  /** A response conveyed no usable epoch, or arrived answering no outstanding request. */
  voided: boolean;
  /**
   * The walk pulls a snapshot that replaced what this client held, and pushes nothing:
   * what the client holds beside it is a pending op, which goes as an op, or came from the
   * server after the init.
   */
  isFullResync: boolean;
}

/** What a bucket or leaf invocation read about its map's walk before first yielding. */
interface WalkEntry {
  generation: number;
  /** False when nothing was outstanding at entry: the invocation is not part of the count. */
  counted: boolean;
}

function newWalkState(generation: number): WalkState {
  return {
    generation,
    outstanding: 0,
    minEpoch: undefined,
    foldedLeaf: false,
    failed: false,
    voided: false,
    isFullResync: false,
  };
}

function foldEpoch(walk: WalkState, epoch: number | undefined): void {
  if (typeof epoch === 'number' && Number.isFinite(epoch) && epoch > 0) {
    walk.minEpoch = walk.minEpoch === undefined ? epoch : Math.min(walk.minEpoch, epoch);
  } else {
    walk.voided = true;
  }
}

/** The un-acknowledged local remove tags of one key, for one handler invocation. */
type PendingRemoveLookup = (key: string) => readonly string[];

const NO_TAGS: readonly string[] = [];

function sameTags(a: ReadonlySet<string>, b: ReadonlySet<string>): boolean {
  if (a.size !== b.size) return false;
  for (const tag of a) {
    if (!b.has(tag)) return false;
  }
  return true;
}

/**
 * Whether the map holds a live record of `key`, or a tombstone attributed to it, that
 * the server's entry for the key does not list.
 */
function holdsMoreThan(
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- ORMap value type is erased at the sync handler layer
  map: ORMap<any, any>,
  key: string,
  entry?: { records: ReadonlyArray<{ tag: string }>; tombstones: readonly string[] },
): boolean {
  const live = new Set(entry?.records.map((record) => record.tag));
  const removed = new Set(entry?.tombstones);
  return (
    map.getRecords(key).some((record) => !live.has(record.tag)) ||
    Array.from(map.getKeyTombstones(key)).some((tag) => !removed.has(tag))
  );
}
