import { HLC, ORMap } from '@topgunbuild/core';
import type { ORMapRecord, Timestamp } from '@topgunbuild/core';
import { SyncEngine } from '../SyncEngine';
import type { OpLogEntry } from '../SyncEngine';
import { NullConnectionProvider } from '../connection/NullConnectionProvider';
import { IStorageAdapter, OpLogEntry as StorageOpLogEntry } from '../IStorageAdapter';
import {
  orMapKeyTombstonesBucketKey,
  orMapKeyTombstonesBucketOf,
} from '../utils/orMapKeyTombstones';
import { bucketEntry, listEntry } from '../utils/orMapStorage';

/**
 * An authoritative REPLACE resync drops what the map held before its sync init, in
 * memory and on disk, and no pending op: the ops were sent before the snapshot was
 * asked for or are still owed to the server, whatever their stamps say.
 */
class MemoryAdapter implements IStorageAdapter {
  public kv = new Map<string, unknown>();
  public meta = new Map<string, unknown>();
  public ops: StorageOpLogEntry[] = [];
  private nextId = 1;
  public deletedOpIds: number[] = [];
  // Storage keys whose durable `remove` must FAIL (to exercise the materialized-key
  // fail-closed abort path).
  public failRemoveKeys = new Set<string>();
  // Meta keys whose durable `setMeta` must FAIL (to exercise the fail-closed abort
  // of a meta write that has to land before in-memory state is discarded).
  public failSetMetaKeys = new Set<string>();

  async initialize(): Promise<void> {}
  async close(): Promise<void> {}
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  async get(key: string): Promise<any> {
    return this.kv.get(key);
  }
  async put(key: string, value: unknown): Promise<void> {
    this.kv.set(key, value);
  }
  async remove(key: string): Promise<void> {
    if (this.failRemoveKeys.has(key)) {
      throw new Error(`simulated durable remove failure for key ${key}`);
    }
    this.kv.delete(key);
  }
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  async getMeta(key: string): Promise<any> {
    return this.meta.get(key);
  }
  async setMeta(key: string, value: unknown): Promise<void> {
    if (this.failSetMetaKeys.has(key)) {
      throw new Error(`simulated durable setMeta failure for key ${key}`);
    }
    this.meta.set(key, value);
  }
  async removeMeta(key: string): Promise<void> {
    this.meta.delete(key);
  }
  async batchPut(entries: Map<string, unknown>): Promise<void> {
    for (const [k, v] of entries) this.kv.set(k, v);
  }
  async appendOpLog(entry: Omit<StorageOpLogEntry, 'id'>): Promise<number> {
    const id = this.nextId++;
    this.ops.push({ ...entry, id } as StorageOpLogEntry);
    return id;
  }
  async getPendingOps(): Promise<StorageOpLogEntry[]> {
    return this.ops;
  }
  async markOpsSynced(lastId: number): Promise<void> {
    this.ops = this.ops.filter((o) => (o.id ?? 0) > lastId);
  }
  async deleteOp(id: number): Promise<void> {
    this.deletedOpIds.push(id);
    this.ops = this.ops.filter((o) => o.id !== id);
  }
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  async commitWrite(mutations: any[], op: Omit<StorageOpLogEntry, 'id'>): Promise<number> {
    for (const m of mutations) {
      const target = m.store === 'meta' ? this.meta : this.kv;
      if (m.type === 'remove') target.delete(m.key);
      else target.set(m.key, m.value);
    }
    return this.appendOpLog(op);
  }
  async getAllKeys(): Promise<string[]> {
    return [...this.kv.keys()];
  }
  async getAllMetaKeys(): Promise<string[]> {
    return [...this.meta.keys()];
  }
  async clear(): Promise<void> {
    this.kv.clear();
    this.meta.clear();
    this.ops = [];
  }
}

/** The meta key of the attribution bucket that map `tags` stores `key` in. */
const attributionBucketKeyOf = (key: string): string =>
  orMapKeyTombstonesBucketKey('tags', orMapKeyTombstonesBucketOf(key));

