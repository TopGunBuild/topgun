/**
 * Two engines (two tabs) over one IndexedDB database: an acknowledgement in one
 * deletes the rows it names and leaves every other row, the other tab's unsent
 * writes included.
 *
 * Each engine has its own adapter instance on the same database, and a mock
 * provider whose acks the test delivers; an "offline" engine's provider never
 * connects.
 */
import { webcrypto } from 'node:crypto';
import { serialize, deserialize } from '@topgunbuild/core';
import {
  EncryptedStorageAdapter,
  IStorageAdapter,
  OpLogEntry,
  SyncEngine,
  SyncEngineConfig,
} from '@topgunbuild/client';
import { IDBAdapter } from '../IDBAdapter';
import { logger } from '../../../client/src/utils/logger';

type Transport = 'websocket' | 'http' | 'none';

const realSetTimeout = setTimeout;
const pause = (ms: number) => new Promise((resolve) => realSetTimeout(resolve, ms));

async function until(condition: () => boolean | Promise<boolean>): Promise<void> {
  for (let i = 0; i < 500; i++) {
    if (await condition()) return;
    await pause(2);
  }
  throw new Error('condition not met in 1 s');
}

function providerMock(transport: Transport, online: boolean) {
  const handlers = new Map<string, Set<(...args: unknown[]) => void>>();
  const emit = (event: string, ...args: unknown[]) =>
    handlers.get(event)?.forEach((handler) => handler(...args));
  const sent: string[] = [];
  /** Every OP_BATCH frame as decoded, floors frames included. */
  const frames: Array<{ payload: OpBatchPayload }> = [];
  const deliver = (message: unknown) =>
    emit('message', 'mock-node', new Uint8Array(serialize(message)).buffer);
  const provider = {
    connect: async () => {
      if (!online) return;
      setTimeout(() => {
        emit('connected', 'mock-node');
        deliver({ type: 'AUTH_ACK' });
      }, 0);
    },
    getConnection: () => undefined,
    getAnyConnection: () => undefined,
    isConnected: () => online,
    getConnectedNodes: () => (online ? ['mock-node'] : []),
    on: (event: string, handler: (...args: unknown[]) => void) => {
      if (!handlers.has(event)) handlers.set(event, new Set());
      handlers.get(event)!.add(handler);
    },
    off: () => undefined,
    send: (data: Uint8Array) => {
      const message = deserialize(data) as {
        type?: string;
        payload: { ops: Array<{ id: string }> };
      };
      if (message?.type === 'OP_BATCH') {
        sent.push(...message.payload.ops.map((op) => op.id));
        frames.push(message as { payload: OpBatchPayload });
      }
    },
    forceReconnect: () => undefined,
    close: async () => undefined,
    transport: transport === 'none' ? undefined : transport,
  };
  const ack = (lastId: number) =>
    deliver({
      type: 'OP_ACK',
      payload: {
        lastId: String(lastId),
        ...(transport === 'websocket' ? { achievedLevel: 'APPLIED' } : {}),
      },
    });
  const refuse = (opId: number) =>
    deliver({
      type: 'OP_REJECTED',
      payload: { opId: String(opId), reason: 'refused', code: 4003, permanent: true },
    });
  return { provider, sent, frames, ack, refuse };
}

interface OpBatchPayload {
  ops: Array<{ id: string; opOrigin?: string }>;
  opOriginFloors?: Record<string, number>;
}
type Frames = Array<{ payload: OpBatchPayload }>;
/** The origin each sent op carried, by op id. */
const originsSent = (frames: Frames) =>
  new Map(frames.flatMap((f) => f.payload.ops.map((op) => [op.id, op.opOrigin] as const)));
/** Every origin any floors frame named, with the floors reported for it. */
const floorsReported = (frames: Frames) => {
  const out = new Map<string, number[]>();
  for (const f of frames) {
    if (f.payload.ops.length > 0) continue;
    for (const [origin, floor] of Object.entries(f.payload.opOriginFloors ?? {})) {
      out.set(origin, [...(out.get(origin) ?? []), floor]);
    }
  }
  return out;
};

/** A custom adapter written before `deleteOps`: a plain class without the method. */
class WithoutDeleteOps {
  constructor(private inner: IDBAdapter) {}
  initialize = (name: string) => this.inner.initialize(name);
  close = () => this.inner.close();
  get = (key: string) => this.inner.get(key);
  put = (key: string, value: unknown) => this.inner.put(key, value);
  remove = (key: string) => this.inner.remove(key);
  getMeta = (key: string) => this.inner.getMeta(key);
  setMeta = (key: string, value: unknown) => this.inner.setMeta(key, value);
  batchPut = (entries: Map<string, unknown>) => this.inner.batchPut(entries);
  appendOpLog = (entry: unknown) => this.inner.appendOpLog(entry);
  getPendingOps = () => this.inner.getPendingOps();
  markOpsSynced = (lastId: number) => this.inner.markOpsSynced(lastId);
  deleteOp = (id: number) => this.inner.deleteOp(id);
  commitWrite: IDBAdapter['commitWrite'] = (mutations, op) => this.inner.commitWrite(mutations, op);
  getAllKeys = () => this.inner.getAllKeys();
  getAllMetaKeys = () => this.inner.getAllMetaKeys();
}

