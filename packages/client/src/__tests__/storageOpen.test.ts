/**
 * The engine opens its storage itself, in its constructor (TG-SYNC-004 (f)): over a
 * storage whose open a test holds, ends or fails, and a server it scripts.
 */
import { webcrypto } from 'node:crypto';
import { HLC } from '@topgunbuild/core';
import type { ORMapRecord } from '@topgunbuild/core';
import { EncryptedStorageAdapter } from '../adapters/EncryptedStorageAdapter';
import type { IStorageAdapter } from '../IStorageAdapter';
import { TopGunClient } from '../TopGunClient';
import { logger } from '../utils/logger';
import { Disk, ServerModel, Storage, Wire, settle } from './helpers/orMapHarness';
import type { Frame } from './helpers/orMapHarness';

jest.mock('../connection/SingleServerProvider', () => ({
  get SingleServerProvider() {
    return jest.requireActual('./helpers/orMapHarness').Wire;
  },
}));

const MAP = 'm';
const READS = ['get', 'getMeta', 'getAllKeys', 'getAllMetaKeys', 'getPendingOps'] as const;
const WRITES = [
  'put',
  'remove',
  'setMeta',
  'batchPut',
  'commitWrite',
  'appendOpLog',
  'deleteOps',
  'deleteOp',
] as const;

/**
 * A storage that opens when the test says so. Until then its calls wait, and after a
 * failed open they reject. With `answersEarly` a read made before the open is answered
 * at once with nothing, as by an adapter written before the contract forbade it.
 */
class OpeningStorage extends Storage {
  /** The name of every call made to the adapter, oldest first. */
  readonly log: string[] = [];
  open!: () => void;
  fail!: (err: Error) => void;
  waitForReady?: () => Promise<void>;
  private readonly db = new Promise<void>((resolve, reject) => {
    this.open = () => {
      this.isOpen = true;
      resolve();
    };
    this.fail = reject;
  });
  private isOpen = false;

  constructor(disk: Disk, answersEarly = false) {
    super(disk);
    this.db.catch(() => undefined);
    const self = this as unknown as Record<string, (...args: unknown[]) => Promise<unknown>>;
    for (const name of [...READS, ...WRITES]) {
      const call = self[name];
      self[name] = async (...args) => {
        this.log.push(name);
        if (answersEarly && !this.isOpen && (READS as readonly string[]).includes(name)) {
          return name === 'get' || name === 'getMeta' ? undefined : [];
        }
        await this.db;
        return call(...args);
      };
    }
    self.initialize = async (name) => {
      this.log.push(`initialize ${name}`);
      await this.db;
    };
  }

  opens = () => this.log.filter((name) => name.startsWith('initialize'));
}

const later = new HLC('server');
const record = (value: unknown) => ({ value, timestamp: later.now() });
const orRecord = (value: string): ORMapRecord<string> => {
  const timestamp = later.now();
  return { value, timestamp, tag: HLC.toString(timestamp) };
};

const clients: TopGunClient[] = [];
function start(storage: IStorageAdapter) {
  const wire = new Wire();
  Wire.next = wire;
  const client = new TopGunClient({
    serverUrl: 'ws://wire',
    nodeId: `device-${clients.length}`,
    storage,
  });
  clients.push(client);
  return { client, wire };
}

/** Whether a promise has ended, and how. */
function outcome(promise: Promise<unknown>) {
  const seen = { value: 'pending' as unknown };
  promise.then(
    (value) => (seen.value = ['resolved', value]),
    (err) => (seen.value = ['rejected', err]),
  );
  return seen;
}

const unhandled: unknown[] = [];
const onUnhandled = (reason: unknown) => unhandled.push(reason);
let errors: jest.SpyInstance;

beforeAll(() => process.on('unhandledRejection', onUnhandled));
afterAll(() => {
  process.off('unhandledRejection', onUnhandled);
});
beforeEach(() => {
  unhandled.length = 0;
  errors = jest.spyOn(logger, 'error').mockImplementation(() => undefined as never);
});
afterEach(async () => {
  for (const client of clients) await client.close();
  jest.useRealTimers();
  jest.restoreAllMocks();
  await settle();
  expect(unhandled).toEqual([]);
});