/** The first `count` keys of `key-0, key-1, ...` that fall into `count` different buckets. */
function keysInDistinctBuckets(count: number): string[] {
  const byBucket = new Map<string, string>();
  for (let i = 0; byBucket.size < count; i++) {
    const candidate = `key-${i}`;
    const bucket = orMapKeyTombstonesBucketOf(candidate);
    if (!byBucket.has(bucket)) byBucket.set(bucket, candidate);
  }
  return Array.from(byBucket.values());
}

/**
 * Every persisted attribution entry of map `tags` that still holds something:
 * its buckets, and the un-bucketed entry an unreleased build wrote.
 */
function nonEmptyAttributionEntries(adapter: MemoryAdapter): string[] {
  return [...adapter.meta.entries()]
    .filter(([metaKey]) => metaKey.startsWith('__sys__:tags:keyTombstones'))
    .filter(([, value]) => !(Array.isArray(value) && value.length === 0))
    .map(([metaKey]) => metaKey);
}

/**
 * Holds a reset of map `tags` at the second attribution bucket it empties, so
 * that one bucket is already empty on disk while the map in memory is not yet
 * cleared. Returns the function that lets the reset continue.
 */
function holdResetAtSecondBucket(adapter: MemoryAdapter): () => void {
  let release: () => void = () => undefined;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  let bucketsEmptied = 0;
  const setMeta = adapter.setMeta.bind(adapter);
  jest.spyOn(adapter, 'setMeta').mockImplementation(async (key, value) => {
    const emptiesBucket =
      key.startsWith('__sys__:tags:keyTombstones:') && Array.isArray(value) && value.length === 0;
    if (emptiesBucket && ++bucketsEmptied === 2) await gate;
    return setMeta(key, value);
  });
  return release;
}

/** Stores the attribution of `keys` as the map holds it. */
const persistAttribution = (engine: SyncEngine, keys: string[]): Promise<void> =>
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine's OR-Map storage is private
  (engine as any).persistOrMap('tags', keys.map(bucketEntry));

const tick = (ms = 10) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * While a reset of map `tags` is held between two of its bucket writes, the
 * server changes the attribution of a key whose bucket is already emptied and
 * the change is persisted. It came after the snapshot, so it outlives the reset.
 * Returns the key.
 */
async function persistDuringReset(
  adapter: MemoryAdapter,
  engine: SyncEngine,
  keys: string[],
  reset: () => Promise<void>,
): Promise<string> {
  const release = holdResetAtSecondBucket(adapter);
  const resetDone = reset();
  await tick();
  const emptied = keys.filter((key) => {
    const onDisk = adapter.meta.get(attributionBucketKeyOf(key));
    return Array.isArray(onDisk) && onDisk.length === 0;
  });
  expect(emptied).toHaveLength(1);

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- a server event is delivered straight to the engine
  await (engine as any).applyServerEvent(
    'tags',
    'OR_REMOVE',
    emptied[0],
    undefined,
    undefined,
    'server-tag',
  );

  release();
  await resetDone;
  await tick();
  return emptied[0];
}

function orOp(id: string, key: string, tag: string, ts: Timestamp): OpLogEntry {
  const orRecord: ORMapRecord<string> = { value: key, tag, timestamp: ts };
  return {
    id,
    mapName: 'tags',
    opType: 'OR_ADD',
    key,
    orRecord,
    timestamp: ts,
    synced: false,
  };
}

