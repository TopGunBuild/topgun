/**
 * Op origins over the engine (TG-SYNC-004 (e)): every op row carries the origin
 * of the engine that wrote it, a resend reads it from the row, and the engine
 * reports, per origin it minted, a floor below which every op of that origin was
 * accepted on an ack it received and had its row deleted.
 *
 * Rows are read from a fake store and frames from a fake provider, so what is
 * asserted is what is stored and what goes on the wire.
 */
import { serialize, deserialize } from '@topgunbuild/core';
import { SyncEngine, SyncEngineConfig, OpLogEntry } from '../SyncEngine';
import { IStorageAdapter } from '../IStorageAdapter';
import type { OutgoingOps } from '../sync/OutgoingOps';
import { logger } from '../utils/logger';

const HEX32 = /^[0-9a-f]{32}$/;
const NO_ORIGIN_WARNING =
  'crypto.getRandomValues is not available: operations are sent without an origin';
type Row = Record<string, unknown> & { id: number | string; opOrigin?: string };
// eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded frames are inspected field by field
type Frame = any;

function deferred() {
  let resolve!: () => void;
  let reject!: (err: Error) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/** An op log that issues ids from a counter, with hooks into every step. */
class RowStore {
  rows = new Map<number | string, Row>();
  nextId = 1;
  /** Overrides the id the next commit returns (out-of-contract adapters). */
  idOverride: (() => number | string) | undefined;
  /** Runs after a row is stored and before its commit returns; a rejection fails the commit. */
  afterStore: (id: number | string) => Promise<void> = async () => undefined;
  /** Runs before a delete takes effect. */
  beforeDelete: (ids: number[]) => Promise<void> = async () => undefined;
  /** Runs after the rows are read and before they are returned. */
  afterRead: () => Promise<void> = async () => undefined;

  initialize = async () => undefined;
  close = async () => undefined;
  get = async () => undefined;
  put = async () => undefined;
  remove = async () => undefined;
  getMeta = async (key: string) => (key === '__sys__:ormapBackfillDone' ? true : undefined);
  setMeta = async () => undefined;
  batchPut = async () => undefined;
  getAllKeys = async () => [];
  getAllMetaKeys = async () => [];

  async appendOpLog(entry: object): Promise<number | string> {
    const id = this.idOverride ? this.idOverride() : this.nextId++;
    // Stored as given: structured clone keeps every field.
    this.rows.set(id, { ...(entry as Row), id });
    await this.afterStore(id);
    return id;
  }
  commitWrite = (_mutations: unknown, op: object) => this.appendOpLog(op);

  async getPendingOps() {
    const read = [...this.rows.values()].map((row) => ({ ...row }));
    await this.afterRead();
    return read;
  }
  async deleteOp(id: number): Promise<void> {
    await this.beforeDelete([id]);
    this.rows.delete(id);
  }
  async deleteOps(ids: number[]): Promise<void> {
    await this.beforeDelete(ids);
    for (const id of ids) this.rows.delete(id);
  }

  row(id: number | string): Row {
    const row = this.rows.get(id);
    if (!row) throw new Error(`no row ${id}`);
    return row;
  }
  seed(id: number, fields: Record<string, unknown> = {}) {
    this.rows.set(id, {
      id,
      mapName: 'users',
      opType: 'PUT',
      key: `seed${id}`,
      record: { value: 1, timestamp: { millis: 1000, counter: 0, nodeId: 'old' } },
      timestamp: { millis: 1000, counter: 0, nodeId: 'old' },
      synced: false,
      ...fields,
    });
    this.nextId = Math.max(this.nextId, id + 1);
  }
}

type Path = 'ws' | 'http' | 'authOptional' | 'deviceAck' | 'token' | 'cluster';

/**
 * A provider whose sockets the test opens. Every frame it is handed is decoded
 * and kept; `open()` emits `connected` and runs the given path's admission.
 */
function providerMock(path: Path) {
  const handlers = new Map<string, Set<(...args: unknown[]) => void>>();
  const emit = (event: string, ...args: unknown[]) =>
    handlers.get(event)?.forEach((handler) => handler(...args));
  const sent: Frame[] = [];
  const deliver = (message: unknown) =>
    emit('message', 'mock-node', new Uint8Array(serialize(message)).buffer);
  let autoOpen = true;
  const open = () => {
    emit('connected', 'mock-node');
    if (path === 'ws' || path === 'cluster') deliver({ type: 'AUTH_ACK' });
    if (path === 'deviceAck') deliver({ type: 'DEVICE_ACK', deviceId: 'd1' });
    if (path === 'token') setTimeout(() => deliver({ type: 'AUTH_ACK' }), 0);
  };
  const provider: Record<string, unknown> = {
    connect: async () => {
      if (autoOpen) setTimeout(open, 0);
    },
    getConnection: () => undefined,
    getAnyConnection: () => undefined,
    isConnected: () => true,
    getConnectedNodes: () => ['mock-node'],
    on: (event: string, handler: (...args: unknown[]) => void) => {
      if (!handlers.has(event)) handlers.set(event, new Set());
      handlers.get(event)!.add(handler);
    },
    off: () => undefined,
    send: (data: Uint8Array) => {
      sent.push(deserialize(data));
    },
    forceReconnect: () => undefined,
    close: async () => undefined,
    transport: path === 'http' ? 'http' : 'websocket',
  };
  if (path === 'cluster') {
    provider.sendBatch = (
      entries: Array<{ key: string; message: unknown }>,
      onBatchSent: (ids: string[]) => void,
    ) => {
      // As a cluster sends it: the op objects, serialized per node frame.
      const frame = deserialize(
        serialize({ type: 'OP_BATCH', payload: { ops: entries.map((e) => e.message) } }),
      );
      sent.push(frame);
      onBatchSent(entries.map((e) => (e.message as { id: string }).id));
      return new Map(entries.map((e) => [e.key, true]));
    };
  }
  return {
    provider,
    sent,
    deliver,
    open,
    offline: () => {
      autoOpen = false;
    },
    disconnect: () => emit('disconnected', 'mock-node'),
  };
}

const opFrames = (sent: Frame[]) =>
  sent.filter((m) => m?.type === 'OP_BATCH' && m.payload.ops.length > 0);
const floorsFrames = (sent: Frame[]) =>
  sent.filter((m) => m?.type === 'OP_BATCH' && m.payload.ops.length === 0);
const sentOps = (sent: Frame[]): Row[] => opFrames(sent).flatMap((m) => m.payload.ops);
const applied = (lastId: string) => ({
  type: 'OP_ACK',
  payload: { lastId, achievedLevel: 'APPLIED' },
});
const refusal = (opId: string) => ({
  type: 'OP_REJECTED',
  payload: { opId, reason: 'refused', code: 4003, permanent: true },
});

describe('op origins over the engine', () => {
  const engines: SyncEngine[] = [];
  const realCrypto = globalThis.crypto;
  let logCalls: unknown[][] = [];
  const seenOrigins = new Set<string>();

  beforeEach(() => {
    jest.useFakeTimers();
    logCalls = [];
    seenOrigins.clear();
    for (const level of ['trace', 'debug', 'info', 'warn', 'error', 'fatal'] as const) {
      jest.spyOn(logger, level).mockImplementation(((...args: unknown[]) => {
        logCalls.push(args);
      }) as never);
    }
  });

  afterEach(() => {
    for (const engine of engines.splice(0)) engine.close();
    Object.defineProperty(globalThis, 'crypto', { value: realCrypto, configurable: true });
    // No log line carries an origin, in any argument, at any depth.
    const logged = JSON.stringify(logCalls);
    for (const origin of seenOrigins) expect(logged).not.toContain(origin);
    jest.restoreAllMocks();
    jest.clearAllTimers();
    jest.useRealTimers();
  });

  /** Remember every origin a store or a frame shows, for the log check. */
  const note = (...values: unknown[]) => {
    const text = JSON.stringify(values);
    for (const match of text.match(/[0-9a-f]{32}/g) ?? []) seenOrigins.add(match);
  };

  async function boot(
    store: RowStore,
    path: Path = 'ws',
    overrides: Partial<SyncEngineConfig> = {},
  ) {
    const mock = providerMock(path);
    const engine = new SyncEngine({
      nodeId: 'test-node',
      connectionProvider: mock.provider as unknown as SyncEngineConfig['connectionProvider'],
      storageAdapter: store as unknown as IStorageAdapter,
      heartbeat: { enabled: false },
      backpressure: { maxPendingOps: 100_000 },
      ...overrides,
    });
    if (path === 'token') engine.setAuthToken('token-1');
    engines.push(engine);
    await jest.advanceTimersByTimeAsync(1_000);
    return { engine, mock };
  }

  const settle = () => jest.advanceTimersByTimeAsync(0);
  /** The warnings that no origin source is available, from `logger.warn`. */
  const noOriginWarnings = () =>
    (logger.warn as unknown as jest.Mock).mock.calls.filter((args) =>
      args.includes(NO_ORIGIN_WARNING),
    );
  const ts = { millis: 2000, counter: 0, nodeId: 'test-node' };
  const put = (engine: SyncEngine, key = 'k') =>
    engine.recordOperation('users', 'PUT', key, {
      record: { value: { key }, timestamp: ts },
      timestamp: ts,
    });
  const opLog = (engine: SyncEngine) => (engine as unknown as { opLog: OpLogEntry[] }).opLog;
  /** Every floor any floors frame reported for `origin`. */
  const reported = (sent: Frame[], origin: string): number[] =>
    floorsFrames(sent)
      .map((m) => m.payload.opOriginFloors?.[origin])
      .filter((v: unknown): v is number => typeof v === 'number');
  const lastFloors = (sent: Frame[]) => {
    const frames = floorsFrames(sent);
    return frames.length > 0 ? frames[frames.length - 1].payload.opOriginFloors : undefined;
  };

  // ---------------------------------------------------------------------------
  describe('mint', () => {
    it('an origin is 32 lowercase hex from getRandomValues', async () => {
      const store = new RowStore();
      const { engine } = await boot(store);
      await put(engine);
      note(store.rows);
      expect(store.row(1).opOrigin).toMatch(HEX32);
    });

    it('two engines mint different origins', async () => {
      const store = new RowStore();
      const origins = new Set<unknown>();
      for (let n = 0; n < 1000; n++) {
        const mock = providerMock('ws');
        mock.offline();
        const engine = new SyncEngine({
          nodeId: `node-${n}`,
          connectionProvider: mock.provider as unknown as SyncEngineConfig['connectionProvider'],
          storageAdapter: store as unknown as IStorageAdapter,
          heartbeat: { enabled: false },
        });
        await put(engine, `k${n}`);
        origins.add(store.row(n + 1).opOrigin);
        engine.close();
      }
      note(store.rows);
      expect(origins.size).toBe(1000);
      for (const origin of origins) expect(origin).toMatch(HEX32);
    }, 120_000);

    it('without getRandomValues an engine has no origin and sends ops without one', async () => {
      Object.defineProperty(globalThis, 'crypto', { value: undefined, configurable: true });
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      await put(engine);
      expect(store.row(1)).not.toHaveProperty('opOrigin');
      await mock.deliver(applied('1'));
      await put(engine, 'k2');
      await mock.deliver(applied('2'));
      await jest.advanceTimersByTimeAsync(2_000);
      // Said once per engine, at warn level; the log check after each test sees no origin.
      expect(noOriginWarnings()).toHaveLength(1);
      expect(sentOps(mock.sent)).toHaveLength(2);
      expect(sentOps(mock.sent)[0]).not.toHaveProperty('opOrigin');
      expect(floorsFrames(mock.sent)).toEqual([]);
    });

    it('a getRandomValues that throws is treated as absent, at construction and at a rotation', async () => {
      const throwing = {
        getRandomValues: () => {
          throw new Error('no entropy');
        },
      };
      Object.defineProperty(globalThis, 'crypto', { value: throwing, configurable: true });
      const first = new RowStore();
      const { engine: e1 } = await boot(first);
      await put(e1);
      expect(first.row(1)).not.toHaveProperty('opOrigin');

      Object.defineProperty(globalThis, 'crypto', { value: realCrypto, configurable: true });
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      await put(engine, 'a'); // 1
      await put(engine, 'b'); // 2
      const o = store.row(1).opOrigin!;
      note(o);
      mock.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(1_500);
      Object.defineProperty(globalThis, 'crypto', { value: throwing, configurable: true });
      await mock.deliver(refusal('2'));
      await put(engine, 'c'); // 3
      expect(store.row(3)).not.toHaveProperty('opOrigin');
      await put(engine, 'd'); // 4
      // Once for the engine without a source from its start, once for this one.
      expect(noOriginWarnings()).toHaveLength(2);
      await jest.advanceTimersByTimeAsync(1_500);
      expect(lastFloors(mock.sent)).toEqual({ [o]: 2 });
    });
  });

  // ---------------------------------------------------------------------------
  describe('row and wire', () => {
    it.each(['ws', 'cluster', 'http'] as const)(
      'every op type carries the engine origin in its row and on the wire (%s)',
      async (path) => {
        const store = new RowStore();
        const { engine, mock } = await boot(store, path);
        await engine.recordOperation('users', 'PUT', 'a', {
          record: { value: 1, timestamp: ts },
          timestamp: ts,
        });
        await engine.recordOperation('users', 'REMOVE', 'b', {
          record: { value: null, timestamp: ts },
          timestamp: ts,
        });
        await engine.recordOperation('tags', 'OR_ADD', 'b', {
          orRecord: { value: 1, timestamp: ts, tag: 't1' },
          timestamp: ts,
        });
        await engine.recordOperation('tags', 'OR_REMOVE', 'b', { orTag: 't2', timestamp: ts });
        const rows = [1, 2, 3, 4].map((id) => store.row(id));
        note(rows);
        const origin = rows[0].opOrigin;
        expect(origin).toMatch(HEX32);
        for (const row of rows) expect(row.opOrigin).toBe(origin);
        const ops = sentOps(mock.sent);
        expect(ops.map((op) => op.opType)).toEqual(['PUT', 'REMOVE', 'OR_ADD', 'OR_REMOVE']);
        for (const op of ops) expect(op.opOrigin).toBe(origin);
      },
    );

    it('a reloaded row is sent under the origin it was written with', async () => {
      const store = new RowStore();
      const offline = providerMock('ws');
      offline.offline();
      const e1 = new SyncEngine({
        nodeId: 'tab-1',
        connectionProvider: offline.provider as unknown as SyncEngineConfig['connectionProvider'],
        storageAdapter: store as unknown as IStorageAdapter,
        heartbeat: { enabled: false },
      });
      await jest.advanceTimersByTimeAsync(10);
      await put(e1, 'old');
      e1.close();
      const first = store.row(1).opOrigin;

      const { engine, mock } = await boot(store);
      await put(engine, 'new');
      const second = store.row(2).opOrigin;
      note(first, second);
      expect(first).toMatch(HEX32);
      expect(second).toMatch(HEX32);
      expect(second).not.toBe(first);
      const ops = sentOps(mock.sent);
      expect(ops.find((op) => op.id === '1')?.opOrigin).toBe(first);
      expect(ops.find((op) => op.id === '2')?.opOrigin).toBe(second);
    });

    it('a row with no origin is sent without one', async () => {
      const store = new RowStore();
      store.seed(1);
      const { engine, mock } = await boot(store);
      await put(engine);
      note(store.rows);
      const ops = sentOps(mock.sent);
      expect(ops.find((op) => op.id === '1')).toBeDefined();
      expect(ops.find((op) => op.id === '1')).not.toHaveProperty('opOrigin');
      expect(store.row(1)).not.toHaveProperty('opOrigin');
      expect(ops.find((op) => op.id === '2')?.opOrigin).toMatch(HEX32);
    });
  });

  // ---------------------------------------------------------------------------
  describe('settled and floor', () => {
    it('the floor passes an id only after its ack and its delete', async () => {
      const store = new RowStore();
      const del = deferred();
      store.beforeDelete = () => del.promise;
      const { engine, mock } = await boot(store);
      await put(engine);
      const o = store.row(1).opOrigin!;
      note(o);
      await mock.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(reported(mock.sent, o).every((v) => v <= 1)).toBe(true);
      del.resolve();
      await jest.advanceTimersByTimeAsync(1_000);
      expect(lastFloors(mock.sent)).toEqual({ [o]: 2 });
    });

    it('a refused id pins its origin floor', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      await put(engine, 'a');
      await put(engine, 'b');
      const o = store.row(1).opOrigin!;
      note(o);
      await mock.deliver(refusal('1'));
      await mock.deliver(applied('2'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(store.rows.size).toBe(0);
      expect(reported(mock.sent, o).length).toBeGreaterThan(0);
      expect(Math.max(...reported(mock.sent, o))).toBe(1);
    });

    it('an evicted id pins its origin floor', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store, 'ws', {
        backpressure: { maxPendingOps: 2, strategy: 'drop-oldest' },
      });
      await put(engine, 'a'); // 1
      await put(engine, 'b'); // 2
      const o = store.row(1).opOrigin!;
      await put(engine, 'c'); // 3, evicts 1
      note(store.rows, o);
      await mock.deliver(applied('2'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(store.rows.has(1)).toBe(false);
      expect(Math.max(...reported(mock.sent, o))).toBe(1);
    });

    it('REPLACE leaves a pending op and its origin alone: the floor passes the id once its row is deleted', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      await engine.recordOperation('tags', 'OR_ADD', 'b', {
        orRecord: { value: 1, timestamp: ts, tag: 't1' },
        timestamp: ts,
      }); // 1
      await put(engine, 'x'); // 2
      const o = store.row(1).opOrigin!;
      note(o);
      await (
        engine as unknown as { replaceOrMapFromSnapshot: (m: string) => Promise<void> }
      ).replaceOrMapFromSnapshot('tags');
      expect(store.rows.has(1)).toBe(true);
      await mock.deliver(applied('2'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(Math.max(...reported(mock.sent, o))).toBe(1);
      await mock.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(store.rows.has(1)).toBe(false);
      expect(Math.max(...reported(mock.sent, o))).toBe(3);
      await put(engine, 'y');
      expect(store.row(3).opOrigin).toBe(o);
    });

    it('a delete resolved for an id this engine did not see accepted settles nothing', async () => {
      const store = new RowStore();
      const { engine: a, mock: ma } = await boot(store);
      await put(a, 'a'); // 1, written by tab A, not acknowledged to it
      const oA = store.row(1).opOrigin!;
      note(oA);
      // Tab B loads row 1, sends it under A's origin, and its ack deletes the row.
      const { mock: mb } = await boot(store);
      expect(sentOps(mb.sent).find((op) => op.id === '1')?.opOrigin).toBe(oA);
      await mb.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(store.rows.has(1)).toBe(false);
      expect(reported(ma.sent, oA).every((v) => v <= 1)).toBe(true);
      expect(reported(mb.sent, oA)).toEqual([]);
      // Only A's own ack and delete settle it for A.
      await ma.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(lastFloors(ma.sent)).toEqual({ [oA]: 2 });
    });

    it('the floor is bounded while a commit of that origin is unreturned', async () => {
      const store = new RowStore();
      store.nextId = 5;
      const slow = deferred();
      store.afterStore = (id) => (id === 5 ? slow.promise : Promise.resolve());
      const { engine, mock } = await boot(store);
      const five = put(engine, 'slow');
      await put(engine, 'fast'); // 6
      const o = store.row(6).opOrigin!;
      note(o);
      await mock.deliver(applied('6'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(reported(mock.sent, o).every((v) => v <= 5)).toBe(true);
      slow.resolve();
      await five;
    });

    it('an engine that always has a commit in flight still raises its floor', async () => {
      const store = new RowStore();
      const gates = new Map<number | string, ReturnType<typeof deferred>>();
      store.afterStore = (id) => {
        const gate = deferred();
        gates.set(id, gate);
        return gate.promise;
      };
      const { engine, mock } = await boot(store);
      let previous = put(engine, 'k1'); // 1
      for (let id = 1; id <= 5; id++) {
        const next = put(engine, `k${id + 1}`); // starts before `id` returns
        await settle();
        gates.get(id)!.resolve();
        await previous;
        await mock.deliver(applied(String(id)));
        previous = next;
      }
      const o = store.row(6).opOrigin!;
      note(o);
      await jest.advanceTimersByTimeAsync(2_000);
      // Commit 6 started before 5 returned: M0 = 4.
      expect(lastFloors(mock.sent)).toEqual({ [o]: 5 });
      gates.get(6)!.resolve();
      await previous;
    });

    it.each(['commitWrite', 'appendOpLog'] as const)(
      'a rejected commit freezes its origin floor for good and rotates it (%s)',
      async (via) => {
        const store = new RowStore();
        const gates = new Map<number | string, ReturnType<typeof deferred>>();
        store.afterStore = (id) => {
          if (id === 1) return Promise.resolve();
          const gate = deferred();
          gates.set(id, gate);
          return gate.promise;
        };
        const { engine, mock } = await boot(store);
        const write = (key: string) =>
          via === 'commitWrite'
            ? engine.recordOperation(
                'users',
                'PUT',
                key,
                { record: { value: 1, timestamp: ts }, timestamp: ts },
                [{ store: 'kv', type: 'put', key: `users:${key}`, value: 1 }],
              )
            : put(engine, key);
        await write('a'); // 1
        const o = store.row(1).opOrigin!;
        await mock.deliver(applied('1'));
        await jest.advanceTimersByTimeAsync(1_500);
        const ghost = write('g'); // row 2 is written, then its commit rejects
        const later = write('h'); // 3, started before the rejection
        await settle();
        gates.get(2)!.reject(new Error('timed out after the store committed'));
        await expect(ghost).rejects.toThrow('timed out');
        gates.get(3)!.resolve();
        await later;
        await mock.deliver(applied('3'));
        await jest.advanceTimersByTimeAsync(2_000);
        expect(store.row(2).opOrigin).toBe(o);
        const n = write('n'); // 4, under a new origin
        await settle();
        gates.get(4)!.resolve();
        await n;
        note(store.rows, o);
        expect(store.row(4).opOrigin).toMatch(HEX32);
        expect(store.row(4).opOrigin).not.toBe(o);
        const floorsOfO = reported(mock.sent, o);
        expect(floorsOfO.length).toBeGreaterThan(0);
        expect(Math.max(...floorsOfO)).toBeLessThanOrEqual(2);

        // The next engine on the store sends the ghost row under the first origin.
        for (const engine of engines.splice(0)) engine.close();
        store.afterStore = async () => undefined;
        const next = await boot(store);
        const ghostSent = sentOps(next.mock.sent).find((op) => op.id === '2');
        expect(ghostSent?.opOrigin).toBe(o);
        expect(Number(ghostSent?.id)).toBeGreaterThanOrEqual(Math.max(...floorsOfO));
      },
    );

    it('an op committed while the load runs holds its origin floor until its own ack', async () => {
      const store = new RowStore();
      const load = deferred();
      store.afterRead = () => load.promise;
      const { engine, mock } = await boot(store);
      await put(engine, 'meanwhile'); // 1: the load read the store before it
      const o = store.row(1).opOrigin!;
      load.resolve();
      await settle();
      expect(opLog(engine).map((op) => op.id)).toEqual(['1']);
      await put(engine, 'b'); // 2
      await mock.deliver(applied('2'));
      await jest.advanceTimersByTimeAsync(2_000);
      note(store.rows, o);
      expect(reported(mock.sent, o).every((v) => v <= 1)).toBe(true);
      await mock.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(lastFloors(mock.sent)).toEqual({ [o]: 3 });
    });

    it('an ack for an id before it is issued settles nothing', async () => {
      const store = new RowStore();
      const load = deferred();
      store.getPendingOps = async () => {
        await load.promise;
        return [...store.rows.values()].map((row) => ({ ...row }));
      };
      const commit = deferred();
      store.afterStore = () => commit.promise;
      const { engine, mock } = await boot(store);
      const slow = put(engine, 'slow'); // row 1 stored, commit not returned
      await settle();
      // The load reads row 1, which its own commit is about to put in memory.
      load.resolve();
      await settle();
      const o = store.row(1).opOrigin!;
      note(o);
      expect(sentOps(mock.sent)).toEqual([]);
      const results = [{ opId: '1', success: true, achievedLevel: 'APPLIED' }];
      await mock.deliver({ type: 'OP_ACK', payload: { lastId: '1', results } });
      await settle();
      expect(store.rows.size).toBe(1);
      commit.resolve();
      await slow;
      await jest.advanceTimersByTimeAsync(2_000);
      expect(sentOps(mock.sent).map((op) => op.id)).toEqual(['1']);
      expect(reported(mock.sent, o).every((v) => v <= 1)).toBe(true);
      await mock.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(lastFloors(mock.sent)).toEqual({ [o]: 2 });
    });

    it('a floor never decreases', async () => {
      const store = new RowStore();
      store.nextId = 10;
      const { engine, mock } = await boot(store);
      await put(engine, 'a'); // 10
      const o = store.row(10).opOrigin!;
      note(o);
      await mock.deliver(applied('10'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(lastFloors(mock.sent)).toEqual({ [o]: 11 });
      store.nextId = 3; // out of contract: an id below the reported floor
      await put(engine, 'b'); // 3
      await mock.deliver(applied('3'));
      await jest.advanceTimersByTimeAsync(2_000);
      const values = reported(mock.sent, o);
      for (let i = 1; i < values.length; i++)
        expect(values[i]).toBeGreaterThanOrEqual(values[i - 1]);
      expect(Math.min(...values)).toBe(11);
    });

    it('an origin with a non-decimal id is never reported', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      await put(engine, 'a'); // 1
      store.idOverride = () => 'row-x';
      await put(engine, 'b');
      store.idOverride = undefined;
      const o = store.row(1).opOrigin!;
      note(o);
      await mock.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(reported(mock.sent, o)).toEqual([]);
    });

    it('origins of loaded rows are never reported', async () => {
      const foreign = 'abcdef0123456789abcdef0123456789';
      note(foreign);
      const store = new RowStore();
      store.seed(1, { opOrigin: foreign });
      store.seed(2, { opOrigin: foreign });
      const { engine, mock } = await boot(store);
      await mock.deliver(applied('2'));
      await put(engine, 'mine'); // 3
      const mine = store.row(3).opOrigin;
      await mock.deliver(applied('3'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(store.rows.size).toBe(0);
      expect(sentOps(mock.sent).find((op) => op.id === '1')?.opOrigin).toBe(foreign);
      expect(reported(mock.sent, foreign)).toEqual([]);
      expect(Object.keys(lastFloors(mock.sent) ?? {})).toEqual([mine]);
    });
  });

  // ---------------------------------------------------------------------------
  describe('rotation', () => {
    it('a refusal of a current-origin op mints a new current origin; the old floor stays at the refused id', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      await put(engine, 'a'); // 1
      await mock.deliver(refusal('1'));
      await put(engine, 'b'); // 2
      await mock.deliver(applied('2'));
      await jest.advanceTimersByTimeAsync(2_000);
      const before = store.rows.get(1)?.opOrigin ?? sentOps(mock.sent)[0].opOrigin;
      const after = sentOps(mock.sent).find((op) => op.id === '2')?.opOrigin;
      note(before, after);
      expect(before).toMatch(HEX32);
      expect(after).toMatch(HEX32);
      expect(after).not.toBe(before);
      expect(lastFloors(mock.sent)).toEqual({ [before as string]: 1, [after as string]: 3 });
    });

    it('a refusal of an op of an older own origin does not rotate', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      await put(engine, 'a'); // 1, origin A
      await put(engine, 'b'); // 2, origin A
      await mock.deliver(refusal('2')); // rotates to B
      await put(engine, 'c'); // 3, origin B
      await mock.deliver(refusal('1')); // A is not current: no rotation
      await put(engine, 'd'); // 4
      const origins = ['1', '3', '4'].map(
        (id) => sentOps(mock.sent).find((op) => op.id === id)?.opOrigin,
      );
      note(origins);
      expect(origins[1]).not.toBe(origins[0]);
      expect(origins[2]).toBe(origins[1]);
    });

    it('a drop-oldest eviction of a current-origin op rotates, found by id after the splice', async () => {
      const store = new RowStore();
      const { engine } = await boot(store, 'ws', {
        backpressure: { maxPendingOps: 2, strategy: 'drop-oldest' },
      });
      await put(engine, 'a'); // 1
      await put(engine, 'b'); // 2
      await put(engine, 'c'); // 3, after evicting 1
      await settle();
      const [two, three] = [store.row(2).opOrigin, store.row(3).opOrigin];
      note(two, three);
      expect(two).toMatch(HEX32);
      expect(three).toMatch(HEX32);
      expect(three).not.toBe(two);
    });

    it('a refusal with no op in memory rotates by id', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      await put(engine, 'a'); // 1
      const { outgoing } = engine as unknown as { outgoing: OutgoingOps };
      outgoing.removed([...opLog(engine)]);
      await mock.deliver(refusal('1'));
      await put(engine, 'b'); // 2
      const [one, two] = [store.row(1).opOrigin, store.row(2).opOrigin];
      note(one, two);
      expect(two).toMatch(HEX32);
      expect(two).not.toBe(one);
    });

    it('a write committed while the load runs keeps its op and the current origin', async () => {
      const store = new RowStore();
      const load = deferred();
      store.afterRead = () => load.promise;
      const { engine } = await boot(store);
      await put(engine, 'meanwhile'); // 1
      load.resolve();
      await settle();
      expect(opLog(engine).map((op) => op.id)).toEqual(['1']);
      await put(engine, 'b'); // 2
      const [one, two] = [store.row(1).opOrigin, store.row(2).opOrigin];
      note(one, two);
      expect(one).toMatch(HEX32);
      expect(two).toBe(one);
    });

    it("a load that reads this engine's own row does not rotate", async () => {
      const store = new RowStore();
      const load = deferred();
      store.getPendingOps = async () => {
        await load.promise;
        return [...store.rows.values()].map((row) => ({ ...row }));
      };
      const { engine } = await boot(store);
      await put(engine, 'kept'); // 1
      load.resolve();
      await settle();
      await put(engine, 'b'); // 2
      const [one, two] = [store.row(1).opOrigin, store.row(2).opOrigin];
      note(one, two);
      expect(one).toMatch(HEX32);
      expect(two).toBe(one);
    });
  });

  // ---------------------------------------------------------------------------
  describe('floors frame', () => {
    /** An engine with a settled floor and a refused op: two origins with floors. */
    async function withFloors(path: Path) {
      const store = new RowStore();
      const { engine, mock } = await boot(store, path);
      await put(engine, 'a'); // 1
      await mock.deliver(refusal('1'));
      await put(engine, 'b'); // 2
      const ack = path === 'http' ? { type: 'OP_ACK', payload: { lastId: '2' } } : applied('2');
      await mock.deliver(ack);
      await jest.advanceTimersByTimeAsync(2_000);
      const floors = lastFloors(mock.sent);
      note(floors, store.rows);
      expect(Object.keys(floors ?? {})).toHaveLength(2);
      return { store, engine, mock, floors };
    }

    /** Lose the socket and open a new one through the same path. */
    async function reconnect(mock: ReturnType<typeof providerMock>, path: Path) {
      const before = mock.sent.length;
      mock.disconnect();
      await settle();
      mock.open();
      await settle();
      if (path === 'authOptional') await jest.advanceTimersByTimeAsync(600);
      return mock.sent.slice(before);
    }

    it('a floors frame follows the first non-refresh handleAuthAck of every socket (WebSocket)', async () => {
      const { mock, floors } = await withFloors('ws');
      const total = floorsFrames(mock.sent).length;
      for (let n = 0; n < 2; n++) {
        const after = await reconnect(mock, 'ws');
        expect(floorsFrames(after)).toHaveLength(1);
        expect(floorsFrames(after)[0].payload.opOriginFloors).toEqual(floors);
      }
      expect(floorsFrames(mock.sent)).toHaveLength(total + 2);
    });

    it.each(['http', 'authOptional', 'deviceAck'] as const)(
      'a floors frame follows the first admission of every socket (%s)',
      async (path) => {
        const { mock, floors } = await withFloors(path);
        const after = await reconnect(mock, path);
        expect(floorsFrames(after)).toHaveLength(1);
        expect(floorsFrames(after)[0].payload.opOriginFloors).toEqual(floors);
      },
    );

    it('a floors frame follows the first handleAuthAck after resetConnection()', async () => {
      const { engine, mock, floors } = await withFloors('ws');
      const generation = (engine as unknown as { connectionGeneration: number })
        .connectionGeneration;
      const before = mock.sent.length;
      engine.resetConnection();
      await jest.advanceTimersByTimeAsync(10);
      expect((engine as unknown as { connectionGeneration: number }).connectionGeneration).toBe(
        generation + 1,
      );
      const after = mock.sent.slice(before);
      expect(floorsFrames(after)).toHaveLength(1);
      expect(floorsFrames(after)[0].payload.opOriginFloors).toEqual(floors);
    });

    it('an in-band refresh AUTH_ACK sends no floors frame', async () => {
      const { mock } = await withFloors('token');
      const before = mock.sent.length;
      await mock.deliver({ type: 'AUTH_ACK' });
      await jest.advanceTimersByTimeAsync(2_000);
      expect(floorsFrames(mock.sent.slice(before))).toEqual([]);
    });

    it('a rising floor is reported within 1000 ms, at most once per 1000 ms', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      for (let n = 0; n < 100; n++) await put(engine, `k${n}`);
      const o = store.row(1).opOrigin!;
      note(o);
      // Past the throttle window of the frames the commits raised.
      await jest.advanceTimersByTimeAsync(2_000);
      const start = performance.now();
      const times: number[] = [];
      const send = mock.provider.send as (data: Uint8Array) => void;
      mock.provider.send = (data: Uint8Array) => {
        send(data);
        const m = mock.sent[mock.sent.length - 1];
        if (m?.type === 'OP_BATCH' && m.payload.ops.length === 0)
          times.push(performance.now() - start);
      };
      // The 100 ops went in one frame; ack them one by one over 50 ms.
      const ack = (id: number) => ({
        type: 'OP_ACK',
        payload: {
          lastId: '100',
          results: [{ opId: String(id), success: true, achievedLevel: 'APPLIED' }],
        },
      });
      for (let id = 1; id <= 100; id++) {
        mock.deliver(ack(id));
        await jest.advanceTimersByTimeAsync(0.5);
      }
      await jest.advanceTimersByTimeAsync(3_000);
      expect(times.length).toBeGreaterThan(0);
      expect(times[0]).toBeLessThanOrEqual(1_000);
      for (let i = 1; i < times.length; i++)
        expect(times[i] - times[i - 1]).toBeGreaterThanOrEqual(1_000);
      expect(times.filter((t) => t < 1_000)).toHaveLength(1);
      expect(lastFloors(mock.sent)).toEqual({ [o]: 101 });
      expect(times[times.length - 1]).toBeLessThanOrEqual(50 + 1_000);
    });

    it('a floors frame is an OP_BATCH with no ops, is not recorded as a sent batch, and no ordinary OP_BATCH carries floors', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      const registry = () =>
        (engine as unknown as { inFlightBatches: Map<string, Set<string>> }).inFlightBatches;
      await put(engine, 'a');
      await mock.deliver(applied('1'));
      expect(registry().size).toBe(0);
      await jest.advanceTimersByTimeAsync(2_000);
      await put(engine, 'b');
      note(store.rows);
      const frames = floorsFrames(mock.sent);
      expect(frames.length).toBeGreaterThan(0);
      for (const frame of frames) {
        expect(frame).toEqual({
          type: 'OP_BATCH',
          payload: { ops: [], opOriginFloors: expect.any(Object) },
        });
      }
      expect([...registry().keys()]).toEqual(['2']);
      for (const frame of opFrames(mock.sent))
        expect(frame.payload).not.toHaveProperty('opOriginFloors');
    });

    it('a floors frame the transport refused is sent again on the same socket', async () => {
      const store = new RowStore();
      const { engine, mock } = await boot(store);
      await put(engine, 'a');
      const o = store.row(1).opOrigin!;
      note(o);
      // Past the throttle window of the frame the commit raised.
      await jest.advanceTimersByTimeAsync(2_000);
      const send = mock.provider.send as (data: Uint8Array) => void;
      let refused = 0;
      mock.provider.send = (data: Uint8Array) => {
        const m = deserialize(data) as Frame;
        if (m?.type === 'OP_BATCH' && m.payload.ops.length === 0 && refused === 0) {
          refused += 1;
          throw new Error('the socket refused the frame');
        }
        send(data);
      };
      const before = mock.sent.length;
      await mock.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(2_000);
      expect(refused).toBe(1);
      expect(floorsFrames(mock.sent.slice(before)).map((f) => f.payload.opOriginFloors)).toEqual([
        { [o]: 2 },
      ]);
    });

    it('no floors frame while not authenticated', async () => {
      const store = new RowStore();
      const del = deferred();
      store.beforeDelete = () => del.promise;
      const { engine, mock } = await boot(store);
      await put(engine, 'a');
      await mock.deliver(applied('1'));
      await jest.advanceTimersByTimeAsync(2_000);
      mock.disconnect();
      await settle();
      const before = mock.sent.length;
      del.resolve();
      await jest.advanceTimersByTimeAsync(3_000);
      note(store.rows, mock.sent);
      expect(floorsFrames(mock.sent.slice(before))).toEqual([]);
    });
  });
});
