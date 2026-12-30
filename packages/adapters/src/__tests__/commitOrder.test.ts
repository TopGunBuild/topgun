/**
 * Writes reach the database in the order they were made (TG-SYNC-004 (f)): over
 * the opening of the database, and behind an encryption that takes its time.
 * Everything here runs over the real `IDBAdapter`.
 */
import { webcrypto } from 'node:crypto';
import { IDBFactory } from 'fake-indexeddb';
import { deserialize, serialize } from '@topgunbuild/core';
import type { LWWRecord } from '@topgunbuild/core';
import {
  EncryptedStorageAdapter,
  IStorageAdapter,
  OpLogEntry,
  StorageMutation,
  SyncEngine,
  SyncEngineConfig,
  TopGunClient,
} from '@topgunbuild/client';
import { EncryptionManager } from '../../../client/src/crypto/EncryptionManager';
import { logger } from '../../../client/src/utils/logger';
import { IDBAdapter } from '../IDBAdapter';
import { followWork } from './helpers/work';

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

const aesKey = async () =>
  (await webcrypto.subtle.importKey('raw', new Uint8Array(32).fill(7), 'AES-GCM', false, [
    'encrypt',
    'decrypt',
  ])) as CryptoKey;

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
      const written = new Promise<void>((resolve) =>
        onOpen(async () => {
          for (let i = 0; i < n; i++) await (kind === 'microtask' ? undefined : macrotask());
          map.set('k', 'b');
          resolve();
        }),
      );
      await adapter.initialize(dbName);
      const client = new TopGunClient({ nodeId: 'writer', storage: adapter });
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
});

describe('the stored ops are read before the database is open', () => {
  const engines: SyncEngine[] = [];
  const sharedIndexedDB = globalThis.indexedDB;
  // The engine opens the one default database, so each test gets one of its own.
  beforeEach(() => {
    globalThis.indexedDB = new IDBFactory();
  });
  afterEach(() => {
    globalThis.indexedDB = sharedIndexedDB;
    jest.useRealTimers();
    for (const engine of engines.splice(0)) engine.close();
  });

  /** An engine whose connection is admitted at once, the ids it sends, and its writes. */
  function build(storageAdapter: IStorageAdapter) {
    const listeners = new Map<string, (...args: unknown[]) => void>();
    const sent: string[] = [];
    const provider = {
      connect: async () => {
        queueMicrotask(() => {
          listeners.get('connected')!('node');
          const ack = serialize({ type: 'AUTH_ACK' });
          listeners.get('message')!('node', new Uint8Array(ack).buffer);
        });
      },
      getConnection: () => undefined,
      getAnyConnection: () => undefined,
      isConnected: () => true,
      getConnectedNodes: () => ['node'],
      on: (event: string, handler: (...args: unknown[]) => void) => listeners.set(event, handler),
      off: () => undefined,
      send: (data: Uint8Array) => {
        const message = deserialize(data) as { type: string; payload: { ops: OpLogEntry[] } };
        if (message.type === 'OP_BATCH') sent.push(...message.payload.ops.map((op) => op.key));
      },
      forceReconnect: () => undefined,
      close: async () => undefined,
      transport: 'websocket',
    };
    const engine = new SyncEngine({
      nodeId: 'late',
      connectionProvider: provider as unknown as SyncEngineConfig['connectionProvider'],
      storageAdapter,
      heartbeat: { enabled: false },
    });
    engines.push(engine);
    const write = (key: string) => {
      const timestamp = engine.getHLC().now();
      const record = { value: key, timestamp };
      return engine.recordOperation(MAP, 'PUT', key, { record, timestamp });
    };
    return { engine, sent, write };
  }

  /** Leaves one unsent op of an earlier session in the database. */
  async function storeOne(
    wrap: (inner: IDBAdapter) => IStorageAdapter,
    name = 'topgun_offline_db',
  ): Promise<void> {
    const adapter = wrap(newAdapter());
    await adapter.initialize(name);
    await adapter.appendOpLog(opOf('stored', 1));
  }

  it.each([
    ['in the same step', 0],
    ['1 turn later', 1],
    ['2 turns later', 2],
    ['3 turns later', 3],
    ['10 turns later', 10],
    ['a macrotask later', -1],
  ])('from an adapter opened %s: the stored op is answered', async (_name, turns) => {
    await storeOne((inner) => inner, dbName);
    const adapter = newAdapter();
    const read = adapter.getPendingOps();
    if (turns < 0) await macrotask();
    for (let n = 0; n < turns; n++) await undefined;
    void adapter.initialize(dbName);
    expect((await read).map((op) => op.key)).toEqual(['stored']);
  });

  it('by an engine: the stored op is loaded, and sent before a new one', async () => {
    await storeOne((inner) => inner);
    const { engine, sent, write } = build(newAdapter());
    await write('new');
    await settle();
    expect(sent).toEqual(['stored', 'new']);
    expect(engine.getPendingOpsCount()).toBe(2);
  });

  it('by an engine an awaited factory built over an encrypting adapter: the same', async () => {
    const quiet = followWork();
    const key = await aesKey();
    const wrap = (inner: IDBAdapter) => new EncryptedStorageAdapter(inner, key);
    await storeOne(wrap);
    const create = async () => {
      await aesKey();
      return build(wrap(newAdapter()));
    };
    const { sent, write } = await create();
    await write('new');
    await quiet();
    expect(sent).toEqual(['stored', 'new']);
  });

  it('a database that does not open ends the read, before or after the open failed', async () => {
    jest.spyOn(indexedDB, 'open').mockImplementation(() => {
      throw new Error('the open failed');
    });
    const adapter = newAdapter();
    const early = expect(adapter.getPendingOps()).rejects.toThrow('the open failed');
    await adapter.initialize(dbName);
    await early;
    await expect(adapter.getPendingOps()).rejects.toThrow('the open failed');
  });

  it('an open that does not end: one ERROR after 30 s', async () => {
    jest.useFakeTimers();
    const open = indexedDB.open.bind(indexedDB);
    jest.spyOn(indexedDB, 'open').mockImplementation((name, version) => {
      const request = open(name, version);
      request.addEventListener = () => undefined;
      return request;
    });
    const errors = jest.spyOn(logger, 'error').mockImplementation(() => undefined as never);
    // Not closed at the end: close() waits for the open.
    build(new IDBAdapter());
    await jest.advanceTimersByTimeAsync(29_999);
    expect(errors).toHaveBeenCalledTimes(0);
    await jest.advanceTimersByTimeAsync(600_000);
    expect(errors).toHaveBeenCalledTimes(1);
  });
});