type Wrap = (inner: IDBAdapter) => Promise<IStorageAdapter>;
const plain: Wrap = async (inner) => inner;
const encrypted: Wrap = async (inner) =>
  new EncryptedStorageAdapter(
    inner,
    (await webcrypto.subtle.importKey('raw', new Uint8Array(32).fill(7), 'AES-GCM', false, [
      'encrypt',
      'decrypt',
    ])) as CryptoKey,
  );

let dbCounter = 0;
let dbName: string;
let engines: SyncEngine[];
let inners: IDBAdapter[];

beforeEach(() => {
  dbName = `two_engines_${Date.now()}_${dbCounter++}`;
  engines = [];
  inners = [];
});

afterEach(async () => {
  for (const engine of engines) engine.close();
  await pause(10);
  for (const inner of inners) await inner.close();
});

async function openTab(options: { transport?: Transport; online?: boolean; wrap?: Wrap } = {}) {
  const { transport = 'websocket', online = true, wrap = plain } = options;
  const inner = new IDBAdapter();
  inners.push(inner);
  const storage = await wrap(inner);
  await storage.initialize(dbName);
  await inner.waitForReady();
  // The held OR-Map backfill is not what is tested here.
  await storage.setMeta('__sys__:ormapBackfillDone', true);
  const mock = providerMock(transport, online);
  const engine = new SyncEngine({
    nodeId: `tab-${engines.length}`,
    connectionProvider: mock.provider as unknown as SyncEngineConfig['connectionProvider'],
    storageAdapter: storage,
    heartbeat: { enabled: false },
  });
  engines.push(engine);
  // Past the op-log load: an engine that is still loading drops an op written meanwhile.
  await pause(40);
  const write = async (key: string): Promise<number> => {
    const timestamp = { millis: 2000, counter: 0, nodeId: 'tab' };
    const record = { value: { key }, timestamp };
    return Number(
      await engine.recordOperation('users', 'PUT', key, { record, timestamp }, [
        { store: 'kv', type: 'put', key: `users:${key}`, value: record },
      ]),
    );
  };
  return { engine, mock, write, inner, storage };
}

const rawRows = async (inner: IDBAdapter) =>
  (await (
    inner as unknown as { db: { getAllKeys(store: string): Promise<number[]> } }
  ).db.getAllKeys('op_log')) as number[];
const storedIds = () => rawRows(inners[0]);
const rowsBecome = async (expected: number[]) => {
  await until(async () => (await storedIds()).join() === expected.join()).catch(() => undefined);
  await pause(10);
  expect(await storedIds()).toEqual(expected);
};

describe.each([
  ['IDBAdapter', plain],
  ['EncryptedStorageAdapter(IDBAdapter)', encrypted],
] as Array<[string, Wrap]>)('two tabs over %s', (_name, wrap) => {
  it.each(['websocket', 'http', 'none'] as Transport[])(
    "an ack in one tab leaves the rows of another tab's unsent writes (%s)",
    async (transport) => {
      const a = await openTab({ transport, wrap });
      const b = await openTab({ transport, wrap, online: false });
      expect(await b.write('b1')).toBe(1);
      expect(await a.write('a2')).toBe(2);
      expect(await b.write('b3')).toBe(3);
      expect(await a.write('a4')).toBe(4);
      a.mock.ack(2);
      a.mock.ack(4);
      await rowsBecome([1, 3]);
      b.engine.close();

      const c = await openTab({ transport, wrap });
      await until(() => c.mock.sent.length > 0);
      expect(c.mock.sent).toEqual(['1', '3']);
    },
  );

  it.each(['websocket', 'http', 'none'] as Transport[])(
    'acks in two tabs, interleaved, leave no row and lose none (%s)',
    async (transport) => {
      const tabs = [await openTab({ transport, wrap }), await openTab({ transport, wrap })];
      for (let id = 1; id <= 20; id++) expect(await tabs[id % 2].write(`k${id}`)).toBe(id);

      // A fixed shuffle: 7 is a generator of every residue mod 20.
      const order = Array.from({ length: 20 }, (_, i) => ((i * 7) % 20) + 1);
      const left = new Set(order);
      for (const id of order) {
        tabs[id % 2].mock.ack(id);
        left.delete(id);
        await rowsBecome([...left].sort((x, y) => x - y));
      }
      expect(await storedIds()).toEqual([]);
    },
  );

  it("two tabs: each tab's ops carry its own origin, a row of the other tab is sent with the other tab's origin, and each tab reports only its own origins", async () => {
    const a = await openTab({ wrap });
    expect(await a.write('a1')).toBe(1);
    const b = await openTab({ wrap });
    await until(() => b.mock.sent.includes('1'));
    expect(await b.write('b2')).toBe(2);
    const oA = originsSent(a.mock.frames).get('1');
    const oB = originsSent(b.mock.frames).get('2');
    expect(oA).toMatch(/^[0-9a-f]{32}$/);
    expect(oB).toMatch(/^[0-9a-f]{32}$/);
    expect(oB).not.toBe(oA);
    // Tab B sends tab A's row under A's origin.
    expect(originsSent(b.mock.frames).get('1')).toBe(oA);

    b.mock.ack(1);
    b.mock.ack(2);
    a.mock.ack(1);
    await rowsBecome([]);
    await until(
      () => floorsReported(a.mock.frames).size > 0 && floorsReported(b.mock.frames).has(oB!),
    );
    await pause(1_100);
    expect([...floorsReported(a.mock.frames).keys()]).toEqual([oA]);
    expect([...floorsReported(b.mock.frames).keys()]).toEqual([oB]);
    expect(Math.max(...floorsReported(b.mock.frames).get(oB!)!)).toBe(3);
  });

  it('a refused op both tabs hold is below neither tab floor', async () => {
    const a = await openTab({ wrap });
    await a.write('a1'); // 1, refused
    const b = await openTab({ wrap });
    await until(() => b.mock.sent.includes('1'));
    await b.write('b2'); // 2
    await a.write('a3'); // 3
    const oA = originsSent(a.mock.frames).get('1')!;
    a.mock.refuse(1);
    b.mock.refuse(1);
    b.mock.ack(2);
    a.mock.ack(3);
    await rowsBecome([]);
    await pause(1_100);
    for (const tab of [a, b]) {
      for (const floor of floorsReported(tab.mock.frames).get(oA) ?? []) {
        expect(floor).toBeLessThanOrEqual(1);
      }
    }
    expect(floorsReported(a.mock.frames).get(oA)?.length).toBeGreaterThan(0);
    expect(floorsReported(b.mock.frames).has(oA)).toBe(false);
  });
});