/** A disk an earlier session left one unsent op and its device credential on. */
function usedDisk(): Disk {
  const disk = new Disk();
  const stored = record('a');
  disk.kv.set(`${MAP}:k`, stored);
  disk.meta.set('deviceToken', 'stored');
  disk.rows.set(1, {
    id: 1,
    mapName: MAP,
    opType: 'PUT',
    key: 'k',
    record: stored,
    timestamp: stored.timestamp,
    synced: 0,
  });
  disk.nextId = 2;
  return disk;
}

describe('building the client opens the storage', () => {
  it('first of all calls and once; the stored op and the credential are read when it is open', async () => {
    const storage = new OpeningStorage(usedDisk(), true);
    const { client, wire } = start(storage);
    expect(storage.log[0]).toBe('initialize topgun_offline_db');
    client.getMap(MAP);
    wire.admit();
    setTimeout(() => storage.open(), 50);
    await new Promise((resolve) => setTimeout(resolve, 60));
    await settle();

    expect(storage.opens()).toEqual(['initialize topgun_offline_db']);
    expect(wire.ops().map((op) => op.key)).toEqual(['k']);
    expect(wire.of('DEVICE_HELLO')).toEqual([{ type: 'DEVICE_HELLO', deviceToken: 'stored' }]);
  });

  const key = webcrypto.subtle.importKey('raw', new Uint8Array(32).fill(7), 'AES-GCM', false, [
    'encrypt',
    'decrypt',
  ]) as Promise<CryptoKey>;

  it.each(['plain', 'encrypted'])(
    'start() waits for that open and calls nothing, %s',
    async (kind) => {
      const inner = new OpeningStorage(new Disk());
      let ready!: () => void;
      const isReady = new Promise<void>((resolve) => (ready = resolve));
      const waitForReady = jest.fn(() => isReady);
      inner.waitForReady = waitForReady;
      const { client } = start(
        kind === 'plain' ? inner : new EncryptedStorageAdapter(inner, await key),
      );
      const early = [outcome(client.start()), outcome(client.start())];
      await settle();
      inner.open();
      await settle();
      expect(early.map((call) => call.value)).toEqual(['pending', 'pending']);

      ready();
      await settle();
      const calls = [...inner.log];
      const late = outcome(client.start());
      await settle();
      expect([...early, late].map((call) => call.value)).toEqual(
        Array(3).fill(['resolved', undefined]),
      );
      expect(inner.log).toEqual(calls);
      expect(inner.opens()).toHaveLength(1);
      expect(waitForReady).toHaveBeenCalledTimes(1);
    },
  );

  it('an open that does not end is one ERROR, however many maps wait', async () => {
    jest.useFakeTimers();
    const storage = new OpeningStorage(new Disk());
    const { client, wire } = start(storage);
    for (const name of ['a', 'b']) client.getMap(name);
    for (const name of ['c', 'd']) client.getORMap(name);
    wire.admit();
    await jest.advanceTimersByTimeAsync(29_999);
    expect(errors).toHaveBeenCalledTimes(0);
    await jest.advanceTimersByTimeAsync(600_000);
    expect(errors).toHaveBeenCalledTimes(1);
    // The sync of an OR-Map starts only with the stored ops known (TG-MRK-002).
    expect(wire.of('SYNC_INIT').map((frame) => frame.mapName)).toEqual(['a', 'b']);
    expect(wire.inits()).toEqual([]);

    // Once it is open, each OR-Map whose load does not end counts from there.
    const held = storage.hold((call) => call.key.endsWith(':tombstones'));
    storage.open();
    await settle();
    await jest.advanceTimersByTimeAsync(29_999);
    expect(errors).toHaveBeenCalledTimes(1);
    await jest.advanceTimersByTimeAsync(1);
    expect(errors.mock.calls.slice(1).map(([{ mapName }]) => mapName)).toEqual(['c', 'd']);
    held.open();
    await settle();
    expect(wire.inits().sort()).toEqual(['c', 'd']);
  });
});

