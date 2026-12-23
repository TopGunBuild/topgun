/**
 * The stored writes of an engine on their way to the server (TG-SYNC-004 (f)):
 * the load of the op log adds to memory and removes nothing, no op is sent
 * before the stored ops are read, and paused writes keep their order.
 *
 * Rows live in a fake store whose steps a test holds or fails; frames are read
 * from a fake provider, so what is asserted is what is stored and what is sent.
 */
import { LWWMap, ORMap, deserialize, serialize } from '@topgunbuild/core';
import type { LWWRecord } from '@topgunbuild/core';
import type { IStorageAdapter, StorageMutation } from '../IStorageAdapter';
import { SyncEngine, OpLogEntry, SyncEngineConfig } from '../SyncEngine';
import { BackpressureController } from '../sync/BackpressureController';
import { logger } from '../utils/logger';

const MAP = 'm';
type Row = Record<string, unknown> & { id: number | string; key: string; opOrigin?: string };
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

const never = () => new Promise<never>(() => undefined);

class Store {
  readonly rows = new Map<number | string, Row>();
  readonly kv = new Map<string, unknown>();
  nextId = 1;
  /** The keys `commitWrite` was called for, in call order. */
  readonly commits: string[] = [];
  /** Awaited between the read of the pending ops and its answer. */
  answer: () => Promise<void> = async () => undefined;
  /** Read the rows when the answer is given instead of when the read is issued. */
  readLate = false;
  lastSync: () => Promise<unknown> = async () => undefined;
  /** Runs before a row is stored; a rejection fails the commit with nothing stored. */
  beforeStore: (key: string) => Promise<void> = async () => undefined;
  /** Runs after a row is stored; a rejection fails the commit all the same. */
  afterStore: (key: string) => Promise<void> = async () => undefined;
  beforeDelete: () => Promise<void> = async () => undefined;

  initialize = async () => undefined;
  close = async () => undefined;
  get = async (key: string) => this.kv.get(key);
  put = async (key: string, value: unknown) => void this.kv.set(key, value);
  remove = async (key: string) => void this.kv.delete(key);
  batchPut = async (entries: Map<string, unknown>) => {
    for (const [key, value] of entries) this.kv.set(key, value);
  };
  getAllKeys = async () => [...this.kv.keys()];
  getAllMetaKeys = async () => [];
  setMeta = async () => undefined;
  getMeta = async (key: string) => {
    if (key === 'lastSyncTimestamp') return this.lastSync();
    return key === '__sys__:ormapBackfillDone' ? true : undefined;
  };

  async commitWrite(mutations: StorageMutation[], op: object): Promise<number> {
    const { key } = op as Row;
    this.commits.push(key);
    await this.beforeStore(key);
    for (const m of mutations) this.kv.set(m.key, m.value);
    const id = this.nextId++;
    this.rows.set(id, { ...(op as Row), id });
    await this.afterStore(key);
    return id;
  }
  appendOpLog = (op: object) => this.commitWrite([], op);

  async getPendingOps() {
    const read = () => [...this.rows.values()].map((row) => ({ ...row }));
    const early = read();
    await this.answer();
    return this.readLate ? read() : early;
  }
  async deleteOps(ids: number[]): Promise<void> {
    await this.beforeDelete();
    for (const id of ids) this.rows.delete(id);
  }
  deleteOp = (id: number) => this.deleteOps([id]);

  /** A row another engine stored: an earlier session, or another tab. */
  seed(id: number | string, key: string, value: unknown = 'seeded', opOrigin?: string): void {
    const timestamp = { millis: 1000 + this.rows.size, counter: 0, nodeId: 'earlier' };
    const record = { value, timestamp };
    this.rows.set(id, {
      id,
      mapName: MAP,
      opType: 'PUT',
      key,
      record,
      timestamp,
      synced: false,
      ...(opOrigin && { opOrigin }),
    });
    if (typeof id === 'number') this.nextId = Math.max(this.nextId, id + 1);
  }
  ids = () => [...this.rows.keys()];
}

