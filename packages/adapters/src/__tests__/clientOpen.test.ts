/**
 * A client that is only constructed keeps its data (TG-SYNC-004 (f)), over the real
 * `IDBAdapter`: nobody calls `initialize()` or `start()` unless a test says so.
 */
import { webcrypto } from 'node:crypto';
import { IDBFactory } from 'fake-indexeddb';
import {
  EncryptedStorageAdapter,
  IStorageAdapter,
  OpLogEntry,
  TopGunClient,
} from '@topgunbuild/client';
import { Wire, settle } from '../../../client/src/__tests__/helpers/orMapHarness';
import { logger } from '../../../client/src/utils/logger';
import { IDBAdapter } from '../IDBAdapter';
import { followWork } from './helpers/work';

jest.mock('../../../client/src/connection/NullConnectionProvider', () => ({
  get NullConnectionProvider() {
    return jest.requireActual('../../../client/src/__tests__/helpers/orMapHarness').Wire;
  },
}));

const DEFAULT_DB = 'topgun_offline_db';
const MAP = 'm';
/** Resolves when nothing encrypts, decrypts or uses the database any more. */
let quiet: () => Promise<void>;
const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

const realIndexedDB = globalThis.indexedDB;
const setIndexedDB = (value: unknown) =>
  Object.defineProperty(globalThis, 'indexedDB', { value, configurable: true, writable: true });
let key: CryptoKey;
const clients: TopGunClient[] = [];
const adapters: IDBAdapter[] = [];
const unhandled: unknown[] = [];
const onUnhandled = (reason: unknown) => unhandled.push(reason);
let errors: jest.SpyInstance;

beforeAll(async () => {
  process.on('unhandledRejection', onUnhandled);
  key = (await webcrypto.subtle.importKey('raw', new Uint8Array(32).fill(7), 'AES-GCM', false, [
    'encrypt',
    'decrypt',
  ])) as CryptoKey;
});
afterAll(() => {
  process.off('unhandledRejection', onUnhandled);
});
beforeEach(() => {
  // Every client uses the one default database, so each test gets databases of its own.
  setIndexedDB(new IDBFactory());
  unhandled.length = 0;
  quiet = followWork();
  errors = jest.spyOn(logger, 'error').mockImplementation(() => undefined as never);
});
afterEach(async () => {
  jest.useRealTimers();
  await quiet();
  for (const client of clients.splice(0)) await client.close();
  for (const adapter of adapters.splice(0)) await adapter.close();
  jest.restoreAllMocks();
  await settle();
  setIndexedDB(realIndexedDB);
  expect(unhandled).toEqual([]);
});

function newAdapter(): IDBAdapter {
  const adapter = new IDBAdapter();
  adapters.push(adapter);
  return adapter;
}
type Kind = 'plain' | 'encrypted';
const wrap = (adapter: IDBAdapter, kind: Kind): IStorageAdapter =>
  kind === 'plain' ? adapter : new EncryptedStorageAdapter(adapter, key);

function start(storage: IStorageAdapter) {
  const wire = new Wire();
  Wire.next = wire;
  const client = new TopGunClient({ nodeId: `device-${clients.length}`, storage });
  clients.push(client);
  return { client, wire, map: client.getMap<string, string>(MAP) };
}

/** What a database holds: the keys of its records and of its unsent ops. */
async function stored(name: string) {
  const adapter = newAdapter();
  await adapter.initialize(name);
  return {
    records: (await adapter.getAllKeys()).sort(),
    ops: (await adapter.getPendingOps()).map((op) => op.key),
  };
}

const kinds: Kind[] = ['plain', 'encrypted'];

describe.each(kinds)('a client that is only constructed, %s', (kind) => {
  it('stores, shows after a reload, sends once and presents its credential', async () => {
    const first = start(wrap(newAdapter(), kind));
    first.wire.admit();
    first.wire.say({ type: 'DEVICE_ACK', deviceId: 'd', deviceToken: 'given' });
    await quiet();
    first.wire.lose();
    first.map.set('k', 'a');
    await quiet();
    await first.client.close();

    const second = start(wrap(newAdapter(), kind));
    await quiet();
    expect(second.map.get('k')).toBe('a');
    second.wire.admit();
    await quiet();
    expect(second.wire.of('DEVICE_HELLO')).toEqual([
      { type: 'DEVICE_HELLO', deviceToken: 'given' },
    ]);
    expect(second.wire.ops().map((op) => op.key)).toEqual(['k']);
    second.wire.accept(second.wire.ops()[0].id);
    await quiet();
    expect((await stored(DEFAULT_DB)).ops).toEqual([]);
    expect(second.wire.ops()).toHaveLength(1);
  });

  it('stores and sends a write made before the database is open', async () => {
    const { wire, map } = start(wrap(newAdapter(), kind));
    map.set('k', 'a');
    wire.admit();
    await quiet();
    expect(await stored(DEFAULT_DB)).toEqual({ records: [`${MAP}:k`], ops: ['k'] });
    expect(wire.ops().map((op) => op.key)).toEqual(['k']);
  });
});

