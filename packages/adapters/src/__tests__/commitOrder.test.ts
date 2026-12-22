/**
 * Writes reach the database in the order they were made (TG-SYNC-004 (f)): over
 * the opening of the database, and behind an encryption that takes its time.
 * Everything here runs over the real `IDBAdapter`.
 */
import { webcrypto } from 'node:crypto';
import type { LWWRecord } from '@topgunbuild/core';
import {
  EncryptedStorageAdapter,
  IStorageAdapter,
  OpLogEntry,
  TopGunClient,
} from '@topgunbuild/client';
import { EncryptionManager } from '../../../client/src/crypto/EncryptionManager';
import { IDBAdapter } from '../IDBAdapter';

const MAP = 'm';
const realSetImmediate = setImmediate;
const macrotask = () => new Promise<void>((resolve) => realSetImmediate(resolve));
const settle = async (rounds = 60) => {
  for (let i = 0; i < rounds; i++) await macrotask();
};

let dbCounter = 0;
let dbName: string;
let opened: IStorageAdapter[];
const unhandled: unknown[] = [];
const onUnhandled = (reason: unknown) => unhandled.push(reason);

beforeAll(() => process.on('unhandledRejection', onUnhandled));
afterAll(() => {
  process.off('unhandledRejection', onUnhandled);
});
beforeEach(() => {
  dbName = `commit_order_${Date.now()}_${dbCounter++}`;
  opened = [];
  unhandled.length = 0;
});
afterEach(async () => {
  jest.restoreAllMocks();
  await settle(5);
  for (const adapter of opened) await adapter.close();
  expect(unhandled).toEqual([]);
});

function newAdapter(): IDBAdapter {
  const adapter = new IDBAdapter();
  opened.push(adapter);
  return adapter;
}

const opOf = (key: string, value: unknown): Omit<OpLogEntry, 'id'> =>
  ({ mapName: MAP, opType: 'PUT', key, value, synced: 0 }) as unknown as Omit<OpLogEntry, 'id'>;

/** `[key, value]` of every stored op, in row-id order. */
async function storedOps(adapter: IStorageAdapter): Promise<Array<[string, unknown]>> {
  const rows = await adapter.getPendingOps();
  const ids = rows.map((row) => row.id as number);
  expect(ids).toEqual([...ids].sort((x, y) => x - y));
  return rows.map((row) => [row.key, (row.record as LWWRecord<unknown> | undefined)?.value]);
}

