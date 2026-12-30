/**
 * Writes made while an OR-Map loads, over the real `IDBAdapter`, plain and under
 * `EncryptedStorageAdapter` (TG-SYNC-004 (g)): they keep what was stored, and a restart
 * before the load ended loses neither them nor what was stored.
 */
import { webcrypto } from 'node:crypto';
import { HLC } from '@topgunbuild/core';
import type { ORMap, ORMapRecord } from '@topgunbuild/core';
import { EncryptedStorageAdapter, IStorageAdapter, TopGunClient } from '@topgunbuild/client';
import { Wire } from '../../../client/src/__tests__/helpers/orMapHarness';
import {
  orMapKeyTombstonesBucketKey,
  orMapKeyTombstonesBucketOf,
} from '../../../client/src/utils/orMapKeyTombstones';
import { IDBAdapter } from '../IDBAdapter';
import { followWork } from './helpers/work';

jest.mock('../../../client/src/connection/SingleServerProvider', () => ({
  get SingleServerProvider() {
    return jest.requireActual('../../../client/src/__tests__/helpers/orMapHarness').Wire;
  },
}));

const MAP = 'm';
const T_KEY = `__sys__:${MAP}:tombstones`;
const B_KEY = orMapKeyTombstonesBucketKey(MAP, orMapKeyTombstonesBucketOf('K'));

const hlc = new HLC('earlier');
const record = (value: string): ORMapRecord<string> => {
  const timestamp = hlc.now();
  return { value, timestamp, tag: HLC.toString(timestamp) };
};
/** Resolves when nothing encrypts, decrypts or uses the database any more. */
let quiet: () => Promise<void>;

let dbName: string;
let dbCounter = 0;
let key: CryptoKey;
const closing: Array<() => Promise<unknown>> = [];

beforeAll(async () => {
  key = (await webcrypto.subtle.importKey('raw', new Uint8Array(32).fill(7), 'AES-GCM', false, [
    'encrypt',
    'decrypt',
  ])) as CryptoKey;
});
beforeEach(() => {
  dbName = `load_window_${Date.now()}_${dbCounter++}`;
  quiet = followWork();
});
afterEach(async () => {
  // A database closed under a running call would fail it.
  await quiet();
  for (const close of closing.splice(0)) await close();
  jest.restoreAllMocks();
});

type Reads = (method: string, storageKey?: string) => boolean;