describe('two tabs over one database', () => {
  it("an adapter without deleteOps leaves the rows of another tab's unsent writes", async () => {
    const wrap: Wrap = async (inner) => new WithoutDeleteOps(inner) as unknown as IStorageAdapter;
    const a = await openTab({ wrap });
    const b = await openTab({ wrap, online: false });
    await b.write('b1');
    await a.write('a2');
    await b.write('b3');
    await a.write('a4');
    a.mock.ack(2);
    a.mock.ack(4);
    await rowsBecome([1, 3]);
    b.engine.close();
    const c = await openTab({ wrap });
    await until(() => c.mock.sent.length > 0);
    expect(c.mock.sent).toEqual(['1', '3']);
  });

  it('an op both tabs loaded is sent by both and its row goes with the first ack', async () => {
    const writer = await openTab({ online: false });
    await writer.write('k1');
    writer.engine.close();

    const a = await openTab();
    const b = await openTab();
    await until(() => a.mock.sent.length > 0 && b.mock.sent.length > 0);
    expect([a.mock.sent, b.mock.sent]).toEqual([['1'], ['1']]);

    a.mock.ack(1);
    await rowsBecome([]);
    const errors = jest.spyOn(logger, 'error');
    b.mock.ack(1);
    await rowsBecome([]);
    const queue = b.engine as unknown as { retiring: Set<string>; retireTimer: unknown };
    await until(() => queue.retiring.size === 0);
    expect(queue.retireTimer).toBeNull();
    expect(errors).not.toHaveBeenCalled();
    errors.mockRestore();
    expect(b.engine.getPendingOpsCount()).toBe(0);
  });

  it('a tab that closes before its ack leaves its rows to the next one', async () => {
    const a = await openTab();
    const b = await openTab();
    await b.write('b1');
    await a.write('a2');
    expect(b.mock.sent).toEqual(['1']);
    b.engine.close();
    a.mock.ack(2);
    await rowsBecome([1]);

    const c = await openTab();
    await until(() => c.mock.sent.length > 0);
    expect(c.mock.sent).toEqual(['1']);
  });

  it('rows acked out of order are not sent again after a restart', async () => {
    const a = await openTab();
    for (const key of ['k1', 'k2', 'k3']) await a.write(key);
    expect(a.mock.sent).toEqual(['1', '2', '3']);
    a.mock.ack(3);
    a.mock.ack(2);
    await rowsBecome([1]);
    a.engine.close();

    const c = await openTab();
    await until(() => c.mock.sent.length > 0);
    expect(c.mock.sent).toEqual(['1']);
  });

  it('rows marked synced by 2.0.0 are reclaimed at the load', async () => {
    const inner = new IDBAdapter();
    inners.push(inner);
    await inner.initialize(dbName);
    await inner.waitForReady();
    const db = (inner as unknown as { db: { add(store: string, row: object): Promise<number> } })
      .db;
    const row = { mapName: 'users', opType: 'PUT', key: 'k' };
    await db.add('op_log', { ...row, synced: 1 });
    await db.add('op_log', { ...row, synced: 0 });
    await db.add('op_log', { ...row, synced: 1 });
    await db.add('op_log', row);

    const pending: OpLogEntry[] = await inner.getPendingOps();
    expect(pending.map((op) => op.id)).toEqual([2]);
    await rowsBecome([2, 4]);
  });
});