describe('SyncEngine REPLACE resync — pending ops', () => {
  test('every pending op stays in the op log and on disk, whatever its stamp, and the map holds its effect and nothing else', async () => {
    const adapter = new MemoryAdapter();
    const engine = new SyncEngine({
      nodeId: 'n1',
      connectionProvider: new NullConnectionProvider(),
      storageAdapter: adapter,
    });
    await new Promise((r) => setTimeout(r, 25));

    const hlc = new HLC('n1');
    const preTs = hlc.now();
    const boundary = hlc.now(); // strictly after preTs
    const postTs = hlc.now(); // strictly after boundary

    const map = new ORMap<string, string>(hlc);
    map.add('kOld', 'stale'); // state from before the resync
    engine.registerMap('tags', map);

    // One op stamped before the snapshot boundary and one after it.
    const ops = [orOp('1', 'kPre', '10:0:n1', preTs), orOp('2', 'kPost', '30:0:n1', postTs)];
    for (const op of ops) {
      await engine.recordOperation('tags', 'OR_ADD', op.key, {
        orRecord: op.orRecord,
        timestamp: op.timestamp,
      });
    }

    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the test drives the engine's private sync handler
    const eng = engine as any;
    await eng.orMapSyncHandler.handleORMapSyncRespRoot({
      mapName: 'tags',
      rootHash: 12345,
      fullResync: true,
      timestamp: boundary,
    });
    await tick();

    expect(eng.opLog.map((o: OpLogEntry) => o.id)).toEqual(['1', '2']);
    expect(adapter.ops.map((o) => o.id)).toEqual([1, 2]);
    expect(adapter.deletedOpIds).toEqual([]);
    expect(map.allKeys().sort()).toEqual(['kPost', 'kPre']);
    expect([...adapter.kv.keys()].sort()).toEqual(['tags:kPost', 'tags:kPre']);
    engine.close();
  });

  test('a materialized-key durable remove FAILURE aborts the resync (in-memory state + tombstones intact — no orphan-on-disk after clearing the tombstone)', async () => {
    const adapter = new MemoryAdapter();
    const engine = new SyncEngine({
      nodeId: 'n1',
      connectionProvider: new NullConnectionProvider(),
      storageAdapter: adapter,
    });
    await new Promise((r) => setTimeout(r, 25));

    const hlc = new HLC('n1');
    const map = new ORMap<string, string>(hlc);
    map.add('kOrphan', 'stale'); // local materialized state to drop
    adapter.kv.set('tags:kOrphan', map.getRecords('kOrphan'));
    engine.registerMap('tags', map);

    // Force the durable removal of the materialized record to fail.
    adapter.failRemoveKeys.add('tags:kOrphan');

    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- test reaches the private REPLACE
    const eng = engine as any;
    await expect(eng.replaceOrMapFromSnapshot('tags')).rejects.toThrow();

    // Fail-closed: the in-memory map must NOT have been cleared while the durable
    // record survives — clearing first would strand an un-removable orphan on disk
    // (with its tombstone cleared) that re-materializes + re-pushes after restart →
    // resurrection. Aborting BEFORE the clear keeps memory and disk consistent so
    // the retried resync re-discovers the key and re-attempts its removal.
    expect(map.allKeys()).toContain('kOrphan');
  });
});

/**
 * Per-key tombstone attribution across an authoritative REPLACE resync.
 *
 * REPLACE drops the attribution held before the map's sync init, in memory and on
 * disk. What survives is the tag of a local remove the server has not acknowledged:
 * it stays tombstoned and attributed to its key, and the snapshot pull adds the
 * server's own tags to it.
 */