describe('the storage does not open', () => {
  const boom = new Error('no storage');

  it('an initialize that throws at once is a failed open', async () => {
    const storage = new OpeningStorage(new Disk());
    storage.initialize = () => {
      storage.fail(boom);
      throw boom;
    };
    const { client } = start(storage);
    const map = client.getMap<string, string>(MAP);
    map.set('k', 'a');
    expect(await client.confirmWrite(MAP, 'k')).toBe('failed');
    expect(map.get('k')).toBe('a');
    await expect(client.start()).rejects.toBe(boom);
    expect(errors).toHaveBeenCalledTimes(1);
  });

  it('a commit made later rejects with the error of the open', async () => {
    const storage = new OpeningStorage(new Disk());
    const { client } = start(storage);
    storage.fail(boom);
    await settle();
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine is private to the client
    const engine = (client as any).syncEngine;
    const { timestamp } = record('a');
    const put = { type: 'put', store: 'kv', key: 'k', value: 1 };
    await expect(engine.recordOperation(MAP, 'PUT', 'k', { timestamp })).rejects.toBe(boom);
    await expect(engine.recordOperation(MAP, 'PUT', 'k', { timestamp }, [put])).rejects.toBe(boom);
  });

  it('a client built without a storage works as after a failed open, and says what is missing', async () => {
    const { client } = start(undefined as unknown as IStorageAdapter);
    const map = client.getMap<string, string>(MAP);
    const set = client.getORMap<string, string>('set');
    let shown: string[] = [];
    client.query(MAP, {}).subscribe((rows) => (shown = rows.map((row) => row._key)));
    map.set('k', 'a');
    set.add('k', 'a');
    expect(await client.confirmWrite(MAP, 'k')).toBe('failed');
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect([map.get('k'), set.get('k'), shown]).toEqual(['a', ['a'], ['k']]);
    await expect(client.start()).rejects.toThrow('`storage`');
    expect(errors).toHaveBeenCalledTimes(1);
    expect(errors.mock.calls[0][0].err.message).toContain('`storage`');
  });

  /** Everything a server sends one client: a walk, a batch of events, a full resync, rows. */
  async function online(failFirst: boolean) {
    const storage = new OpeningStorage(new Disk());
    const { client, wire } = start(storage);
    const lww = client.getMap<string, string>('lww');
    const or = client.getORMap<string, string>('or');
    const model = new ServerModel();
    for (const key of ['x', 'y']) model.map('or').apply(key, orRecord(key));
    model.epoch = 7;
    wire.onSend = (frame: Frame) => {
      if (frame.type === 'ORMAP_SYNC_INIT') queueMicrotask(() => wire.say(model.init(frame, true)));
      if (frame.type !== 'ORMAP_MERKLE_REQ_BUCKET') return;
      const answer = model.walk(frame);
      if (answer) queueMicrotask(() => wire.say(answer));
    };
    const leaf = () =>
      wire.say({
        type: 'SYNC_RESP_LEAF',
        payload: {
          mapName: 'lww',
          path: '000',
          records: ['1', '2', '3'].map((key) => ({ key, record: record(key) })),
        },
      });
    if (failFirst) {
      storage.fail(boom);
      await settle();
    }
    wire.admit();
    await settle();
    leaf();
    await settle();
    if (!failFirst) storage.fail(boom);
    await new Promise((resolve) => setTimeout(resolve, 20));
    await settle(20);
    return { client, wire, lww, or };
  }

  it.each([
    ['before it connects', true],
    ['after a leaf arrived', false],
  ])('connected, the open fails %s: all is shown, nothing is confirmed', async (_name, first) => {
    const { client, wire, lww, or } = await online(first);
    // The failed open ends the wait for the stored ops, so the OR-Map is synced.
    expect(wire.inits()).toEqual(['or']);
    expect([...lww.entries()].map(([key]) => key).sort()).toEqual(['1', '2', '3']);
    expect(or.get('x')).toEqual(['x']);
    expect(or.get('y')).toEqual(['y']);

    const [put, added, last] = [record('e'), orRecord('z'), record('f')];
    wire.say({
      type: 'SERVER_BATCH_EVENT',
      payload: {
        events: [
          { mapName: 'lww', eventType: 'PUT', key: '4', record: put, epoch: 8 },
          { mapName: 'or', eventType: 'OR_ADD', key: 'z', orRecord: added, epoch: 8 },
          { mapName: 'lww', eventType: 'PUT', key: '5', record: last, epoch: 8 },
        ],
      },
    });
    await settle(20);
    expect([lww.get('4'), lww.get('5'), or.get('z')]).toEqual(['e', 'f', ['z']]);

    const rows: unknown[] = [];
    client.query('lww', {}).subscribe((list) => rows.splice(0, rows.length, ...list));
    await settle();
    const { queryId } = wire.of('QUERY_SUB')[0].payload;
    const results = [{ key: 'q', value: { n: 1 } }];
    wire.say({ type: 'QUERY_RESP', payload: { queryId, results } });
    await settle();
    expect(rows).toEqual([{ _key: 'q', n: 1 }]);

    lww.set('own', 'w');
    or.add('own', 'w');
    expect(await client.confirmWrite('lww', 'own')).toBe('failed');
    await settle(20);
    expect(wire.ops()).toEqual([]);
    expect(wire.of('CLIENT_APPLY_ACK')).toEqual([]);
    expect(errors).toHaveBeenCalledTimes(1);
  });
});