describe('writes queued while the database opens', () => {
  /** Runs `then` in the event that reports the database open, before the adapter hears of it. */
  function onOpen(then: () => void): void {
    const open = indexedDB.open.bind(indexedDB);
    jest.spyOn(indexedDB, 'open').mockImplementationOnce((name, version) => {
      const request = open(name, version);
      request.addEventListener('success', then);
      return request;
    });
  }

  const steps: Array<[string, number]> = [
    ...Array.from({ length: 16 }, (_, n): [string, number] => ['microtask', n]),
    ...Array.from({ length: 24 }, (_, n): [string, number] => ['macrotask', n]),
  ];

  it.each(steps)(
    'a write made in %s %i after the open lands after the queued ones',
    async (kind, n) => {
      const adapter = newAdapter();
      const client = new TopGunClient({ nodeId: 'writer', storage: adapter });
      const written = new Promise<void>((resolve) =>
        onOpen(async () => {
          for (let i = 0; i < n; i++) await (kind === 'microtask' ? undefined : macrotask());
          map.set('k', 'b');
          resolve();
        }),
      );
      await adapter.initialize(dbName);
      const map = client.getMap<string, string>(MAP);
      for (let i = 0; i < 10; i++) map.set(`other${i}`, 'x');
      map.set('k', 'a');
      await written;
      await settle();

      const others = Array.from({ length: 10 }, (_, i) => [`other${i}`, 'x']);
      expect(await storedOps(adapter)).toEqual([...others, ['k', 'a'], ['k', 'b']]);
      expect((await adapter.get<string>(`${MAP}:k`)).value).toBe('b');
      client.close();

      const again = newAdapter();
      await again.initialize(dbName);
      const reader = new TopGunClient({ nodeId: 'reader', storage: again });
      const read = reader.getMap<string, string>(MAP);
      await settle();
      expect(read.get('k')).toBe('b');
      reader.close();
    },
  );

  it('a queued call that fails rejects alone', async () => {
    const adapter = newAdapter();
    await adapter.initialize(dbName);
    const calls = [
      adapter.put('one', 1),
      adapter.put('two', () => 'a function cannot be stored'),
      adapter.commitWrite([{ store: 'kv', type: 'put', key: 'three', value: 3 }], opOf('three', 3)),
      adapter.setMeta('four', 4),
    ];
    const outcomes = await Promise.allSettled(calls);
    expect(outcomes.map((o) => o.status)).toEqual([
      'fulfilled',
      'rejected',
      'fulfilled',
      'fulfilled',
    ]);
    expect(await adapter.get('one')).toBe(1);
    expect(await adapter.get('two')).toBeUndefined();
    expect(await adapter.get('three')).toBe(3);
    expect(await adapter.getMeta('four')).toBe(4);
  });

  it.each(Array.from({ length: 16 }, (_, n) => n))(
    'a read made %i steps after the open sees every queued write',
    async (n) => {
      const adapter = newAdapter();
      const read = new Promise<OpLogEntry[]>((resolve) =>
        onOpen(async () => {
          for (let i = 0; i < n; i++) await undefined;
          resolve(adapter.getPendingOps());
        }),
      );
      await adapter.initialize(dbName);
      const early = adapter.getPendingOps();
      const writes = Array.from({ length: 10 }, (_, i) => adapter.appendOpLog(opOf(`k${i}`, i)));
      await Promise.all(writes);
      expect(await read).toHaveLength(10);
      expect(await early).toHaveLength(10);
    },
  );

  it('an engine built before `initialize` is called still reads the stored ops', async () => {
    // The documented start: the client is constructed, then `start()` opens the storage.
    const first = newAdapter();
    await first.initialize(dbName);
    await first.appendOpLog(opOf('stored', 1));
    const adapter = newAdapter();
    const client = new TopGunClient({ nodeId: 'late', storage: adapter });
    void adapter.initialize(dbName);
    await settle();
    expect(client.getPendingOpsCount()).toBe(1);
    client.close();
  });
});