/** A provider whose sockets the test opens; `cluster` gives it a `sendBatch`. */
function server(cluster: boolean) {
  const handlers = new Map<string, Set<(...args: unknown[]) => void>>();
  const emit = (event: string, ...args: unknown[]) =>
    handlers.get(event)?.forEach((handler) => handler(...args));
  const sent: Frame[] = [];
  const deliver = (message: unknown) =>
    emit('message', 'node', new Uint8Array(serialize(message)).buffer);
  const provider: Record<string, unknown> = {
    connect: async () => undefined,
    getConnection: () => undefined,
    getAnyConnection: () => undefined,
    isConnected: () => true,
    getConnectedNodes: () => ['node'],
    on: (event: string, handler: (...args: unknown[]) => void) => {
      if (!handlers.has(event)) handlers.set(event, new Set());
      handlers.get(event)!.add(handler);
    },
    off: () => undefined,
    send: (data: Uint8Array) => void sent.push(deserialize(data)),
    forceReconnect: () => undefined,
    close: async () => undefined,
    transport: 'websocket',
  };
  if (cluster) {
    provider.sendBatch = (
      entries: Array<{ key: string; message: { id: string } }>,
      onBatchSent: (ids: string[]) => void,
    ) => {
      sent.push(
        deserialize(
          serialize({ type: 'OP_BATCH', payload: { ops: entries.map((e) => e.message) } }),
        ),
      );
      onBatchSent(entries.map((e) => e.message.id));
      return new Map(entries.map((e) => [e.key, true]));
    };
  }
  /** The ops of each OP_BATCH that carried any. */
  const frames = (): Row[][] =>
    sent
      .filter((m) => m?.type === 'OP_BATCH' && m.payload.ops.length > 0)
      .map((m) => m.payload.ops);
  return {
    provider,
    sent,
    deliver,
    frames,
    sentIds: () => frames().map((ops) => ops.map((op) => op.id)),
    admit: () => {
      emit('connected', 'node');
      deliver({ type: 'AUTH_ACK' });
    },
  };
}