describe('a storage call that fails for a reason of its own', () => {
  const full = new Error('no room');

  /** A live query beside a map whose commits the storage refuses. */
  function refusing(storage: OpeningStorage) {
    storage.commitWrite = () => Promise.reject(full);
    const { client } = start(storage);
    let shown: string[] = [];
    client.query(MAP, {}).subscribe((rows) => (shown = rows.map((row) => row._key)));
    return { client, map: client.getMap<string, string>(MAP), shown: () => shown };
  }

  it.each([
    ['while the storage opens', false],
    ['on an open storage', true],
  ])('a commit %s: the row leaves the query, and it is an ERROR', async (_name, isOpen) => {
    const storage = new OpeningStorage(new Disk());
    const { client, map, shown } = refusing(storage);
    if (isOpen) storage.open();
    await settle();
    map.set('k', 'a');
    await new Promise((resolve) => setTimeout(resolve, 20));
    expect(await client.confirmWrite(MAP, 'k')).toBe('failed');
    storage.open();
    await settle();
    expect(map.get('k')).toBe('a');
    expect(shown()).toEqual([]);
    expect(errors.mock.calls.map(([, message]) => message)).toEqual(['Failed to commit PUT op']);
  });

  it('the read of the stored ops: one ERROR, and new writes are sent', async () => {
    const storage = new OpeningStorage(new Disk());
    const getPendingOps = jest.fn(() => Promise.reject(full));
    storage.getPendingOps = getPendingOps;
    const { client, wire } = start(storage);
    storage.open();
    client.getMap(MAP).set('k', 'a');
    wire.admit();
    await settle();
    expect(getPendingOps).toHaveBeenCalledTimes(1);
    expect(errors).toHaveBeenCalledTimes(1);
    expect(wire.ops().map((op) => op.key)).toEqual(['k']);
  });

  it('a write the storage does not answer: confirmWrite ends at its timeout', async () => {
    jest.useFakeTimers();
    const { client } = start(new OpeningStorage(new Disk()));
    client.getMap(MAP).set('k', 'a');
    const confirmed = outcome(client.confirmWrite(MAP, 'k', 1_000));
    await jest.advanceTimersByTimeAsync(999);
    expect(confirmed.value).toBe('pending');
    await jest.advanceTimersByTimeAsync(1);
    expect(confirmed.value).toEqual(['resolved', 'timeout']);
  });

  it('a slow storage and then a silent server share the one timeout of confirmWrite', async () => {
    jest.useFakeTimers();
    const storage = new OpeningStorage(new Disk());
    const { client, wire } = start(storage);
    wire.admit();
    client.getMap(MAP).set('k', 'a');
    const confirmed = outcome(client.confirmWrite(MAP, 'k', 1_000));
    await jest.advanceTimersByTimeAsync(600);
    storage.open();
    await settle();
    await jest.advanceTimersByTimeAsync(350);
    expect(wire.ops()).toHaveLength(1);
    expect(confirmed.value).toBe('pending');
    await jest.advanceTimersByTimeAsync(100);
    expect(confirmed.value).toEqual(['resolved', 'timeout']);
  });
});