describe('the database does not open', () => {
  /** A database of a later version refuses the open, after some macrotasks. */
  async function refuseTheOpen(): Promise<void> {
    await new Promise<void>((resolve) => {
      const request = indexedDB.open(DEFAULT_DB, 99);
      request.onsuccess = () => {
        request.result.close();
        resolve();
      };
    });
  }

  describe.each(kinds)('%s', (kind) => {
    it.each([
      ['start() is never called', () => undefined],
      ['start() is called and not awaited', (client: TopGunClient) => void client.start()],
    ])('%s: what is written is shown and refused, and said once', async (_name, begin) => {
      await refuseTheOpen();
      const { client, wire, map } = start(wrap(newAdapter(), kind));
      begin(client);
      const other = client.getMap<string, string>('other');
      const set = client.getORMap<string, string>('set');
      const counter = client.getPNCounter('counter');
      let shown: string[] = [];
      client.query(MAP, {}).subscribe((rows) => (shown = rows.map((row) => row._key).sort()));
      client.hybridQuery(MAP, {}).subscribe(() => undefined);

      // Queued behind the open, which then fails.
      map.set('queued', 'x');
      map.set('gone', 'x');
      other.set('k', 'x');
      set.add('k', 'x');
      counter.increment();
      expect(await client.confirmWrite(MAP, 'queued')).toBe('failed');
      await quiet();
      map.set('late', 'x');
      map.remove('gone');
      expect(await client.confirmWrite(MAP, 'late')).toBe('failed');
      expect(await client.confirmWrite(MAP, 'gone')).toBe('failed');
      expect(await client.confirmWrite('other', 'k')).toBe('failed');

      const expectShown = () => {
        expect(shown).toEqual(['late', 'queued']);
        expect([map.get('queued'), map.get('late'), map.get('gone')]).toEqual([
          'x',
          'x',
          undefined,
        ]);
        expect(other.get('k')).toBe('x');
        expect(set.get('k')).toEqual(['x']);
        expect(counter.get()).toBe(1);
      };
      await quiet();
      // The first list follows a refused read by a timer turn or two.
      await wait(50);
      expectShown();
      await wait(1_000);
      expectShown();
      expect(client.getPendingOpsCount()).toBe(0);
      wire.admit();
      await quiet();
      expect(wire.ops()).toEqual([]);
      expect(errors).toHaveBeenCalledTimes(1);
      expect(errors.mock.calls[0][0].err.name).toBe('VersionError');
    });

    it('start() rejects with the error of the open, early and late', async () => {
      const boom = new Error('the open failed');
      jest.spyOn(indexedDB, 'open').mockImplementation(() => {
        throw boom;
      });
      const { client } = start(wrap(newAdapter(), kind));
      await expect(client.start()).rejects.toBe(boom);
      await expect(client.start()).rejects.toBe(boom);
      await wait(1_000);
      await expect(client.start()).rejects.toBe(boom);
      expect(indexedDB.open).toHaveBeenCalledTimes(1);
      expect(errors).toHaveBeenCalledTimes(1);
    });
  });

  it('there is no IndexedDB: a WARN, no ERROR, no timer, and start() says so', async () => {
    setIndexedDB(undefined);
    jest.useFakeTimers();
    const warnings = jest.spyOn(logger, 'warn').mockImplementation(() => undefined as never);
    const wire = new Wire();
    Wire.next = wire;
    const client = new TopGunClient({ storage: newAdapter() });
    clients.push(client);
    await settle();
    expect(jest.getTimerCount()).toBe(0);
    expect(errors).toHaveBeenCalledTimes(0);
    expect(warnings).toHaveBeenCalledTimes(1);
    await expect(client.start()).rejects.toMatchObject({ name: 'NotSupportedError' });
  });
});