describe('the load of the op log', () => {
  let store: Store;
  let net: ReturnType<typeof server>;
  let engine: SyncEngine;
  let map: LWWMap<string, unknown>;
  const engines: SyncEngine[] = [];
  const realCrypto = globalThis.crypto;
  const unhandled: unknown[] = [];
  const onUnhandled = (reason: unknown) => unhandled.push(reason);

  beforeEach(() => {
    jest.useFakeTimers();
    store = new Store();
    unhandled.length = 0;
    process.on('unhandledRejection', onUnhandled);
  });

  afterEach(async () => {
    for (const each of engines.splice(0)) each.close();
    Object.defineProperty(globalThis, 'crypto', { value: realCrypto, configurable: true });
    jest.restoreAllMocks();
    jest.clearAllTimers();
    jest.useRealTimers();
    await new Promise((resolve) => setImmediate(resolve));
    process.off('unhandledRejection', onUnhandled);
    expect(unhandled).toEqual([]);
  });

  const settle = () => jest.advanceTimersByTimeAsync(0);

  /** An engine that is not connected yet; `net.admit()` opens and admits its socket. */
  async function boot(config: Partial<SyncEngineConfig> = {}, cluster = false) {
    net = server(cluster);
    engine = new SyncEngine({
      nodeId: 'device',
      connectionProvider: net.provider as unknown as SyncEngineConfig['connectionProvider'],
      storageAdapter: store as unknown as IStorageAdapter,
      heartbeat: { enabled: false },
      ...config,
    });
    engines.push(engine);
    map = new LWWMap<string, unknown>(engine.getHLC());
    engine.registerMap(MAP, map);
    await settle();
  }

  /** A local write as the public map makes it. */
  function write(key: string, value: unknown = key): Promise<string> {
    const record = map.set(key, value) as LWWRecord<unknown>;
    return engine.recordOperation(MAP, 'PUT', key, { record, timestamp: record.timestamp }, [
      { store: 'kv', type: 'put', key: `${MAP}:${key}`, value: record },
    ]);
  }

  const opLog = () => (engine as unknown as { opLog: OpLogEntry[] }).opLog;
  const ids = () => opLog().map((op) => op.id);
  const errors = () => (logger.error as unknown as jest.Mock).mock.calls;
  const spyErrors = () => jest.spyOn(logger, 'error').mockImplementation(() => undefined as never);
  const accept = async (...opIds: string[]) => {
    net.deliver({
      type: 'OP_ACK',
      payload: {
        lastId: opIds[opIds.length - 1],
        results: opIds.map((opId) => ({ opId, success: true, achievedLevel: 'APPLIED' })),
      },
    });
    await settle();
  };

  describe('adds to memory and removes nothing', () => {
    it('writes committed while the read runs keep their place after the stored ops', async () => {
      store.seed(3, 'old3');
      store.seed(4, 'old4');
      const held = deferred();
      store.answer = () => held.promise;
      await boot();
      const shared = opLog();
      await write('new5');
      await write('new6');
      expect(ids()).toEqual(['5', '6']);

      held.resolve();
      await settle();
      expect(ids()).toEqual(['3', '4', '5', '6']);
      expect(opLog()).toBe(shared);
      expect(opLog().every((op) => !op.synced)).toBe(true);
      expect(engine.getPendingOpsCount()).toBe(4);
      await write('new7');
      expect(store.rows.get(7)!.opOrigin).toMatch(/^[0-9a-f]{32}$/);
      expect(store.rows.get(7)!.opOrigin).toBe(store.rows.get(5)!.opOrigin);
    });

    it.each(['its commit has returned', 'its commit is still running'])(
      'a write whose row the read holds is there once (%s)',
      async (state) => {
        store.seed(3, 'old');
        const held = deferred();
        const commit = deferred();
        store.answer = () => held.promise;
        store.readLate = true;
        await boot();
        if (state === 'its commit is still running') store.afterStore = () => commit.promise;
        const own = write('own');
        await settle();
        held.resolve();
        await settle();
        commit.resolve();
        await own;
        expect(store.ids()).toEqual([3, 4]);
        expect(ids()).toEqual(['3', '4']);
      },
    );

    it("a row of another tab goes between this engine's ops, by its row id", async () => {
      const held = deferred();
      store.nextId = 5;
      store.answer = () => held.promise;
      store.readLate = true;
      await boot();
      await write('own5');
      store.seed(6, 'other tab', 'x', 'f'.repeat(32));
      await write('own7');
      held.resolve();
      await settle();
      expect(ids()).toEqual(['5', '6', '7']);
    });

    it('rows keep their order among themselves, and one with no comparable id goes first', async () => {
      const held = deferred();
      store.seed('uuid-a', 'a');
      store.seed(1, 'b');
      store.seed('uuid-b', 'c');
      store.answer = () => held.promise;
      await boot();
      await write('own');
      held.resolve();
      await settle();
      expect(ids()).toEqual(['uuid-a', '1', 'uuid-b', '2']);
    });

    it("a loaded op does not replace what is known of the key's newer op", async () => {
      const held = deferred();
      store.seed(1, 'k', 'a');
      store.answer = () => held.promise;
      await boot();
      net.admit();
      await write('k', 'b');
      held.resolve();
      await settle();
      await accept('1');
      expect(engine.getRecordSyncStateTracker().get(MAP, 'k')).not.toBe('synced');
      await accept('2');
      expect(engine.getRecordSyncStateTracker().get(MAP, 'k')).toBe('synced');
    });
  });

  describe('brings back no op of this engine', () => {
    /** The read is answered after everything a test does; it holds the rows of that moment. */
    async function reading(config: Partial<SyncEngineConfig> = {}) {
      const held = deferred();
      store.answer = () => held.promise;
      store.readLate = true;
      await boot(config);
      return async () => {
        held.resolve();
        await settle();
      };
    }
    /** `count` commits that fail without storing a row: each one replaces the origin. */
    async function rotate(count: number) {
      const before = store.beforeStore;
      store.beforeStore = () => Promise.reject(new Error('the disk is full'));
      for (let n = 0; n < count; n++) await expect(write('lost')).rejects.toThrow();
      store.beforeStore = before;
    }

    it.each([
      ['with an origin', 0],
      ['after 65 more origins', 65],
      ['without an origin', -1],
    ])('an op dropped while the read runs, its delete held: %s', async (_name, origins) => {
      if (origins < 0) {
        Object.defineProperty(globalThis, 'crypto', { value: undefined, configurable: true });
      }
      store.seed(3, 'old');
      const answer = await reading({ backpressure: { maxPendingOps: 1, strategy: 'drop-oldest' } });
      const deleting = deferred();
      store.beforeDelete = () => deleting.promise;
      await write('dropped'); // 4
      // The next write drops it, whether its own commit succeeds or not.
      if (origins > 0) await rotate(origins);
      await write('kept'); // 5
      expect(store.ids()).toEqual([3, 4, 5]);
      expect(ids()).toEqual(['5']);
      await answer();
      expect(ids()).toEqual(['3', '5']);
      deleting.resolve();
      await settle();
      expect(store.ids()).toEqual([3, 5]);
    });

    it.each([0, 65])(
      'an op whose commit rejected after its row was stored (%i more origins)',
      async (origins) => {
        store.seed(3, 'old');
        const answer = await reading();
        store.afterStore = () => Promise.reject(new Error('timed out'));
        await expect(write('unknown')).rejects.toThrow('timed out'); // 4
        store.afterStore = async () => undefined;
        await rotate(origins);
        await write('kept'); // 5
        await answer();
        expect(ids()).toEqual(['3', '5']);
        expect(store.ids()).toEqual([3, 4, 5]);
      },
    );

    it('without origins, an op in memory is not doubled and an earlier one is loaded', async () => {
      Object.defineProperty(globalThis, 'crypto', { value: undefined, configurable: true });
      store.seed(3, 'old');
      const answer = await reading();
      await write('own'); // 4
      expect(store.rows.get(4)).not.toHaveProperty('opOrigin');
      await answer();
      expect(ids()).toEqual(['3', '4']);
    });
  });

  describe('comes before the first send', () => {
    it.each([
      ['one frame per send', false],
      ['sendBatch', true],
    ])('no op leaves by any path before the stored ops are read (%s)', async (_name, cluster) => {
      store.seed(3, 'k', 'a');
      const held = deferred();
      store.answer = () => held.promise;
      await boot({}, cluster);
      net.admit();
      await settle();
      const shown: unknown[] = [];
      map.subscribe(() => void shown.push(map.get('k')));
      await write('other'); // 4
      await write('k', 'b'); // 5
      expect(shown.at(-1)).toBe('b');
      expect((store.kv.get(`${MAP}:k`) as LWWRecord<unknown>).value).toBe('b');
      // A second admission, and every timer that fires before the read is reported.
      net.admit();
      await jest.advanceTimersByTimeAsync(29_000);
      expect(net.sentIds()).toEqual([]);

      held.resolve();
      await settle();
      expect(net.sentIds()).toEqual([['3', '4', '5']]);

      // The server orders writes by arrival and stamps them (TG-KEY-001).
      const arrived = net.frames().flat();
      const last = arrived.filter((op) => op.key === 'k').at(-1)!;
      expect((last.record as LWWRecord<unknown>).value).toBe('b');
      net.deliver({
        type: 'OP_ACK',
        payload: {
          lastId: '5',
          achievedLevel: 'APPLIED',
          stamps: arrived.map((op, n) => ({
            opId: op.id,
            millis: Date.now() + n,
            counter: 0,
            nodeId: 'server',
          })),
        },
      });
      await jest.advanceTimersByTimeAsync(120_000);
      expect(net.sentIds()).toHaveLength(1);
      expect(map.get('k')).toBe('b');
      expect((store.kv.get(`${MAP}:k`) as LWWRecord<unknown>).value).toBe('b');
      expect(engine.getPendingOpsCount()).toBe(0);
    });
  });

  describe('from a storage that fails or is silent', () => {
    const REPORT_MS = 30_000;

    it('a read that rejects is one ERROR, and this session goes on', async () => {
      store.seed(3, 'a');
      store.seed(4, 'b');
      const held = deferred();
      store.answer = () => held.promise;
      spyErrors();
      await boot();
      net.admit();
      await write('new'); // 5
      expect(net.sentIds()).toEqual([]);
      held.reject(new Error('the read failed'));
      await settle();
      expect(errors()).toHaveLength(1);
      expect(net.sentIds()).toEqual([['5']]);
      await accept('5');
      await jest.advanceTimersByTimeAsync(2 * REPORT_MS);
      expect(errors()).toHaveLength(1);
      expect(store.ids()).toEqual([3, 4]);
      // The origins minted are kept for the end of the load only, however it ends.
      // eslint-disable-next-line @typescript-eslint/no-explicit-any -- private bookkeeping
      expect((engine as any).opOrigins.minted).toBeUndefined();
    });

    it.each([
      ['never answers', never],
      ['rejects', () => Promise.reject(new Error('meta failed'))],
    ])('ops are loaded and sent when the last sync time %s', async (_name, lastSync) => {
      store.seed(3, 'a');
      store.lastSync = lastSync;
      await boot();
      net.admit();
      await settle();
      expect(net.sentIds()).toEqual([['3']]);
    });

    it('a stored last sync time does not lower a newer one', async () => {
      let answer!: (value: number) => void;
      store.lastSync = () => new Promise((resolve) => (answer = resolve));
      await boot();
      net.admit();
      const millis = Date.now();
      net.deliver({ type: 'PONG', timestamp: { millis, counter: 0, nodeId: 'server' } });
      await settle();
      answer(millis - 1);
      await settle();
      expect((engine as unknown as { lastSyncTimestamp: number }).lastSyncTimestamp).toBe(millis);
    });

    it('a silent read is one ERROR at 30 s and nothing is sent; its late answer is merged and sent', async () => {
      store.seed(3, 'a');
      const held = deferred();
      store.answer = () => held.promise;
      spyErrors();
      await boot();
      net.admit();
      await write('new'); // 4
      await jest.advanceTimersByTimeAsync(REPORT_MS - 1);
      expect(errors()).toHaveLength(0);
      await jest.advanceTimersByTimeAsync(1);
      expect(errors()).toHaveLength(1);
      await jest.advanceTimersByTimeAsync(600_000);
      engine.resetConnection();
      net.admit();
      await jest.advanceTimersByTimeAsync(2 * REPORT_MS);
      expect(errors()).toHaveLength(1);
      expect(net.sentIds()).toEqual([]);

      held.resolve();
      await settle();
      expect(net.sentIds()).toEqual([['3', '4']]);
    });

    it('a reset during a silent read starts the 30 s again', async () => {
      store.answer = never;
      spyErrors();
      await boot();
      await jest.advanceTimersByTimeAsync(10_000);
      engine.resetConnection();
      await jest.advanceTimersByTimeAsync(REPORT_MS - 1);
      expect(errors()).toHaveLength(0);
      await jest.advanceTimersByTimeAsync(1);
      expect(errors()).toHaveLength(1);
      await jest.advanceTimersByTimeAsync(600_000);
      expect(errors()).toHaveLength(1);
    });

    it.each(['the answer', 'close()'])('%s before 30 s: no line', async (ending) => {
      const held = deferred();
      store.answer = () => held.promise;
      spyErrors();
      await boot();
      await jest.advanceTimersByTimeAsync(10_000);
      if (ending === 'close()') engine.close();
      else held.resolve();
      await jest.advanceTimersByTimeAsync(600_000);
      expect(errors()).toHaveLength(0);
    });
  });

  describe('paused writes', () => {
    const turn = () => Promise.resolve();
    /** Ten pending ops of other keys, and one paused write of `k`. */
    async function paused(): Promise<{ a: Promise<string> }> {
      await boot({ backpressure: { maxPendingOps: 10, strategy: 'pause' } });
      net.admit();
      for (let n = 1; n <= 10; n++) await write(`other${n}`);
      const waiting = write('k', 'a');
      await settle();
      expect(engine.isBackpressurePaused()).toBe(true);
      return { a: waiting };
    }
    const upTo = (from: number, to: number) =>
      Array.from({ length: to - from + 1 }, (_, n) => String(from + n));
    /** Both writes of `k` are stored and sent in the order made, and nobody waits. */
    async function expectAB(...writes: Array<Promise<string>>) {
      await settle();
      // The later write is sent once the first has its answer.
      await accept(...ids().slice(0, -1));
      await accept(...ids());
      const [a, b] = await Promise.all(writes);
      const values = (ops: Array<{ key: string; record?: unknown }>) =>
        ops.filter((op) => op.key === 'k').map((op) => (op.record as LWWRecord<unknown>).value);
      expect(Number(a)).toBeLessThan(Number(b));
      expect(values(net.frames().flat())).toEqual(['a', 'b']);
      expect((store.kv.get(`${MAP}:k`) as LWWRecord<unknown>).value).toBe('b');
      expect(engine.isBackpressurePaused()).toBe(false);
    }

    it('a write made below the limit and above the low mark goes behind the paused one', async () => {
      const { a } = await paused();
      await accept('1');
      const b = write('k', 'b');
      await settle();
      expect(store.commits).toHaveLength(10);
      await accept(...upTo(2, 5));
      await expectAB(a, b);
    });

    it.each([0, 1, 2, 3, 4])(
      'a write made %i turns after the paused one was released goes behind it',
      async (turns) => {
        const { a } = await paused();
        const b = new Promise<string>((resolve) => {
          const check = BackpressureController.prototype.checkLowWaterMark;
          jest
            .spyOn(BackpressureController.prototype, 'checkLowWaterMark')
            .mockImplementationOnce(async function (this: BackpressureController) {
              check.call(this);
              for (let n = 0; n < turns; n++) await turn();
              resolve(write('k', 'b'));
            });
        });
        await accept(...upTo(1, 5));
        await expectAB(a, b);
      },
    );

    it.each(['synchronously', 'from a microtask'])(
      'a write made by a `backpressure:resumed` listener %s goes behind it',
      async (when) => {
        const { a } = await paused();
        const b = new Promise<string>((resolve) =>
          engine.onBackpressure('backpressure:resumed', () => {
            if (when === 'synchronously') resolve(write('k', 'b'));
            else queueMicrotask(() => resolve(write('k', 'b')));
          }),
        );
        await accept(...upTo(1, 5));
        await expectAB(a, b);
      },
    );

    it('a paused write whose commit fails does not stop the next one', async () => {
      const { a } = await paused();
      const b = write('next');
      store.beforeStore = (key) =>
        key === 'k' ? Promise.reject(new Error('the disk is full')) : Promise.resolve();
      const failed = expect(a).rejects.toThrow('the disk is full');
      await accept(...upTo(1, 5));
      await failed;
      await b;
      expect(ids()).toEqual([...upTo(6, 10), await b]);
    });

    it('REPLACE takes no op out of the op log; a paused write goes on at the acks of those kept', async () => {
      await boot({ backpressure: { maxPendingOps: 3, strategy: 'pause' } });
      engine.registerMap('tags', new ORMap<string, string>(engine.getHLC()));
      const add = (key: string) => {
        const timestamp = engine.getHLC().now();
        const orRecord = { value: key, timestamp, tag: `${key}-tag` };
        return engine.recordOperation('tags', 'OR_ADD', key, { orRecord, timestamp }, [
          { store: 'kv', type: 'put', key: `tags:${key}`, value: [orRecord] },
        ]);
      };
      for (const key of ['x', 'y', 'z']) await add(key);
      const waiting = write('k', 'a');
      await settle();
      expect(store.commits).toEqual(['x', 'y', 'z']);

      net.admit();
      net.deliver({
        type: 'ORMAP_SYNC_RESP_ROOT',
        payload: { mapName: 'tags', rootHash: 7, coveringEpoch: 1, fullResync: true },
      });
      await settle();
      const next = write('k', 'b');
      await settle();
      expect(store.commits).toEqual(['x', 'y', 'z']);
      expect(ids()).toEqual(['1', '2', '3']);
      expect(engine.isBackpressurePaused()).toBe(true);

      await accept('1', '2', '3');
      expect(store.commits).toEqual(['x', 'y', 'z', 'k', 'k']);
      expect(ids()).toEqual([await waiting, await next]);
      expect(engine.isBackpressurePaused()).toBe(false);
    });

    it('a write whose turn finds the limit reached again pauses the line', async () => {
      const pending: OpLogEntry[] = [];
      const push = (count: number) => {
        for (let n = 0; n < count; n++) pending.push({ synced: false } as OpLogEntry);
      };
      const controller = new BackpressureController({
        config: { maxPendingOps: 2, strategy: 'pause', highWaterMark: 0.8, lowWaterMark: 0.5 },
        opLog: pending,
      });
      const events: string[] = [];
      for (const event of ['backpressure:paused', 'backpressure:resumed'] as const) {
        controller.onBackpressure(event, () => events.push(event));
      }
      push(2);
      const gone: string[] = [];
      const pass = async (name: string) => {
        const leave = await controller.checkBackpressure();
        gone.push(name);
        return leave;
      };
      const [a, b] = [pass('a'), pass('b')];
      pending.splice(0);
      controller.checkLowWaterMark();
      const leaveA = await a;
      push(2);
      leaveA?.();
      await settle();
      expect(gone).toEqual(['a']);
      expect(controller.isBackpressurePaused()).toBe(true);

      pending.splice(0, 1);
      controller.checkLowWaterMark();
      (await b)?.();
      expect(gone).toEqual(['a', 'b']);
      expect(controller.isBackpressurePaused()).toBe(false);
      expect(events).toEqual([
        'backpressure:paused',
        'backpressure:resumed',
        'backpressure:paused',
        'backpressure:resumed',
      ]);
    });

    it('with nobody waiting a write reaches its commit call in one turn', async () => {
      await boot({ backpressure: { maxPendingOps: 10, strategy: 'pause' } });
      const made = write('k');
      let turns = 0;
      while (store.commits.length === 0) {
        await turn();
        turns += 1;
      }
      expect(turns).toBe(1);
      await made;
    });
  });
});