describe('a storage that opens slowly does not hold back the login', () => {
  beforeEach(() => {
    jest.useFakeTimers();
  });

  const pass = async (ms: number) => {
    await jest.advanceTimersByTimeAsync(ms);
    await settle();
  };

  describe.each([
    ['AUTH', 'jwt'],
    ['DEVICE_HELLO', undefined],
  ])('%s', (type, token) => {
    function connecting() {
      const storage = new OpeningStorage(usedDisk());
      const { client, wire } = start(storage);
      if (token) client.setAuthToken(token);
      wire.openSocket();
      return { storage, client, wire };
    }
    const frame = (deviceToken?: string) => ({
      type,
      ...(token && { token }),
      ...(deviceToken && { deviceToken }),
    });

    it('goes without the credential 2 s after the client was built', async () => {
      const { storage, wire } = connecting();
      await pass(1_999);
      expect(wire.of(type)).toEqual([]);
      await pass(1);
      expect(wire.of(type)).toEqual([frame()]);
      storage.open();
      await pass(10_000);
      expect(wire.of(type)).toHaveLength(1);
    });

    it('goes with it as soon as it is read', async () => {
      const { storage, wire } = connecting();
      await pass(1_000);
      expect(wire.of(type)).toEqual([]);
      storage.open();
      await settle();
      expect(wire.of(type)).toEqual([frame('stored')]);
      await pass(10_000);
      expect(wire.of(type)).toHaveLength(1);
    });

    it('a later connection does not wait again', async () => {
      const { wire } = connecting();
      await pass(5_000);
      wire.lose();
      wire.openSocket();
      await settle();
      expect(wire.of(type)).toEqual([frame(), frame()]);
    });

    it('nothing of the wait is sent on the connection that replaced it', async () => {
      const { wire } = connecting();
      await pass(1_000);
      wire.lose();
      wire.openSocket();
      await pass(5_000);
      expect(wire.of(type)).toEqual([frame()]);
    });
  });

  it('a token set during the wait: its AUTH goes, no hello', async () => {
    const { client, wire } = start(new OpeningStorage(new Disk()));
    wire.openSocket();
    await pass(300);
    client.setAuthToken('jwt');
    await pass(5_000);
    expect(wire.of('AUTH')).toEqual([{ type: 'AUTH', token: 'jwt' }]);
    expect(wire.of('DEVICE_HELLO')).toEqual([]);
  });

  it('a credential read late does not replace the one the server issued', async () => {
    const storage = new OpeningStorage(usedDisk());
    storage.disk.meta.set('deviceId', 'old');
    // The read takes the old value and answers late, so it does not see the new one.
    const read = storage.hold((call) => call.op === 'getMeta' && call.key === 'deviceToken');
    const { wire } = start(storage);
    storage.open();
    wire.openSocket();
    await pass(2_000);
    wire.say({ type: 'DEVICE_ACK', deviceId: 'new', deviceToken: 'issued' });
    await settle();
    read.open();
    await pass(10);
    wire.lose();
    wire.openSocket();
    await settle();
    expect(wire.of('DEVICE_HELLO')).toEqual([
      { type: 'DEVICE_HELLO' },
      { type: 'DEVICE_HELLO', deviceToken: 'issued' },
    ]);
    expect(storage.disk.meta.get('deviceToken')).toBe('issued');
  });

  it('nor does a device id read late', async () => {
    const storage = new OpeningStorage(usedDisk());
    storage.disk.meta.set('deviceId', 'old');
    const read = storage.hold((call) => call.op === 'getMeta' && call.key === 'deviceId');
    const { client, wire } = start(storage);
    storage.open();
    wire.openSocket();
    await pass(2_000);
    wire.say({ type: 'DEVICE_ACK', deviceId: 'new', deviceToken: 'issued' });
    await settle();
    read.open();
    await pass(10);
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the id is on no frame of the client
    expect((client as any).syncEngine.deviceId).toBe('new');
  });

  it('read in time, it leaves no timer', async () => {
    const storage = new OpeningStorage(usedDisk());
    start(storage);
    storage.open();
    await settle();
    expect(jest.getTimerCount()).toBe(0);
  });
});