describe('the name of the database', () => {
  let warnings: jest.SpyInstance;
  beforeEach(() => {
    warnings = jest.spyOn(console, 'warn').mockImplementation(() => undefined);
  });
  const databases = async () => (await indexedDB.databases()).map(({ name }) => name).sort();

  it('initialize(name) before the client: that database, opened once', async () => {
    const open = jest.spyOn(indexedDB, 'open');
    const adapter = newAdapter();
    await adapter.initialize('mine');
    const { client, map } = start(adapter);
    await client.start();
    map.set('k', 'a');
    await quiet();
    expect(open).toHaveBeenCalledTimes(1);
    expect(await databases()).toEqual(['mine']);
    expect((await stored('mine')).records).toEqual([`${MAP}:k`]);
    expect(warnings).toHaveBeenCalledTimes(0);
  });

  it('initialize(name) after the client: no effect, and a warning', async () => {
    const adapter = newAdapter();
    const { map } = start(adapter);
    await adapter.initialize('mine');
    await adapter.initialize('mine');
    map.set('k', 'a');
    await quiet();
    expect(await databases()).toEqual([DEFAULT_DB]);
    expect((await stored(DEFAULT_DB)).records).toEqual([`${MAP}:k`]);
    expect(warnings).toHaveBeenCalledTimes(1);
    expect(warnings.mock.calls[0][0]).toContain('"mine"');
  });
});

describe('a client built on an adapter that is not open any more', () => {
  it.each([
    ['closed', false],
    ['whose open failed', true],
  ])('%s: the database the application chose is opened again', async (_name, fails) => {
    if (fails) {
      jest.spyOn(indexedDB, 'open').mockImplementationOnce(() => {
        throw new Error('the open failed');
      });
    }
    const adapter = newAdapter();
    await adapter.initialize('mine');
    if (fails) await adapter.waitForReady().catch(() => undefined);
    else await adapter.close();
    const { map } = start(adapter);
    map.set('k', 'a');
    await quiet();
    expect((await indexedDB.databases()).map(({ name }) => name)).toEqual(['mine']);
    expect((await stored('mine')).records).toEqual([`${MAP}:k`]);
  });
});