describe('writes behind a slow encryption', () => {
  let inner: IDBAdapter;
  let sealed: EncryptedStorageAdapter;
  /** Encryptions that started and have not ended, oldest first. */
  let started: Array<{ end: () => void; fail: (err: Error) => void }>;

  beforeEach(async () => {
    inner = newAdapter();
    await inner.initialize(dbName);
    const key = (await webcrypto.subtle.importKey(
      'raw',
      new Uint8Array(32).fill(7),
      'AES-GCM',
      false,
      ['encrypt', 'decrypt'],
    )) as CryptoKey;
    sealed = new EncryptedStorageAdapter(inner, key);
    started = [];
    const encrypt = EncryptionManager.encrypt.bind(EncryptionManager);
    jest.spyOn(EncryptionManager, 'encrypt').mockImplementation(async (k, data) => {
      await new Promise<void>((resolve, reject) => started.push({ end: resolve, fail: reject }));
      return encrypt(k, data);
    });
  });

  /** Ends every encryption, the last one started first, each with time to be stored. */
  async function endInReverse(): Promise<void> {
    await settle(5);
    while (started.length > 0) {
      started.pop()!.end();
      await settle(5);
    }
  }
  const commit = (key: string, value: string) =>
    sealed.commitWrite([{ store: 'kv', type: 'put', key: `${MAP}:${key}`, value }], {
      ...opOf(key, value),
      record: { value, timestamp: { millis: 1, counter: 0, nodeId: 'n' } },
    });

  it('two writes of one key: rows and record as made', async () => {
    const calls = [commit('k', 'a'), commit('k', 'b')];
    await endInReverse();
    const [first, second] = await Promise.all(calls);
    expect(second).toBeGreaterThan(first);
    expect(await storedOps(sealed)).toEqual([
      ['k', 'a'],
      ['k', 'b'],
    ]);
    expect(await sealed.get(`${MAP}:k`)).toBe('b');
  });

  it('a commitWrite, then a setMeta of one entry: the setMeta stays', async () => {
    const calls = [
      sealed.commitWrite(
        [{ store: 'meta', type: 'put', key: 'entry', value: 'old' }],
        opOf('k', 1),
      ),
      sealed.setMeta('entry', 'new'),
    ];
    await endInReverse();
    await Promise.all(calls);
    expect(await sealed.getMeta('entry')).toBe('new');
  });

  it('a put, then a remove of one key: the key is gone', async () => {
    const calls = [sealed.put('k', 'a'), sealed.remove('k')];
    await endInReverse();
    await Promise.all(calls);
    expect(await sealed.get('k')).toBeUndefined();
  });

  it('one call of each kind waits for a slow write ahead of it', async () => {
    const handed: string[] = [];
    const kinds = ['put', 'remove', 'setMeta', 'batchPut', 'appendOpLog', 'commitWrite'] as const;
    for (const kind of kinds) {
      const call = (inner[kind] as (...args: unknown[]) => Promise<unknown>).bind(inner);
      jest.spyOn(inner, kind).mockImplementation(((...args: unknown[]) => {
        handed.push(kind === 'put' ? `put ${args[0]}` : kind);
        return call(...args);
      }) as never);
    }
    const calls: Array<Promise<unknown>> = [
      sealed.put('slow', 's'),
      sealed.put('p', 1),
      sealed.remove('gone'),
      sealed.setMeta('meta', 2),
      sealed.batchPut(new Map([['batch', 3]])),
      sealed.appendOpLog(opOf('append', 4)),
      commit('commit', 'c'),
    ];
    await endInReverse();
    await Promise.all(calls);
    expect(handed).toEqual([
      'put slow',
      'put p',
      'remove',
      'setMeta',
      'batchPut',
      'appendOpLog',
      'commitWrite',
    ]);
    expect(await sealed.get('p')).toBe(1);
    expect(await sealed.getMeta('meta')).toBe(2);
    expect(await sealed.get('batch')).toBe(3);
    const rows = await sealed.getPendingOps();
    expect(rows.map((row) => [row.key, row.value])).toEqual([
      ['append', 4],
      ['commit', 'c'],
    ]);
  });

  it('an encryption that fails while a slow write is ahead rejects its own call only', async () => {
    const slow = sealed.put('k', 'a');
    const failing = sealed.put('k', 'broken');
    const last = sealed.put('k', 'c');
    await settle(5);
    expect(started).toHaveLength(3);
    started[1].fail(new Error('encryption failed'));
    // The next write is ready too, and must still wait for the slow one.
    started[2].end();
    await settle(5);
    expect(unhandled).toEqual([]);
    expect(await inner.get('k')).toBeUndefined();

    started[0].end();
    await expect(failing).rejects.toThrow('encryption failed');
    await Promise.all([slow, last]);
    expect(await sealed.get('k')).toBe('c');
  });

  it('all encryptions start at once, those of one batch included', async () => {
    const calls: Array<Promise<unknown>> = [
      sealed.batchPut(
        new Map([
          ['x', 1],
          ['y', 2],
          ['z', 3],
        ]),
      ),
      sealed.put('p', 4),
      // The mutation, and the value and the record of the op.
      commit('k', 'a'),
    ];
    await settle(5);
    expect(started).toHaveLength(3 + 1 + 3);
    await endInReverse();
    await Promise.all(calls);
    expect(await sealed.get('z')).toBe(3);
  });

  it('a write is handed over while the one before it is still being stored', async () => {
    let stored!: () => void;
    const storing = new Promise<void>((resolve) => (stored = resolve));
    const put = jest.spyOn(inner, 'put').mockImplementationOnce(() => storing);
    const calls = [sealed.put('first', 1), sealed.put('second', 2)];
    await endInReverse();
    expect(put.mock.calls.map(([key]) => key)).toEqual(['first', 'second']);
    await calls[1];
    stored();
    await calls[0];
  });

  it('reads and deletes are answered while a write encrypts', async () => {
    const id = await inner.appendOpLog(opOf('k', 1));
    await inner.put('plain', 'p');
    const write = sealed.put('k', 'a');
    await settle(5);
    expect(await sealed.get('plain')).toBe('p');
    await sealed.deleteOp(id);
    expect(await sealed.getPendingOps()).toEqual([]);
    expect(started).toHaveLength(1);
    await endInReverse();
    await write;
  });
});