describe('SyncEngine REPLACE resync — per-key tombstone attribution', () => {
  const KEY_TOMBSTONES_META = attributionBucketKeyOf('K');

  async function makeEngine() {
    const adapter = new MemoryAdapter();
    const engine = new SyncEngine({
      nodeId: 'n1',
      connectionProvider: new NullConnectionProvider(),
      storageAdapter: adapter,
    });
    // Let the constructor's async op-log load settle so it does not clear the
    // ops recorded below.
    await new Promise((r) => setTimeout(r, 25));
    const map = new ORMap<string, string>(engine.getHLC());
    engine.registerMap('tags', map);
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the test drives the engine's private sync handler and REPLACE directly
    const eng = engine as any;
    return { adapter, engine, eng, map };
  }

  /**
   * Key K holds the value `removed-value` under tag tR and the client removes
   * it; the remove is committed to the op log but not acknowledged. The server
   * then forces a full resync, which keeps the op and its effect and drops
   * everything else.
   */
  async function replaceRetainingUnackedRemove() {
    const ctx = await makeEngine();
    const { engine, eng, map } = ctx;
    const hlc = engine.getHLC();

    const boundary = hlc.now();
    const removedRecord = map.add('K', 'removed-value');
    const [tR] = map.remove('K', 'removed-value');
    expect(tR).toBe(removedRecord.tag);
    // Await the commit: the op is in the op log before any response is injected.
    const opId = await engine.recordOperation('tags', 'OR_REMOVE', 'K', {
      orTag: tR,
      timestamp: hlc.now(),
    });
    await persistAttribution(engine, ['K']);
    expect(ctx.adapter.meta.get(KEY_TOMBSTONES_META)).toEqual([['K', [tR]]]);

    await eng.orMapSyncHandler.handleORMapSyncRespRoot({
      mapName: 'tags',
      rootHash: 12345,
      fullResync: true,
      timestamp: boundary,
    });

    await tick();

    const retained = eng.opLog.map((o: OpLogEntry) => o.id);
    expect(retained).toEqual([opId]);
    return { ...ctx, tR, removedRecord };
  }

  test('after REPLACE and before the snapshot pull, memory and disk attribute the pending remove and nothing else', async () => {
    const { adapter, engine, map, tR } = await replaceRetainingUnackedRemove();

    expect(adapter.meta.get(KEY_TOMBSTONES_META)).toEqual([['K', [tR]]]);
    expect(nonEmptyAttributionEntries(adapter)).toEqual([KEY_TOMBSTONES_META]);
    expect(adapter.meta.get('__sys__:tags:tombstones')).toEqual([tR]);
    expect(map.getTombstones()).toEqual([tR]);
    expect([...map.getSnapshot().keyTombstones]).toEqual([['K', new Set([tR])]]);
    engine.close();
  });

  test('the snapshot leaf for the key yields the server set plus the retained remove tag', async () => {
    const { adapter, engine, eng, map, tR } = await replaceRetainingUnackedRemove();

    await eng.orMapSyncHandler.handleORMapSyncRespLeaf({
      mapName: 'tags',
      path: '',
      entries: [{ key: 'K', records: [], tombstones: ['server-tag-1', 'server-tag-2'] }],
    });

    expect([...map.getKeyTombstones('K')].sort()).toEqual(
      ['server-tag-1', 'server-tag-2', tR].sort(),
    );
    const persisted = adapter.meta.get(KEY_TOMBSTONES_META) as Array<[string, string[]]>;
    expect(persisted).toHaveLength(1);
    expect(persisted[0][0]).toBe('K');
    expect([...persisted[0][1]].sort()).toEqual(['server-tag-1', 'server-tag-2', tR].sort());
    expect(nonEmptyAttributionEntries(adapter)).toEqual([KEY_TOMBSTONES_META]);
    engine.close();
  });

  test('the snapshot leaf re-delivering the removed record never renders it: attribution is applied before the merge', async () => {
    const { engine, eng, map, tR, removedRecord } = await replaceRetainingUnackedRemove();

    // Precondition: the map-wide tombstone set is empty, so nothing but the
    // attribution step can keep the record out. Without this the test could not
    // tell the two orders apart, because a tag already suppressed map-wide is
    // skipped by the merge in either order.
    map.clear();
    expect(map.getTombstones()).not.toContain(tR);

    const rendered: Array<Array<[string, string[]]>> = [];
    map.subscribe((entries) => rendered.push(entries));

    await eng.orMapSyncHandler.handleORMapSyncRespLeaf({
      mapName: 'tags',
      path: '',
      entries: [{ key: 'K', records: [removedRecord], tombstones: [] }],
    });

    const renderedRemovedValue = rendered
      .flat()
      .some(([key, values]) => key === 'K' && values.includes('removed-value'));
    expect(renderedRemovedValue).toBe(false);
    expect(map.getTombstones()).toContain(tR);
    expect(map.getKeyTombstones('K').has(tR)).toBe(true);
    expect(map.get('K')).not.toContain('removed-value');
    engine.close();
  });

  test('a full-resync REPLACE removes the persisted attribution', async () => {
    const { adapter, engine, eng, map } = await makeEngine();
    map.add('K', 'kept');
    map.add('K', 'gone');
    map.remove('K', 'gone');
    await persistAttribution(engine, ['K']);
    expect((adapter.meta.get(KEY_TOMBSTONES_META) as unknown[]).length).toBe(1);

    await eng.replaceOrMapFromSnapshot('tags');

    expect(adapter.meta.get(KEY_TOMBSTONES_META)).toEqual([]);
    expect(map.getKeyTombstones('K').size).toBe(0);
    engine.close();
  });

  test('a full-resync REPLACE empties every bucket storage holds, including one the map in memory has no key for', async () => {
    const { adapter, engine, eng, map } = await makeEngine();
    const [first, second, third, onDiskOnly] = keysInDistinctBuckets(4);
    for (const key of [first, second, third]) {
      map.add(key, 'gone');
      map.remove(key, 'gone');
    }
    await persistAttribution(engine, [first, second, third]);
    // A bucket written by an earlier session for a key this session never saw.
    adapter.meta.set(attributionBucketKeyOf(onDiskOnly), [[onDiskOnly, ['older-tag']]]);
    // Another map's bucket must not be touched.
    const foreign = orMapKeyTombstonesBucketKey('other', orMapKeyTombstonesBucketOf(first));
    adapter.meta.set(foreign, [[first, ['foreign-tag']]]);
    expect(nonEmptyAttributionEntries(adapter).sort()).toEqual(
      [first, second, third, onDiskOnly].map(attributionBucketKeyOf).sort(),
    );

    const order: string[] = [];
    const setMeta = jest.spyOn(adapter, 'setMeta').mockImplementation(async (key, value) => {
      order.push(`setMeta ${key}`);
      adapter.meta.set(key, value);
    });
    jest.spyOn(map, 'retain').mockImplementation((tags) => {
      order.push('retain');
      ORMap.prototype.retain.call(map, tags);
    });

    await eng.replaceOrMapFromSnapshot('tags');
    setMeta.mockRestore();

    expect(nonEmptyAttributionEntries(adapter)).toEqual([]);
    expect(adapter.meta.get(foreign)).toEqual([[first, ['foreign-tag']]]);
    // All four buckets are emptied before the map in memory drops anything.
    const clearedAt = order.indexOf('retain');
    const bucketWrites = [first, second, third, onDiskOnly].map((key) =>
      order.indexOf(`setMeta ${attributionBucketKeyOf(key)}`),
    );
    for (const at of bucketWrites) {
      expect(at).toBeGreaterThanOrEqual(0);
      expect(at).toBeLessThan(clearedAt);
    }
    engine.close();
  });

  test('a reset that fails part-way aborts with memory whole, and the entries it had emptied are stored again', async () => {
    const { adapter, engine, eng, map } = await makeEngine();
    const keys = keysInDistinctBuckets(3);
    const tags = new Map<string, string>();
    for (const key of keys) {
      map.add(key, 'gone');
      tags.set(key, map.remove(key, 'gone')[0]);
    }
    await persistAttribution(engine, keys);
    const before = new Map(keys.map((key) => [key, adapter.meta.get(attributionBucketKeyOf(key))]));

    // Fail on the second bucket the reset reaches, whichever that is, and only once.
    let bucketWrites = 0;
    const setMeta = jest.spyOn(adapter, 'setMeta').mockImplementation(async (key, value) => {
      if (key.startsWith('__sys__:tags:keyTombstones:') && ++bucketWrites === 2) {
        throw new Error('simulated durable setMeta failure');
      }
      adapter.meta.set(key, value);
    });
    const retain = jest.spyOn(map, 'retain');

    await expect(eng.replaceOrMapFromSnapshot('tags')).rejects.toThrow(
      'simulated durable setMeta failure',
    );
    setMeta.mockRestore();

    expect(retain).not.toHaveBeenCalled();
    await tick();
    for (const key of keys) {
      expect([...map.getKeyTombstones(key)]).toEqual([tags.get(key)]);
      expect(adapter.meta.get(attributionBucketKeyOf(key))).toEqual(before.get(key));
    }
    engine.close();
  });

  test('a server remove that lands during the reset stays, and the attribution held before is gone', async () => {
    const { adapter, engine, eng, map } = await makeEngine();
    const keys = keysInDistinctBuckets(2);
    for (const key of keys) {
      map.add(key, 'gone');
      map.remove(key, 'gone');
    }
    await persistAttribution(engine, keys);
    expect(nonEmptyAttributionEntries(adapter)).toHaveLength(2);

    const key = await persistDuringReset(adapter, engine, keys, () =>
      eng.replaceOrMapFromSnapshot('tags'),
    );

    expect([...map.getSnapshot().keyTombstones]).toEqual([[key, new Set(['server-tag'])]]);
    expect(nonEmptyAttributionEntries(adapter)).toEqual([attributionBucketKeyOf(key)]);
    expect(adapter.meta.get(attributionBucketKeyOf(key))).toEqual([[key, ['server-tag']]]);
    engine.close();
  });

  test('a FAILED attribution reset aborts the resync before the map is cleared (memory and disk both keep the old attribution)', async () => {
    const { adapter, engine, eng, map } = await makeEngine();
    map.add('K', 'kept');
    map.add('K', 'gone');
    const [tag] = map.remove('K', 'gone');
    await persistAttribution(engine, ['K']);
    const persistedBefore = adapter.meta.get(KEY_TOMBSTONES_META);
    expect(persistedBefore).toEqual([['K', [tag]]]);

    const retain = jest.spyOn(map, 'retain');
    adapter.failSetMetaKeys.add(KEY_TOMBSTONES_META);

    await expect(eng.replaceOrMapFromSnapshot('tags')).rejects.toThrow(
      'simulated durable setMeta failure',
    );

    // Fail-closed: the durable reset comes first, so its failure leaves the
    // in-memory attribution untouched instead of clearing it while disk still
    // claims the old one.
    expect(retain).not.toHaveBeenCalled();
    expect(map.get('K')).toEqual(['kept']);
    expect([...map.getKeyTombstones('K')]).toEqual([tag]);
    expect(adapter.meta.get(KEY_TOMBSTONES_META)).toEqual(persistedBefore);
    engine.close();
  });
});