describe('a closed adapter', () => {
  const op = { mapName: MAP, opType: 'PUT', key: 'k', synced: 0 } as unknown as OpLogEntry;
  const calls: Array<[string, (adapter: IDBAdapter) => Promise<unknown>]> = [
    ['waitForReady', (a) => a.waitForReady()],
    ['get', (a) => a.get('k')],
    ['getMeta', (a) => a.getMeta('k')],
    ['getAllKeys', (a) => a.getAllKeys()],
    ['getAllMetaKeys', (a) => a.getAllMetaKeys()],
    ['getPendingOps', (a) => a.getPendingOps()],
    ['put', (a) => a.put('k', 1)],
    ['remove', (a) => a.remove('k')],
    ['setMeta', (a) => a.setMeta('k', 1)],
    ['batchPut', (a) => a.batchPut(new Map([['k', 1]]))],
    ['commitWrite', (a) => a.commitWrite([], op)],
    ['appendOpLog', (a) => a.appendOpLog(op)],
    ['markOpsSynced', (a) => a.markOpsSynced(1)],
    ['deleteOp', (a) => a.deleteOp(1)],
    ['deleteOps', (a) => a.deleteOps([1])],
  ];
  const expectAllReject = async (adapter: IDBAdapter) => {
    const outcomes = calls.map(async ([name, call]) => {
      const ended = call(adapter).then(
        () => 'answered',
        () => 'rejected',
      );
      return [name, await Promise.race([ended, wait(50).then(() => 'waits')])];
    });
    expect(await Promise.all(outcomes)).toEqual(calls.map(([name]) => [name, 'rejected']));
  };
  const expectWorks = async (adapter: IDBAdapter, value: unknown) => {
    await adapter.put('works', value);
    expect(await adapter.get('works')).toBe(value);
  };

  it('rejects every read and write until it is initialized again', async () => {
    const adapter = newAdapter();
    await adapter.initialize('mine');
    await adapter.put('k', 'a');
    await adapter.close();
    await expectAllReject(adapter);
    await adapter.initialize('mine');
    expect(await adapter.get('k')).toBe('a');
    await expectWorks(adapter, 1);
  });

  it('rejects them also when it was closed before it was ever opened', async () => {
    const adapter = newAdapter();
    const queued = expect(adapter.put('k', 'a')).rejects.toThrow('closed');
    const read = expect(adapter.getPendingOps()).rejects.toThrow('closed');
    await adapter.close();
    await Promise.all([queued, read]);
    await expectAllReject(adapter);
    await adapter.initialize('mine');
    await expectWorks(adapter, 1);
  });

  it('closed during the open: the queued writes are stored first', async () => {
    const adapter = newAdapter();
    void adapter.initialize('mine');
    const queued = adapter.put('k', 'a');
    const closed = adapter.close();
    await expectAllReject(adapter);
    await queued;
    await closed;
    // Opened again under another name, with the first open still running.
    await adapter.initialize('mine');
    const read = expect(
      adapter.get('k').then((value) => {
        if (value === undefined) throw new Error('answered by no database');
        return value;
      }),
    ).resolves.toBe('a');
    await read;
    void adapter.close();
    await adapter.initialize('other');
    await expectWorks(adapter, 2);
    expect((await stored('mine')).records).toEqual(['k']);
    expect((await stored('other')).records).toEqual(['works']);
  });

  it('a read that waits for an open which is replaced meanwhile never answers "nothing"', async () => {
    const adapter = newAdapter();
    void adapter.initialize('mine');
    await adapter.put('k', 'a');
    await adapter.close();
    void adapter.initialize('mine');
    const read = adapter.get('k').catch(() => 'rejected');
    void adapter.close();
    void adapter.initialize('mine');
    const again = adapter.get('k');
    expect(['a', 'rejected']).toContain(await read);
    expect(await again).toBe('a');
  });

  it('a second close() ends with the first, and leaves no connection', async () => {
    const adapter = newAdapter();
    void adapter.initialize('mine');
    const queued = adapter.put('k', 'a');
    let isClosed = false;
    void adapter.close().then(() => (isClosed = true));
    await adapter.close();
    expect(isClosed).toBe(true);
    await queued;
    const deleted = new Promise((resolve) => {
      const request = indexedDB.deleteDatabase('mine');
      request.onsuccess = () => resolve('deleted');
      request.onblocked = () => resolve('blocked by an open connection');
    });
    expect(await deleted).toBe('deleted');
  });

  it('an open that was replaced does not become the current database when it ends', async () => {
    // A connection of an earlier version holds back the second open.
    const old = await new Promise<IDBDatabase>((resolve) => {
      const request = indexedDB.open('second', 1);
      request.onsuccess = () => resolve(request.result);
    });
    const adapter = newAdapter();
    void adapter.initialize('first');
    const queued = adapter.put('k', 1);
    const closed = adapter.close();
    void adapter.initialize('second');
    await queued;
    await closed;
    const write = adapter.put('k', 2);
    write.catch(() => undefined);
    await wait(20);
    old.close();
    await write;
    expect(await adapter.get('k')).toBe(2);
  });

  it('an open that was replaced does not fail the current one when it fails', async () => {
    await new Promise<void>((resolve) => {
      const request = indexedDB.open('refused', 99);
      request.onsuccess = () => {
        request.result.close();
        resolve();
      };
    });
    const adapter = newAdapter();
    void adapter.initialize('refused');
    void adapter.close();
    void adapter.initialize('good');
    await wait(50);
    await expectWorks(adapter, 1);
  });

  it('a read of the stored ops answers from the database it was made on', async () => {
    const seed = newAdapter();
    await seed.initialize('B');
    await seed.appendOpLog(op);
    await seed.close();
    const adapter = newAdapter();
    void adapter.initialize('A');
    const read = adapter.getPendingOps().then(
      (ops) => ops.length,
      () => 'rejected',
    );
    void adapter.close();
    void adapter.initialize('B');
    expect([0, 'rejected']).toContain(await read);
    expect(await adapter.getPendingOps()).toHaveLength(1);
  });

  it('opens again after an open that failed', async () => {
    const adapter = newAdapter();
    const open = jest.spyOn(indexedDB, 'open').mockImplementationOnce(() => {
      throw new Error('the open failed');
    });
    await adapter.initialize('mine');
    const queued = expect(adapter.put('k', 'a')).rejects.toThrow('the open failed');
    await expect(adapter.getPendingOps()).rejects.toThrow('the open failed');
    await queued;
    await adapter.initialize('mine');
    expect(open).toHaveBeenCalledTimes(2);
    await expectWorks(adapter, 1);
    expect(await adapter.getPendingOps()).toEqual([]);
  });
});
