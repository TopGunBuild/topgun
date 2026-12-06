/**
 * Which op-log rows a verdict deletes, and the queue that deletes them.
 *
 * The store below keeps real rows, and a test injects its failure or delay into
 * every way a row can be deleted (`markOpsSynced`, `deleteOp`, `deleteOps`), so
 * what is asserted is which rows are stored, not which method was called.
 */
import { serialize, deserialize } from '@topgunbuild/core';
import { SyncEngine, SyncEngineConfig, OpLogEntry } from '../SyncEngine';
import { IStorageAdapter } from '../IStorageAdapter';
import { deleteOpRows } from '../utils/deleteOpRows';
import { logger } from '../utils/logger';

interface DeleteCall {
  method: 'markOpsSynced' | 'deleteOp' | 'deleteOps';
  ids: number[];
  at: number;
}

/** An op log that issues ids from a counter; no `deleteOps`. */
class RowStore {
  rows = new Map<number, Record<string, unknown>>();
  nextId = 1;
  deletes: DeleteCall[] = [];
  /** Runs before every delete takes effect; a rejection fails the delete. */
  beforeDelete: (ids: number[]) => Promise<void> = async () => undefined;
  /** Runs after a row is stored and before its append returns. */
  afterStore: (id: number) => Promise<void> = async () => undefined;
  /** Runs before the stored rows are read. */
  beforeLoad: () => Promise<void> = async () => undefined;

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

  async appendOpLog(entry: object): Promise<number> {
    const id = this.nextId++;
    this.rows.set(id, { ...entry, id });
    await this.afterStore(id);
    return id;
  }
  commitWrite = (_mutations: unknown, op: object) => this.appendOpLog(op);

  async getPendingOps() {
    await this.beforeLoad();
    return [...this.rows.values()];
  }

  async markOpsSynced(lastId: number): Promise<void> {
    await this.remove_(
      'markOpsSynced',
      [...this.rows.keys()].filter((id) => id <= lastId),
    );
  }
  async deleteOp(id: number): Promise<void> {
    await this.remove_('deleteOp', [id]);
  }

  protected async remove_(method: DeleteCall['method'], ids: number[]): Promise<void> {
    this.deletes.push({ method, ids, at: performance.now() });
    await this.beforeDelete(ids);
    for (const id of ids) this.rows.delete(id);
  }

  /** Stores a row of an earlier session under a chosen id. */
  seed(id: number, mapName = 'users') {
    this.rows.set(id, { ...pendingOp(String(id)), mapName, id });
    this.nextId = Math.max(this.nextId, id + 1);
  }
  ids() {
    return [...this.rows.keys()].sort((a, b) => a - b);
  }
  deletedIds() {
    return this.deletes.map((call) => call.ids);
  }
}

class BatchRowStore extends RowStore {
  async deleteOps(ids: number[]): Promise<void> {
    await this.remove_('deleteOps', ids);
  }
}

const asAdapter = (store: RowStore) => store as unknown as IStorageAdapter;