describe('writes behind a slow encryption', () => {
  let inner: IDBAdapter;
  let sealed: EncryptedStorageAdapter;
  /** Encryptions that started and have not ended, oldest first. */
  let started: Array<{ end: () => void; fail: (err: Error) => void; ended: Promise<void> }>;

  beforeEach(async () => {
    inner = newAdapter();
    await inner.initialize(dbName);
    sealed = new EncryptedStorageAdapter(inner, await aesKey());
    started = [];
    const encrypt = EncryptionManager.encrypt.bind(EncryptionManager);
    jest.spyOn(EncryptionManager, 'encrypt').mockImplementation(async (k, data) => {
      let markEnded!: () => void;
      const ended = new Promise<void>((resolve) => (markEnded = resolve));
      try {
        await new Promise<void>((resolve, reject) =>
          started.push({ end: resolve, fail: reject, ended }),
        );
        return await encrypt(k, data);
      } finally {
        markEnded();
      }
    });
  });

  /** Ends every encryption, the last one started first, each with time to be stored. */
  async function endInReverse(): Promise<void> {
    await settle(5);
    while (started.length > 0) {
      const last = started.pop()!;
      last.end();
      // The real encryption runs on another thread and takes as long as the machine lets it.
      await last.ended;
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
    await started[2].ended;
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

  it.each(['appendOpLog', 'commitWrite'] as const)(
    'an entry changed right after %s is stored as it was at the call',
    async (kind) => {
      const timestamp = { millis: 1, counter: 0, nodeId: 'n' };
      const orRecord = { value: 'o', timestamp, tag: 't' };
      const entry = { ...opOf('k', 'a'), record: { value: 'a', timestamp }, orRecord };
      const made = { ...entry };
      const call =
        kind === 'appendOpLog' ? sealed.appendOpLog(entry) : sealed.commitWrite([], entry);
      Object.assign(entry, { key: 'changed', value: 'changed', mapName: 'changed', orTag: 'new' });
      Object.assign(entry, { record: undefined, orRecord: undefined });
      await endInReverse();
      const id = await call;
      expect(await sealed.getPendingOps()).toEqual([{ ...made, id }]);
    },
  );

  it('a remove whose object is reused for a put right after the call is stored as a remove', async () => {
    const mutation: StorageMutation = { type: 'remove', key: 'k', store: 'kv' };
    const handed = jest.spyOn(inner, 'commitWrite');
    const call = sealed.commitWrite([mutation], opOf('k', null));
    Object.assign(mutation, { type: 'put', value: 'not to be stored in the clear' });
    await endInReverse();
    await call;
    expect(handed.mock.calls[0][0]).toEqual([{ type: 'remove', key: 'k', store: 'kv' }]);
  });

  it('close() waits for the writes made before it, and they are stored', async () => {
    const calls = [sealed.put('k', 'a'), commit('c', 'x')];
    let isClosed = false;
    const closed = sealed.close().then(() => (isClosed = true));
    const late = expect(sealed.put('late', 1)).rejects.toThrow('closed');
    await settle(5);
    expect(isClosed).toBe(false);
    await endInReverse();
    await Promise.all([...calls, closed, late]);
    // Not awaited: what is asked from here on is asked of the database opened again.
    void sealed.initialize(dbName);
    expect(await sealed.get('k')).toBe('a');
    expect(await storedOps(sealed)).toEqual([['c', 'x']]);
    expect(await sealed.getAllKeys()).toEqual(['k', `${MAP}:c`]);
  });

  it('opened again while close() waits for a write: it is open afterwards', async () => {
    const write = sealed.put('k', 'a');
    const closed = sealed.close();
    const reopened = sealed.initialize(dbName);
    await endInReverse();
    await Promise.all([write, closed, reopened]);
    expect(await sealed.get('k')).toBe('a');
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