/**
 * A map reset (the server demands a fresh sync of the map) is the second path
 * that wipes an OR-Map, next to the full-resync REPLACE, and it owes the
 * persisted attribution the same treatment. Attribution that stays on disk
 * after the map it describes is gone comes back on the next load as tombstones
 * of keys the server no longer attributes anything to; and clearing memory
 * before the durable reset has landed would leave disk claiming an attribution
 * that memory has already lost if that write fails.
 */
describe('SyncEngine map reset — per-key tombstone attribution', () => {
  const KEY_TOMBSTONES_META = attributionBucketKeyOf('K');

  async function engineWithAttributedTombstone() {
    const adapter = new MemoryAdapter();
    const engine = new SyncEngine({
      nodeId: 'n1',
      connectionProvider: new NullConnectionProvider(),
      storageAdapter: adapter,
    });
    // Let the constructor's async op-log load settle before touching the engine.
    await new Promise((r) => setTimeout(r, 25));
    const map = new ORMap<string, string>(engine.getHLC());
    engine.registerMap('tags', map);

    map.add('K', 'kept');
    map.add('K', 'gone');
    const [tag] = map.remove('K', 'gone');
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine's OR-Map storage is private
    await (engine as any).persistOrMap('tags', [listEntry('K')]);
    await persistAttribution(engine, ['K']);
    expect(adapter.meta.get(KEY_TOMBSTONES_META)).toEqual([['K', [tag]]]);

    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the reset is private to the engine and only reachable from a server reset message
    const eng = engine as any;
    return { adapter, engine, eng, map, tag };
  }

  test('a reset leaves no persisted attribution behind', async () => {
    const { adapter, engine, eng, map } = await engineWithAttributedTombstone();

    await eng.resetMap('tags');

    expect(map.getSnapshot().keyTombstones.size).toBe(0);
    expect(adapter.kv.has('tags:K')).toBe(false);
    // The meta store has no delete, so "no attribution" is an empty entry.
    expect(adapter.meta.get(KEY_TOMBSTONES_META) ?? []).toEqual([]);
    expect(nonEmptyAttributionEntries(adapter)).toEqual([]);
    engine.close();
  });

  test('a FAILED attribution reset aborts the map reset before the map is cleared (memory and disk both keep the old attribution)', async () => {
    const { adapter, engine, eng, map, tag } = await engineWithAttributedTombstone();
    const persistedBefore = adapter.meta.get(KEY_TOMBSTONES_META);
    const retain = jest.spyOn(map, 'retain');
    adapter.failSetMetaKeys.add(KEY_TOMBSTONES_META);

    await expect(eng.resetMap('tags')).rejects.toThrow('simulated durable setMeta failure');

    expect(retain).not.toHaveBeenCalled();
    expect(map.get('K')).toEqual(['kept']);
    expect([...map.getKeyTombstones('K')]).toEqual([tag]);
    expect(adapter.meta.get(KEY_TOMBSTONES_META)).toEqual(persistedBefore);
    // Nothing of the reset happened: the key's records are still stored too.
    expect(adapter.kv.has('tags:K')).toBe(true);
    engine.close();
  });

  test('a reset empties every bucket storage holds, including one the map in memory has no key for', async () => {
    const { adapter, engine, eng, map } = await engineWithAttributedTombstone();
    const [first, second, onDiskOnly] = keysInDistinctBuckets(3);
    for (const key of [first, second]) {
      map.add(key, 'gone');
      map.remove(key, 'gone');
    }
    await persistAttribution(engine, [first, second]);
    adapter.meta.set(attributionBucketKeyOf(onDiskOnly), [[onDiskOnly, ['older-tag']]]);
    const foreign = orMapKeyTombstonesBucketKey('other', orMapKeyTombstonesBucketOf(first));
    adapter.meta.set(foreign, [[first, ['foreign-tag']]]);
    expect(nonEmptyAttributionEntries(adapter).length).toBeGreaterThanOrEqual(3);

    const order: string[] = [];
    const setMeta = jest.spyOn(adapter, 'setMeta').mockImplementation(async (key, value) => {
      order.push(`setMeta ${key}`);
      adapter.meta.set(key, value);
    });
    jest.spyOn(map, 'retain').mockImplementation((tags) => {
      order.push('retain');
      ORMap.prototype.retain.call(map, tags);
    });

    await eng.resetMap('tags');
    setMeta.mockRestore();

    expect(nonEmptyAttributionEntries(adapter)).toEqual([]);
    expect(map.getSnapshot().keyTombstones.size).toBe(0);
    expect(adapter.meta.get(foreign)).toEqual([[first, ['foreign-tag']]]);
    const clearedAt = order.indexOf('retain');
    expect(clearedAt).toBeGreaterThan(0);
    for (const key of ['K', first, second, onDiskOnly]) {
      const at = order.indexOf(`setMeta ${attributionBucketKeyOf(key)}`);
      expect(at).toBeGreaterThanOrEqual(0);
      expect(at).toBeLessThan(clearedAt);
    }
    engine.close();
  });

  test('a server remove that lands during the reset stays, and the attribution held before is gone', async () => {
    const { adapter, engine, eng, map } = await engineWithAttributedTombstone();
    const [other] = keysInDistinctBuckets(2).filter(
      (key) => attributionBucketKeyOf(key) !== KEY_TOMBSTONES_META,
    );
    map.add(other, 'gone');
    map.remove(other, 'gone');
    await persistAttribution(engine, [other]);
    expect(nonEmptyAttributionEntries(adapter)).toHaveLength(2);

    const key = await persistDuringReset(adapter, engine, ['K', other], () => eng.resetMap('tags'));

    expect([...map.getSnapshot().keyTombstones]).toEqual([[key, new Set(['server-tag'])]]);
    expect(nonEmptyAttributionEntries(adapter)).toEqual([attributionBucketKeyOf(key)]);
    engine.close();
  });

  test('a FAILED reset does not leave attribution writes of the map held', async () => {
    const { adapter, engine, eng, map, tag } = await engineWithAttributedTombstone();
    adapter.failSetMetaKeys.add(KEY_TOMBSTONES_META);
    await expect(eng.resetMap('tags')).rejects.toThrow('simulated durable setMeta failure');
    adapter.failSetMetaKeys.clear();

    map.applyTombstone('server-tag', 'K');
    const persisted = persistAttribution(engine, ['K']).then(() => 'persisted');
    expect(await Promise.race([persisted, tick(200).then(() => 'still held')])).toBe('persisted');
    expect(adapter.meta.get(KEY_TOMBSTONES_META)).toEqual([['K', [tag, 'server-tag']]]);
    engine.close();
  });

  test('a reset of a name with no map in memory still empties the buckets left on disk', async () => {
    const { adapter, engine, eng } = await engineWithAttributedTombstone();
    const leftover = orMapKeyTombstonesBucketKey('closed', orMapKeyTombstonesBucketOf('K'));
    adapter.meta.set(leftover, [['K', ['older-tag']]]);

    await eng.resetMap('closed');

    expect(adapter.meta.get(leftover)).toEqual([]);
    // The map that was not reset keeps its attribution.
    expect(nonEmptyAttributionEntries(adapter)).toEqual([KEY_TOMBSTONES_META]);
    engine.close();
  });
});