function deferred() {
  let resolve!: () => void;
  let reject!: (err: Error) => void;
  const promise = new Promise<void>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

const failing = async () => {
  throw new Error('storage refuses');
};
const passing = async () => undefined;

function pendingOp(id: string) {
  return {
    id,
    mapName: 'users',
    opType: 'PUT',
    key: `k${id}`,
    synced: false,
    timestamp: { millis: 1000, counter: 0, nodeId: 'test' },
  };
}

type Transport = 'websocket' | 'http' | 'none';

/** A connection provider whose events the test emits; every OP_BATCH with ops it is handed is logged. */
function providerMock(transport: Transport) {
  const handlers = new Map<string, Set<(...args: unknown[]) => void>>();
  const emit = (event: string, ...args: unknown[]) =>
    handlers.get(event)?.forEach((handler) => handler(...args));
  const frames: string[][] = [];
  const sentAt: number[] = [];
  const provider = {
    connect: async () => {
      setTimeout(() => emit('connected', 'mock-node'), 0);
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
      const message = deserialize(data) as {
        type?: string;
        payload: { ops: Array<{ id: string }> };
      };
      // A floors frame (an op-less OP_BATCH) carries no op and is not a batch.
      if (message?.type === 'OP_BATCH' && message.payload.ops.length > 0) {
        frames.push(message.payload.ops.map((op) => op.id));
        sentAt.push(performance.now());
      }
    },
    forceReconnect: () => undefined,
    close: async () => undefined,
    transport: transport === 'none' ? undefined : transport,
  };
  return {
    provider,
    frames,
    sentAt,
    deliver: (message: unknown) =>
      emit('message', 'mock-node', new Uint8Array(serialize(message)).buffer),
  };
}

const ack = (payload: Record<string, unknown>) => ({ type: 'OP_ACK', payload });
const applied = (lastId: string) => ack({ lastId, achievedLevel: 'APPLIED' });
const ok = (opId: string) => ({ opId, success: true, achievedLevel: 'APPLIED' });
const refusal = (opId: string) => ({
  type: 'OP_REJECTED',
  payload: { opId, reason: 'refused', code: 4003, permanent: true },
});
const range = (from: number, to: number) =>
  Array.from({ length: to - from + 1 }, (_, i) => from + i);

describe('op-log rows and the verdicts that delete them', () => {
  let engine: SyncEngine | undefined;
  let mock: ReturnType<typeof providerMock>;
  let t0: number;

  type Privates = {
    opLog: OpLogEntry[];
    retiring: Set<string>;
    resendTimer: unknown;
    retireTimer: unknown;
  };
  const privates = () => engine as unknown as Privates;
  const pendingIds = () =>
    privates()
      .opLog.filter((op) => !op.synced)
      .map((op) => op.id);

  beforeEach(() => {
    jest.useFakeTimers();
  });

  afterEach(() => {
    engine?.close();
    engine = undefined;
    jest.restoreAllMocks();
    jest.clearAllTimers();
    jest.useRealTimers();
  });

  async function boot(
    store: RowStore,
    overrides: Partial<SyncEngineConfig> = {},
    transport: Transport = 'websocket',
  ) {
    mock = providerMock(transport);
    engine = new SyncEngine({
      nodeId: 'test-node',
      connectionProvider: mock.provider as unknown as SyncEngineConfig['connectionProvider'],
      storageAdapter: asAdapter(store),
      heartbeat: { enabled: false },
      backpressure: { maxPendingOps: 100_000 },
      ...overrides,
    });
    await jest.advanceTimersByTimeAsync(1_000);
    t0 = performance.now();
  }

  const write = (key = 'k') => {
    const timestamp = { millis: 2000, counter: 0, nodeId: 'test-node' };
    return engine!.recordOperation('users', 'PUT', key, {
      record: { value: { key }, timestamp },
      timestamp,
    });
  };
  const writes = async (count: number) => {
    for (let n = 0; n < count; n++) await write(`k${n}`);
  };
  const settle = () => jest.advanceTimersByTimeAsync(0);
  const deliver = async (message: unknown) => {
    mock.deliver(message);
    await settle();
  };
  /** Advances the fake clock to `seconds` after the boot. */
  const advanceTo = (seconds: number) =>
    jest.advanceTimersByTimeAsync(t0 + seconds * 1_000 - performance.now());
  const deleteTimes = (store: RowStore) =>
    store.deletes.map((call) => Math.round((call.at - t0) / 1_000));

  describe('which rows', () => {
    it('an ack during a slow op-log load deletes none of the rows not loaded yet', async () => {
      const store = new BatchRowStore();
      store.seed(3);
      store.seed(4);
      const load = deferred();
      store.beforeLoad = () => load.promise;
      await boot(store);

      await write();
      expect(mock.frames).toEqual([['5']]);
      await deliver(applied('5'));
      expect(store.ids()).toEqual([3, 4]);

      load.resolve();
      await settle();
      expect(mock.frames.slice(1)).toEqual([['3', '4']]);
    });

    it('an ack does not reach a row whose commit has not returned', async () => {
      const store = new BatchRowStore();
      store.nextId = 5;
      const commit = deferred();
      store.afterStore = (id) => (id === 5 ? commit.promise : Promise.resolve());
      await boot(store);

      const slow = write('slow');
      await write('fast');
      await deliver(applied('6'));
      expect(store.ids()).toEqual([5]);
      commit.resolve();
      await slow;
    });

    it('a row held back for its map name survives an ack above it', async () => {
      const store = new BatchRowStore();
      store.seed(1, 'a:b');
      await boot(store);

      await write();
      expect(mock.frames).toEqual([['2']]);
      await deliver(applied('2'));
      expect(store.ids()).toEqual([1]);
    });

    it('a results ack with a hole deletes the accepted rows and no other', async () => {
      const store = new BatchRowStore();
      await boot(store);
      await writes(3);

      await deliver(
        ack({ lastId: '3', results: [ok('1'), { opId: '2', success: false }, ok('3')] }),
      );
      expect(store.ids()).toEqual([2]);
      expect(pendingIds()).toEqual(['2']);
    });

    it('a refused op of an acknowledged batch is not accepted by it', async () => {
      const store = new BatchRowStore();
      for (const id of [1, 2, 3]) store.seed(id);
      store.beforeDelete = (ids) => (ids.includes(2) ? failing() : passing());
      await boot(store);
      expect(mock.frames).toEqual([['1', '2', '3']]);

      await deliver(refusal('2'));
      await deliver(applied('3'));
      expect(privates().opLog.map((op) => [op.id, op.synced, op.rejected])).toEqual([
        ['2', false, true],
      ]);
    });

    it('an accepted id the op log does not hold deletes nothing', async () => {
      const store = new BatchRowStore();
      store.seed(999, 'a:b');
      store.nextId = 1;
      await boot(store);
      await write();

      await deliver(ack({ lastId: '999', results: [ok('999')] }));
      expect(store.deletes).toEqual([]);
      expect(store.ids()).toEqual([1, 999]);

      await deliver(ack({ lastId: '1', results: [ok('1')] }));
      await deliver(ack({ lastId: '1', results: [ok('1')] }));
      expect(store.deletedIds()).toEqual([[1]]);
      expect(store.ids()).toEqual([999]);
    });

    it.each(['http', 'websocket', 'none'] as const)(
      'the same exact rows go over a provider of transport %s',
      async (transport) => {
        const store = new BatchRowStore();
        await boot(store, {}, transport);
        await writes(3);
        const accepted = (id: string) =>
          transport === 'websocket' ? applied(id) : ack({ lastId: id });

        await deliver(accepted('3'));
        expect(store.ids()).toEqual([1, 2]);
        await deliver(accepted('1'));
        expect(store.ids()).toEqual([2]);
        await deliver(accepted('2'));
        expect(store.ids()).toEqual([]);
        expect(store.deletedIds()).toEqual([[3], [1], [2]]);
      },
    );

    it('an id that is not a decimal integer addresses no row', async () => {
      for (const verdict of [ack({ lastId: '7f', results: [ok('7f')] }), refusal('7f')]) {
        const store = new BatchRowStore();
        store.seed(7);
        store.getPendingOps = async () => [{ ...store.rows.get(7), id: '7f' }];
        await boot(store);
        expect(mock.frames).toEqual([['7f']]);

        await deliver(verdict);
        expect(store.ids()).toEqual([7]);
        expect(store.deletes).toEqual([]);
        expect(pendingIds()).toEqual(verdict.type === 'OP_ACK' ? [] : ['7f']);
        engine!.close();
      }
    });
  });

  describe('the queue', () => {
    it('a rejected delete is retried without another ack, and then done', async () => {
      const store = new BatchRowStore();
      store.beforeDelete = failing;
      await boot(store);
      await write();
      await deliver(applied('1'));
      expect(store.ids()).toEqual([1]);
      // A failed delete must not keep a Node process alive.
      expect((privates().retireTimer as NodeJS.Timeout).hasRef()).toBe(false);
      store.beforeDelete = passing;

      await advanceTo(9.999);
      expect(store.ids()).toEqual([1]);
      await advanceTo(10);
      expect(store.ids()).toEqual([]);
      await advanceTo(300);
      expect(store.deletedIds()).toEqual([[1], [1]]);
    });

    it('an ack that follows a failed delete does not lose the failed ids', async () => {
      const store = new BatchRowStore();
      store.nextId = 5;
      const commit = deferred();
      store.afterStore = (id) => (id === 5 ? commit.promise : Promise.resolve());
      store.beforeDelete = failing;
      await boot(store);

      const slow = write('slow');
      await write('fast');
      await deliver(applied('6'));
      store.beforeDelete = passing;
      commit.resolve();
      await slow;
      await deliver(applied('5'));

      await advanceTo(10);
      expect(store.ids()).toEqual([]);
      expect(store.deletes).toHaveLength(2);
      expect([...store.deletes[1].ids].sort()).toEqual([5, 6]);
    });

    it('retries run at 10, 30, 70, 130 s and restart after a success', async () => {
      const store = new BatchRowStore();
      store.beforeDelete = failing;
      await boot(store);
      await write();
      await deliver(applied('1'));
      await advanceTo(189);
      expect(deleteTimes(store)).toEqual([0, 10, 30, 70, 130]);
      store.beforeDelete = passing;
      await advanceTo(190);
      expect(store.ids()).toEqual([]);

      store.beforeDelete = failing;
      await write();
      await deliver(applied('2'));
      await advanceTo(219);
      expect(deleteTimes(store).slice(5)).toEqual([190, 190, 200]);
      await advanceTo(220);
      expect(deleteTimes(store).slice(5)).toEqual([190, 190, 200, 220]);
    });

    it('acks during the wait make no storage call', async () => {
      const store = new BatchRowStore();
      store.beforeDelete = failing;
      await boot(store);
      await writes(3);
      await deliver(applied('1'));
      await deliver(applied('2'));
      await deliver(applied('3'));
      expect(store.deletedIds()).toEqual([[1]]);

      store.beforeDelete = passing;
      await advanceTo(10);
      expect(store.deletedIds()).toEqual([[1], [1, 2, 3]]);
      expect(store.ids()).toEqual([]);
    });

    it('ids that arrive while a delete runs go together in the next one', async () => {
      const store = new BatchRowStore();
      const first = deferred();
      await boot(store);
      await writes(1_000);
      store.beforeDelete = () => first.promise;
      for (const id of range(1, 1_000)) mock.deliver(applied(String(id)));
      await settle();
      expect(store.deletedIds()).toEqual([[1]]);

      store.beforeDelete = passing;
      first.resolve();
      await settle();
      // One delete of the 999 ids, in calls of at most 100.
      expect(store.deletedIds()).toEqual([
        [1],
        ...range(0, 9).map((n) => range(2 + n * 100, Math.min(101 + n * 100, 1_000))),
      ]);
      expect(store.ids()).toEqual([]);
    });

    it('an id stays in the retiring set until its delete resolved', async () => {
      const store = new BatchRowStore();
      await boot(store);
      await writes(2);
      const first = deferred();
      store.beforeDelete = () => first.promise;
      await deliver(applied('1'));
      await deliver(refusal('2'));
      expect([...privates().retiring]).toEqual(['1', '2']);

      store.beforeDelete = failing;
      first.reject(new Error('storage refuses'));
      await settle();
      expect([...privates().retiring]).toEqual(['1', '2']);
      expect(pendingIds()).toEqual(['2']);

      store.beforeDelete = passing;
      await advanceTo(10);
      expect([...privates().retiring]).toEqual([]);
      expect(pendingIds()).toEqual([]);
      expect(store.ids()).toEqual([]);
    });

    it.each(['resolves', 'rejects'] as const)(
      'close() makes one last attempt for what waits when the delete in flight %s',
      async (outcome) => {
        const store = new BatchRowStore();
        const first = deferred();
        await boot(store);
        await writes(11);
        store.beforeDelete = () => first.promise;
        for (const id of range(1, 11)) mock.deliver(applied(String(id)));
        await settle();
        engine!.close();
        store.beforeDelete = passing;
        if (outcome === 'resolves') first.resolve();
        else first.reject(new Error('storage refuses'));
        await settle();
        expect(store.ids()).toEqual([]);
      },
    );

    it('close() makes one last attempt with the retry timer armed', async () => {
      const store = new BatchRowStore();
      store.beforeDelete = failing;
      await boot(store);
      await writes(2);
      await deliver(applied('1'));
      await deliver(applied('2'));
      store.beforeDelete = passing;
      engine!.close();
      await settle();
      expect(store.ids()).toEqual([]);
    });

    it('a last attempt that fails after close() arms nothing', async () => {
      const store = new BatchRowStore();
      store.beforeDelete = failing;
      await boot(store);
      await writes(2);
      await deliver(applied('1'));
      await deliver(applied('2'));
      engine!.close();
      await settle();
      expect(store.deletedIds()).toEqual([[1], [1, 2]]);
      expect(privates().retireTimer).toBeNull();
      await advanceTo(300);
      expect(store.deletes).toHaveLength(2);
    });

    it('a delete that rejects after close() is followed by the one last attempt and no other', async () => {
      const store = new BatchRowStore();
      const first = deferred();
      await boot(store);
      await write();
      store.beforeDelete = () => first.promise;
      await deliver(applied('1'));
      engine!.close();
      store.beforeDelete = failing;
      first.reject(new Error('storage refuses'));
      await advanceTo(300);
      expect(store.deletedIds()).toEqual([[1], [1]]);
      expect(privates().retireTimer).toBeNull();
    });

    it('after resetConnection() a failed last attempt is retried at 10 s', async () => {
      const store = new BatchRowStore();
      store.beforeDelete = failing;
      await boot(store);
      await write();
      await deliver(applied('1'));
      await advanceTo(15);
      engine!.resetConnection();
      await advanceTo(24);
      expect(deleteTimes(store)).toEqual([0, 10, 15]);
      store.beforeDelete = passing;
      await advanceTo(25);
      expect(deleteTimes(store)).toEqual([0, 10, 15, 25]);
      expect(store.ids()).toEqual([]);
    });

    it('a row whose deleteOp keeps failing keeps only its own id', async () => {
      const store = new RowStore();
      store.beforeDelete = (ids) => (ids.includes(2) ? failing() : passing());
      for (const id of [1, 2, 3]) store.seed(id);
      await boot(store);
      await deliver(applied('3'));
      expect(store.deletedIds()).toEqual([[1], [2], [3]]);
      expect([...privates().retiring]).toEqual(['2']);
      expect(store.ids()).toEqual([2]);

      await advanceTo(30);
      expect(store.deletedIds().slice(3)).toEqual([[2], [2]]);
    });

    it("a dropped op's failed delete is retried", async () => {
      const store = new BatchRowStore();
      store.beforeDelete = failing;
      await boot(store, { backpressure: { maxPendingOps: 2, strategy: 'drop-oldest' } });
      await writes(3);
      await settle();
      expect(pendingIds()).toEqual(['2', '3']);
      expect(store.ids()).toEqual([1, 2, 3]);
      store.beforeDelete = passing;
      await advanceTo(10);
      expect(store.ids()).toEqual([2, 3]);
    });

    it('an adapter whose delete throws synchronously does not break the ack', async () => {
      const store = new BatchRowStore();
      const errors = jest.spyOn(logger, 'error').mockImplementation(() => undefined as never);
      await boot(store);
      await write();
      Object.assign(store, { deleteOps: undefined, deleteOp: undefined });
      await deliver(applied('1'));
      expect(pendingIds()).toEqual([]);
      expect([...privates().retiring]).toEqual(['1']);
      expect(errors).toHaveBeenCalledTimes(1);
    });
  });

  describe('refused ops', () => {
    it('a refused op whose delete fails is not sent again; its row goes at the retry', async () => {
      const store = new BatchRowStore();
      store.beforeDelete = failing;
      await boot(store, {
        backpressure: { maxPendingOps: 1, lowWaterMark: 0, strategy: 'pause' },
      });
      const refusals: unknown[] = [];
      engine!.onWriteRejected((event) => refusals.push(event));
      await write('a');
      const paused = write('b');
      await deliver(refusal('1'));

      await advanceTo(240);
      expect(mock.frames).toEqual([['1']]);
      expect(refusals).toHaveLength(1);
      expect(pendingIds()).toEqual(['1']);
      expect(store.ids()).toEqual([1]);

      store.beforeDelete = passing;
      await advanceTo(250);
      expect(pendingIds()).not.toContain('1');
      expect(store.ids()).not.toContain(1);
      await paused;
      expect(mock.frames).toEqual([['1'], ['2']]);
    });

    it('an op being retired is neither sent nor re-armed', async () => {
      const store = new BatchRowStore();
      const pending = deferred();
      store.beforeDelete = () => pending.promise;
      await boot(store);
      await write();
      expect(privates().resendTimer).not.toBeNull();
      await deliver(refusal('1'));

      await advanceTo(11);
      expect(mock.frames).toEqual([['1']]);
      expect(privates().resendTimer).toBeNull();
      await advanceTo(200);
      expect(mock.frames).toEqual([['1']]);
      pending.resolve();
      await settle();
      expect(privates().opLog).toEqual([]);
    });

    it('a copy the load put back is sent after its delete resolves', async () => {
      const store = new BatchRowStore();
      const load = deferred();
      const pending = deferred();
      store.beforeLoad = () => load.promise;
      store.beforeDelete = () => pending.promise;
      await boot(store);
      await write();
      await deliver(applied('1'));
      load.resolve();
      await settle();
      expect(pendingIds()).toEqual(['1']);

      await advanceTo(100);
      expect(mock.frames).toEqual([['1']]);
      pending.resolve();
      await settle();
      expect(store.ids()).toEqual([]);
      await advanceTo(109);
      expect(mock.frames).toEqual([['1']]);
      await advanceTo(110);
      expect(mock.frames).toEqual([['1'], ['1']]);
    });
  });

  describe('deleteOpRows', () => {
    it('calls deleteOps with at most 100 ids, each call awaited before the next', async () => {
      const store = new BatchRowStore();
      const first = deferred();
      store.beforeDelete = (ids) => (ids[0] === 1 ? first.promise : Promise.resolve());
      const reported: number[][] = [];
      const done = deleteOpRows(asAdapter(store), range(1, 250), (ids) => reported.push(ids));
      await settle();
      expect(store.deletedIds()).toEqual([range(1, 100)]);
      first.resolve();
      await done;
      const calls = [range(1, 100), range(101, 200), range(201, 250)];
      expect(store.deletedIds()).toEqual(calls);
      expect(store.deletes.every((call) => call.method === 'deleteOps')).toBe(true);
      expect(reported).toEqual(calls);
    });

    it('a failing deleteOps call keeps only its own ids', async () => {
      const store = new BatchRowStore();
      store.beforeDelete = (ids) => (ids[0] === 101 ? failing() : passing());
      const reported: number[][] = [];
      await expect(
        deleteOpRows(asAdapter(store), range(1, 250), (ids) => reported.push(ids)),
      ).rejects.toThrow('storage refuses');
      expect(reported).toEqual([range(1, 100), range(201, 250)]);
    });

    it('an adapter without deleteOps gets one deleteOp per row, in sequence', async () => {
      const store = new RowStore();
      const first = deferred();
      store.beforeDelete = (ids) => (ids[0] === 1 ? first.promise : Promise.resolve());
      const done = deleteOpRows(asAdapter(store), [1, 2, 3], () => undefined);
      await settle();
      expect(store.deletedIds()).toEqual([[1]]);
      first.resolve();
      await done;
      expect(store.deletedIds()).toEqual([[1], [2], [3]]);
    });

    it('one failing row does not keep the others; only the ids of resolved calls are reported', async () => {
      const store = new RowStore();
      for (const id of [1, 2, 3]) store.seed(id);
      store.beforeDelete = (ids) => (ids[0] === 2 ? failing() : passing());
      const reported: number[][] = [];
      await expect(
        deleteOpRows(asAdapter(store), [1, 2, 3], (ids) => reported.push(ids)),
      ).rejects.toThrow('storage refuses');
      expect(store.ids()).toEqual([2]);
      expect(reported).toEqual([[1], [3]]);
    });

    it('a rejected deleteOps reports nothing', async () => {
      const store = new BatchRowStore();
      store.beforeDelete = failing;
      const reported: number[][] = [];
      await expect(
        deleteOpRows(asAdapter(store), [1, 2], (ids) => reported.push(ids)),
      ).rejects.toThrow('storage refuses');
      expect(reported).toEqual([]);
    });

    it('an adapter without deleteOp rejects and does not throw', async () => {
      const call = () => deleteOpRows({} as IStorageAdapter, [1], () => undefined);
      let result: Promise<void> | undefined;
      expect(() => (result = call())).not.toThrow();
      await expect(result).rejects.toThrow(TypeError);
    });
  });
});