describe.each(['plain', 'encrypted'])('over IndexedDB, %s', (kind) => {
  async function open(): Promise<IStorageAdapter> {
    const idb = new IDBAdapter();
    await idb.initialize(dbName);
    closing.push(() => idb.close());
    return kind === 'plain' ? idb : new EncryptedStorageAdapter(idb, key);
  }

  /** Holds the answers of the reads `held` names; after `cut` no call reaches the database. */
  function gated(adapter: IStorageAdapter, held: Reads) {
    let release!: () => void;
    const released = new Promise<void>((resolve) => (release = resolve));
    let isCut = false;
    const gate = new Proxy(adapter, {
      get(target, name: keyof IStorageAdapter) {
        const method = target[name];
        if (typeof method !== 'function') return method;
        return (...args: unknown[]) => {
          if (isCut) return new Promise(() => undefined);
          const answer = (method as (...a: unknown[]) => unknown).apply(target, args);
          return held(name, args[0] as string) ? released.then(() => answer) : answer;
        };
      },
    });
    return { gate, release, cut: () => (isCut = true) };
  }

  async function start(held: Reads = () => false) {
    const { gate, release, cut } = gated(await open(), held);
    const wire = new Wire();
    Wire.next = wire;
    const client = new TopGunClient({
      serverUrl: 'ws://wire',
      nodeId: `device-${closing.length}`,
      storage: gate,
    });
    closing.push(() => client.close());
    const map = client.getORMap<string, string>(MAP);
    const seen: string[] = [];
    map.subscribe((entries) => seen.push(...entries.flatMap(([, values]) => values)));
    return { client, wire, map, release, cut, seen };
  }

  /** `K` holds two values and a tombstone, `Z` one value whose list is read last. */
  async function seed() {
    const db = await open();
    const [old, doomed, last, gone] = ['old', 'doomed', 'last', 'gone'].map(record);
    await db.setMeta('__sys__:ormapBackfillDone', true);
    await db.setMeta(`__sys__:${MAP}:ormap`, 1);
    await db.put(`${MAP}:K`, [old, doomed]);
    await db.put(`${MAP}:Z`, [last]);
    await db.setMeta(T_KEY, [gone.tag]);
    await db.setMeta(B_KEY, [['K', [gone.tag]]]);
    return { db, old, doomed, gone };
  }

  const stored = async (db: IStorageAdapter) => ({
    K: ((await db.get<string>(`${MAP}:K`)) as ORMapRecord<string>[]).map((r) => r.value).sort(),
    Z: ((await db.get<string>(`${MAP}:Z`)) as ORMapRecord<string>[]).map((r) => r.value),
    tombstones: ((await db.getMeta(T_KEY)) as string[]).sort(),
    attributed: Object.fromEntries(
      ((await db.getMeta(B_KEY)) as Array<[string, string[]]>).map(([k, tags]) => [
        k,
        [...tags].sort(),
      ]),
    ),
  });

  test.each<[string, Reads]>([
    ['the tombstone set', (m, k) => m === 'getMeta' && k === T_KEY],
    ['the listing of the meta keys', (m) => m === 'getAllMetaKeys'],
    ['a bucket', (m, k) => m === 'getMeta' && k === B_KEY],
    ['the listing of the keys', (m) => m === 'getAllKeys'],
    ['the list of a key', (m, k) => m === 'get' && k === `${MAP}:K`],
    ['the list of a later key', (m, k) => m === 'get' && k === `${MAP}:Z`],
  ])('a load held at %s: the union is stored', async (_read, held) => {
    const { db, doomed, gone } = await seed();
    const before = await stored(db);
    const { client, map, release } = await start(held);
    await quiet();
    map.add('K', 'fresh');
    const isLoaded = map.get('K').includes('old');
    const removed = isLoaded ? map.remove('K', 'old') : [];
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- a server event is delivered straight to the engine
    void (client as any).syncEngine.applyServerEvent(
      MAP,
      'OR_REMOVE',
      'K',
      undefined,
      undefined,
      doomed.tag,
    );
    await quiet();
    expect(await db.getPendingOps()).toHaveLength(isLoaded ? 2 : 1);
    expect(await stored(db)).toEqual(before);

    release();
    await quiet();
    const values = isLoaded ? ['fresh'] : ['fresh', 'old'];
    const tags = [gone.tag, doomed.tag, ...removed].sort();
    expect(map.get('K').sort()).toEqual(values);
    expect(await stored(db)).toEqual({
      K: values,
      Z: ['last'],
      tombstones: tags,
      attributed: { K: tags },
    });
  });

  describe('a restart before the load ended', () => {
    async function interrupted() {
      const seeds = await seed();
      const first = await start((m, k) => m === 'get' && k === `${MAP}:Z`);
      await quiet();
      first.map.add('K', 'fresh');
      first.map.remove('K', 'old');
      await quiet();
      first.cut();
      return seeds;
    }

    async function expectWhole(
      map: ORMap<string, string>,
      { db, old, gone }: Awaited<ReturnType<typeof interrupted>>,
    ) {
      const tags = [gone.tag, old.tag].sort();
      expect(map.get('K').sort()).toEqual(['doomed', 'fresh']);
      expect(map.get('Z')).toEqual(['last']);
      expect(await stored(db)).toEqual({
        K: ['doomed', 'fresh'],
        Z: ['last'],
        tombstones: tags,
        attributed: { K: tags },
      });
    }

    test('offline, the op log read first: the removed value is never shown', async () => {
      const seeds = await interrupted();
      const { map, release, seen } = await start((m, k) => m === 'getMeta' && k === T_KEY);
      await quiet();
      release();
      await quiet();
      await expectWhole(map, seeds);
      expect(seen).not.toContain('old');
    });

    test('online, the ops acknowledged and their rows deleted while the map reads its keys', async () => {
      const seeds = await interrupted();
      const { map, wire, release, seen } = await start((m) => m === 'get');
      await quiet();
      wire.admit();
      await quiet();
      expect(wire.ops()).toHaveLength(2);
      wire.accept(...wire.ops().map((op) => op.id));
      await quiet();
      expect(await seeds.db.getPendingOps()).toEqual([]);
      release();
      await quiet();
      await expectWhole(map, seeds);
      expect(seen).not.toContain('old');
    });

    test('the op log read after the load: the same state at the end', async () => {
      const seeds = await interrupted();
      const { map, release } = await start((m) => m === 'getPendingOps');
      await quiet();
      release();
      await quiet();
      await expectWhole(map, seeds);
    });
  });
});
