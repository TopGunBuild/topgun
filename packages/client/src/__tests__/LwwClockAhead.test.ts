import { LWWMap, deserialize, serialize } from '@topgunbuild/core';
import type { LWWRecord } from '@topgunbuild/core';
import { SyncEngine } from '../SyncEngine';
import type { SyncEngineConfig } from '../SyncEngine';
import type { IStorageAdapter, OpLogEntry, StorageMutation } from '../IStorageAdapter';
import { NullConnectionProvider } from '../connection/NullConnectionProvider';
import { setClockOffset } from './helpers/participantClock';

/**
 * The server orders LWW writes by arrival: it re-stamps each client PUT with
 * its own HLC and keeps the last one to arrive. It then broadcasts the winner,
 * with the server stamp, to every client except the writer.
 *
 * A device whose clock runs ahead of the server stamps its optimistic write
 * with that clock. When another device's write arrives at the server later and
 * wins, the broadcast reaches the fast device carrying a server stamp that is
 * still behind the fast device's own stamp. This suite checks that the fast
 * device nevertheless ends on the server's winner instead of keeping its own
 * losing write as synced.
 */

const MAP = 'items';
const KEY = 'k';
const HOUR = 60 * 60 * 1000;

class MemoryStorage implements IStorageAdapter {
  kv = new Map<string, unknown>();
  /** The op log an earlier session left; a promise holds the load until it settles. */
  pendingOps: OpLogEntry[] | Promise<OpLogEntry[]> = [];
  nextId = 1;
  async initialize(): Promise<void> {}
  async close(): Promise<void> {}
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the adapter returns stored values of any shape
  async get(key: string): Promise<any> {
    return this.kv.get(key);
  }
  async put(key: string, value: unknown): Promise<void> {
    this.kv.set(key, value);
  }
  async remove(key: string): Promise<void> {
    this.kv.delete(key);
  }
  async getMeta(): Promise<undefined> {
    return undefined;
  }
  async setMeta(): Promise<void> {}
  async batchPut(entries: Map<string, unknown>): Promise<void> {
    for (const [k, v] of entries) this.kv.set(k, v);
  }
  async appendOpLog(): Promise<number> {
    return this.nextId++;
  }
  async getPendingOps(): Promise<OpLogEntry[]> {
    return this.pendingOps;
  }
  async markOpsSynced(): Promise<void> {}
  async deleteOp(): Promise<void> {}
  /** Awaited inside `commitWrite`; a rejection fails the commit. */
  commitHook?: () => Promise<void>;
  async commitWrite(mutations: StorageMutation[]): Promise<number> {
    if (this.commitHook) await this.commitHook();
    for (const m of mutations) {
      if (m.store !== 'kv') continue;
      if (m.type === 'remove') this.kv.delete(m.key);
      else this.kv.set(m.key, m.value);
    }
    return this.nextId++;
  }
  async getAllKeys(): Promise<string[]> {
    return Array.from(this.kv.keys());
  }
  async getAllMetaKeys(): Promise<string[]> {
    return [];
  }
}

const settle = async (rounds = 5) => {
  for (let i = 0; i < rounds; i++) await new Promise((r) => setTimeout(r, 0));
};

describe('LWW write from a device whose clock is ahead of the server', () => {
  let engine: SyncEngine;
  let storage: MemoryStorage;
  let map: LWWMap<string, string>;
  const realNow = Date.now.bind(Date);

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the test drives the engine's private message handlers
  const priv = () => engine as any;

  /** Device A writes the way TopGunClient's LWW map wrapper does. */
  const localPut = async (value: string) => {
    const record = map.set(KEY, value); // optimistic apply, stamped by A's clock
    await engine.recordOperation(MAP, 'PUT', KEY, { record, timestamp: record.timestamp }, [
      { store: 'kv', type: 'put', key: `${MAP}:${KEY}`, value: record },
    ]);
    return record;
  };

  /** The server accepts the op (OP_ACK with a per-op result). */
  const ackAll = () => {
    const results = priv().opLog.map((op: { id: string }) => ({
      opId: op.id,
      success: true,
      achievedLevel: 'APPLIED',
    }));
    priv().handleOpAck({
      type: 'OP_ACK',
      payload: { lastId: results[results.length - 1].opId, achievedLevel: 'APPLIED', results },
    });
  };

  /** The server broadcasts another device's winning write with its own stamp. */
  const serverBroadcast = (value: string, serverMillis: number) => {
    const record: LWWRecord<string> = {
      value,
      timestamp: { millis: serverMillis, counter: 0, nodeId: 'server' },
    };
    return priv().handleServerEvent({
      type: 'SERVER_EVENT',
      payload: { mapName: MAP, eventType: 'PUT', key: KEY, record },
    });
  };

  const setUp = async (skewMs: number) => {
    jest.spyOn(Date, 'now').mockImplementation(() => realNow() + skewMs);
    storage = new MemoryStorage();
    engine = new SyncEngine({
      nodeId: 'device-a',
      connectionProvider: new NullConnectionProvider(),
      storageAdapter: storage,
      heartbeat: { enabled: false },
    });
    await settle();
    map = new LWWMap<string, string>(engine.getHLC());
    engine.registerMap(MAP, map);
  };

  afterEach(() => {
    engine.close();
    jest.restoreAllMocks();
  });

  /**
   * Timeline in server time T:
   *   T+0      A's PUT "A" arrives; server stamps it T+0 and acks A.
   *   T+50ms   B's PUT "B" arrives; server stamps it T+50ms and keeps "B".
   *            Server broadcasts "B" (stamp T+50ms) to A.
   * A's own stamp for "A" is T+1h, so a plain HLC comparison on A rejects "B".
   */
  const runScenario = async (skewMs: number) => {
    await setUp(skewMs);
    const serverT0 = realNow();

    const mine = await localPut('A');
    expect(mine.timestamp.millis).toBeGreaterThanOrEqual(serverT0 + skewMs);
    ackAll();
    expect(engine.getRecordSyncStateTracker().get(MAP, KEY)).toBe('synced');

    await serverBroadcast('B', serverT0 + 50);
    await settle();
  };

  it('control: with a correct clock, A ends on the server winner', async () => {
    await runScenario(0);

    expect(map.get(KEY)).toBe('B');
    expect((storage.kv.get(`${MAP}:${KEY}`) as LWWRecord<string>).value).toBe('B');
  });

  it('with a clock one hour ahead, A ends on the server winner and is not left as a synced loser', async () => {
    await runScenario(HOUR);

    // The server and every other device hold "B".
    expect(map.get(KEY)).toBe('B');
    // Disk too, so a reload does not bring "A" back.
    expect((storage.kv.get(`${MAP}:${KEY}`) as LWWRecord<string>).value).toBe('B');
    // And the key is not reported as synced while holding the losing value.
    const state = engine.getRecordSyncStateTracker().get(MAP, KEY);
    expect({ state, value: map.get(KEY) }).not.toEqual({ state: 'synced', value: 'A' });
  });
});

/**
 * The client against a scripted server, whose stamps are the only order
 * (TG-KEY-001): frames are recorded as sent, acks are the server's normal
 * aggregated shape (`lastId`, `stamps`, no `results`), events carry the
 * server's stamp. Each arm ends on the value the scripted server holds, in
 * memory and in storage (TG-LWW-002).
 */
describe('LWW client against server stamps, whatever its clock', () => {
  let engine: SyncEngine;
  let storage: MemoryStorage;
  let map: LWWMap<string, string>;
  let T: number;

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the test drives the engine's private message handlers
  const priv = () => engine as any;

  const setUp = async (
    offsetMs: number,
    earlierOps: OpLogEntry[] | Promise<OpLogEntry[]> = [],
    backpressure?: { strategy: 'drop-oldest'; maxPendingOps: number },
  ) => {
    storage = new MemoryStorage();
    storage.pendingOps = earlierOps;
    engine = new SyncEngine({
      nodeId: 'device',
      connectionProvider: new NullConnectionProvider(),
      storageAdapter: storage,
      heartbeat: { enabled: false },
      ...(backpressure ? { backpressure } : {}),
    });
    setClockOffset(engine, offsetMs);
    await settle();
    map = new LWWMap<string, string>(engine.getHLC());
    engine.registerMap(MAP, map);
    T = Date.now();
  };

  afterEach(() => {
    engine.close();
  });

  const put = (value: string) => {
    const record = map.set(KEY, value);
    return engine.recordOperation(MAP, 'PUT', KEY, { record, timestamp: record.timestamp }, [
      { store: 'kv', type: 'put', key: `${MAP}:${KEY}`, value: record },
    ]);
  };
  const remove = () => {
    const record = map.remove(KEY);
    return engine.recordOperation(MAP, 'REMOVE', KEY, { record, timestamp: record.timestamp }, [
      { store: 'kv', type: 'put', key: `${MAP}:${KEY}`, value: record },
    ]);
  };
  /** A frame carrying these ops left on the current connection. */
  const send = (...ids: string[]) => priv().recordSentBatch(ids);
  const stamp = (opId: string, millis: number) => ({ opId, millis, counter: 0, nodeId: 'server' });
  const ack = (lastId: string, stamps: ReturnType<typeof stamp>[] = []) =>
    priv().handleOpAck({
      type: 'OP_ACK',
      payload: { lastId, achievedLevel: 'APPLIED', ...(stamps.length > 0 ? { stamps } : {}) },
    });
  const serverRecord = (value: string, millis: number): LWWRecord<string> => ({
    value,
    timestamp: { millis, counter: 0, nodeId: 'server' },
  });
  const event = (value: string, millis: number) =>
    priv().handleServerEvent({
      type: 'SERVER_EVENT',
      payload: { mapName: MAP, eventType: 'PUT', key: KEY, record: serverRecord(value, millis) },
    });
  const removeEvent = () =>
    priv().handleServerEvent({
      type: 'SERVER_EVENT',
      payload: { mapName: MAP, eventType: 'REMOVE', key: KEY },
    });
  /** A Merkle walk answers the key's bucket with the server's record. */
  const leaf = (value: string, millis: number) =>
    priv().merkleSyncHandler.handleSyncRespLeaf({
      mapName: MAP,
      records: [{ key: KEY, record: serverRecord(value, millis) }],
    });
  const reject = (opId: string) =>
    priv().handleOpRejected({
      type: 'OP_REJECTED',
      payload: { opId, reason: 'refused', permanent: true },
    });

  /** Memory and storage hold the server's value (`undefined`: removed). */
  const expectEnd = async (value: string | undefined) => {
    await settle();
    expect(map.get(KEY)).toBe(value);
    const stored = storage.kv.get(`${MAP}:${KEY}`) as LWWRecord<string> | undefined;
    expect(stored?.value ?? undefined).toBe(value);
    const state = engine.getRecordSyncStateTracker().get(MAP, KEY);
    if (state === 'synced') expect(map.get(KEY)).toBe(value);
  };

  it('−1 h: pending write not overwritten by an older event', async () => {
    await setUp(-HOUR);
    const x = await put('X');
    send(x);
    // The server applied E before X: E's stamp is below X's server stamp but
    // above the device's own (an hour behind).
    await event('E', T);
    await settle();
    expect(map.get(KEY)).toBe('X');
    expect((storage.kv.get(`${MAP}:${KEY}`) as LWWRecord<string>).value).toBe('X');

    ack(x, [stamp(x, T + 10)]);
    await expectEnd('X');
    expect(map.getRecord(KEY)?.timestamp.millis).toBe(T + 10);
  });

  it('+1 h: event of a write applied after the pending op wins at its ack', async () => {
    await setUp(HOUR);
    const x = await put('X');
    send(x);
    await event('E', T + 20);
    ack(x, [stamp(x, T + 10)]);
    await expectEnd('E');
  });

  it.each([
    ['+1 h', HOUR],
    ['−1 h', -HOUR],
  ])('%s: older event after the ack does not win', async (_label, offset) => {
    await setUp(offset);
    const x = await put('X');
    send(x);
    ack(x, [stamp(x, T + 10)]);
    // E was applied before X; its event reaches the device after X's ack.
    await event('E', T);
    await expectEnd('X');
    // The writer's leaf equals the server's: same record under the same stamp.
    const server = new LWWMap<string, string>(engine.getHLC());
    server.merge(KEY, serverRecord('X', T + 10));
    expect(map.getMerkleTree().getRootHash()).toBe(server.getMerkleTree().getRootHash());
  });

  it('−1 h: walk leaf of a write applied after the pending op is held, then wins at its ack', async () => {
    await setUp(-HOUR);
    const x = await put('X');
    send(x);
    await leaf('E', T + 20);
    await settle();
    expect(map.get(KEY)).toBe('X');
    expect((storage.kv.get(`${MAP}:${KEY}`) as LWWRecord<string>).value).toBe('X');

    ack(x, [stamp(x, T + 10)]);
    await expectEnd('E');
  });

  it('+1 h: walk leaf below the device clock is adopted for a key acked with no stamp', async () => {
    await setUp(HOUR);
    const x = await put('X');
    send(x);
    ack(x);
    await settle();
    await leaf('E', T);
    await expectEnd('E');
  });

  it("an earlier session's op is the key's latest local op after a REMOVE event", async () => {
    const offset = HOUR;
    const mine: LWWRecord<string> = {
      value: 'X',
      timestamp: { millis: Date.now() + offset, counter: 0, nodeId: 'device' },
    };
    await setUp(offset, [
      {
        id: 1,
        mapName: MAP,
        opType: 'PUT',
        key: KEY,
        record: mine,
        timestamp: mine.timestamp,
        synced: 0,
      } as unknown as OpLogEntry,
    ]);
    storage.kv.set(`${MAP}:${KEY}`, mine);
    map.merge(KEY, mine);
    send('1');
    // The server applied R, then X: R's event arrives while X is pending.
    await removeEvent();
    ack('1', [stamp('1', T + 10)]);
    await expectEnd('X');
    expect(map.getRecord(KEY)?.timestamp.millis).toBe(T + 10);
    expect((storage.kv.get(`${MAP}:${KEY}`) as LWWRecord<string>).timestamp.millis).toBe(T + 10);
  });

  /** A pending PUT of the key that an earlier session left in the op log. */
  const earlierPut = (id: number | string, value: string, millis: number) =>
    ({
      id,
      mapName: MAP,
      opType: 'PUT',
      key: KEY,
      record: { value, timestamp: { millis, counter: 0, nodeId: 'device' } },
      timestamp: { millis, counter: 0, nodeId: 'device' },
      synced: 0,
    }) as unknown as OpLogEntry;

  it.each([
    ['in row-id order', [0, 1]],
    ['in reverse row-id order', [1, 0]],
  ])(
    "two earlier-session ops of one key, read %s: the later one's record wins after a REMOVE event",
    async (_label, order) => {
      const at = Date.now() + HOUR;
      const ops = [earlierPut(1, 'X1', at), earlierPut(2, 'X2', at + 1)];
      await setUp(
        HOUR,
        order.map((i) => ops[i]),
      );
      const mine = (ops[1] as unknown as { record: LWWRecord<string> }).record;
      storage.kv.set(`${MAP}:${KEY}`, mine);
      map.merge(KEY, mine);
      send('1', '2');
      // The server applied X1, R, X2: R's event arrives while both are pending.
      await removeEvent();
      ack('2', [stamp('1', T + 10), stamp('2', T + 20)]);
      await expectEnd('X2');
      expect(map.getRecord(KEY)?.timestamp.millis).toBe(T + 20);
    },
  );

  it('two earlier-session ops of one key whose ids cannot be ordered: neither is placed after a REMOVE event', async () => {
    const at = Date.now() + HOUR;
    const ops = [earlierPut(1, 'X1', at), earlierPut('b', 'X2', at + 1)];
    await setUp(HOUR, ops);
    const mine = (ops[1] as unknown as { record: LWWRecord<string> }).record;
    storage.kv.set(`${MAP}:${KEY}`, mine);
    map.merge(KEY, mine);
    send('1', 'b');
    await removeEvent();
    ack('b', [stamp('1', T + 10), stamp('b', T + 20)]);
    await expectEnd('X2');
    expect(map.getRecord(KEY)?.timestamp.nodeId).toBe('device');
  });

  it("a write committed while the op log is read stays the key's latest local op", async () => {
    let read!: (ops: OpLogEntry[]) => void;
    await setUp(HOUR, new Promise<OpLogEntry[]>((resolve) => (read = resolve)));
    storage.nextId = 2;
    await put('Y');
    read([earlierPut(1, 'X', Date.now() + HOUR)]);
    await settle();
    send('1');
    // Whether the server applied the restored op before or after R is unknown,
    // and a newer write of the key is still in storage: nothing is adopted.
    await removeEvent();
    ack('1', [stamp('1', T + 10)]);
    await expectEnd('Y');
    expect(map.getRecord(KEY)?.timestamp.nodeId).toBe('device');
    // The newer write is still pending, and is acknowledged with no stamp: the key
    // is unconfirmed, and a server record below the device's own stamp is adopted.
    send('2');
    ack('2');
    await leaf('E', T);
    await expectEnd('E');
  });

  it('a write committed while the op log is read, and read with it, stays its latest local op', async () => {
    let read!: (ops: OpLogEntry[]) => void;
    await setUp(HOUR, new Promise<OpLogEntry[]>((resolve) => (read = resolve)));
    storage.nextId = 2;
    await put('Y');
    const mine = map.getRecord(KEY) as LWWRecord<string>;
    // The read began after the write's commit, so its row is among the ops read.
    read([
      earlierPut(1, 'X', mine.timestamp.millis - 1),
      { ...earlierPut(2, 'Y', 0), record: mine, timestamp: mine.timestamp },
    ]);
    await settle();
    send('1', '2');
    await removeEvent();
    ack('2', [stamp('1', T + 10), stamp('2', T + 20)]);
    await expectEnd('Y');
    expect(map.getRecord(KEY)?.timestamp.millis).toBe(T + 20);
  });

  it("an earlier session's op of a map not opened is stored under the server's stamp at its ack", async () => {
    const offset = HOUR;
    const mine: LWWRecord<string> = {
      value: 'X',
      timestamp: { millis: Date.now() + offset, counter: 0, nodeId: 'device' },
    };
    await setUp(offset, [
      {
        id: 1,
        mapName: 'other',
        opType: 'PUT',
        key: KEY,
        record: mine,
        timestamp: mine.timestamp,
        synced: 0,
      } as unknown as OpLogEntry,
    ]);
    storage.kv.set(`other:${KEY}`, mine);
    send('1');
    ack('1', [stamp('1', T + 10)]);
    await settle();
    expect(storage.kv.get(`other:${KEY}`)).toEqual(serverRecord('X', T + 10));
  });

  describe('a pending op dropped by back-pressure settles its key', () => {
    /** A write of another key, which drops the oldest pending op. */
    const putOther = () => {
      const record = map.set('j', 'J');
      return engine.recordOperation(MAP, 'PUT', 'j', { record, timestamp: record.timestamp }, [
        { store: 'kv', type: 'put', key: `${MAP}:j`, value: record },
      ]);
    };

    it('on the server record held while it was pending', async () => {
      await setUp(HOUR, [], { strategy: 'drop-oldest', maxPendingOps: 1 });
      const x = await put('X');
      send(x);
      await event('E', T);
      await putOther();
      await expectEnd('E');
      // Only the other key's op is still in the op log.
      expect(priv().lwwLatestOp.size).toBe(1);
    });

    it('unconfirmed with nothing held: the next server record is adopted', async () => {
      await setUp(HOUR, [], { strategy: 'drop-oldest', maxPendingOps: 1 });
      const x = await put('X');
      send(x);
      await putOther();
      await leaf('E', T);
      await expectEnd('E');
    });

    it('not while a newer op of the key is still pending: it ends on that op at its ack', async () => {
      await setUp(-HOUR, [], { strategy: 'drop-oldest', maxPendingOps: 2 });
      const x1 = await put('X1');
      send(x1);
      const x2 = await put('X2');
      send(x2);
      await event('E', T);
      // Drops X1; X2 still holds the key.
      await putOther();
      await settle();
      expect(map.get(KEY)).toBe('X2');
      ack(x2, [stamp(x2, T + 10)]);
      await expectEnd('X2');
      expect(map.getRecord(KEY)?.timestamp.millis).toBe(T + 10);
      expect((storage.kv.get(`${MAP}:${KEY}`) as LWWRecord<string>).timestamp).toEqual(
        serverRecord('X2', T + 10).timestamp,
      );
    });
  });

  it('two ops on one key applied by the server in reverse order', async () => {
    await setUp(HOUR);
    const x1 = await put('X1');
    send(x1);
    const x2 = await put('X2');
    send(x2);
    // The server applied X2 first, then X1: X1 is its winner.
    ack(x2, [stamp(x2, T + 10)]);
    ack(x1, [stamp(x1, T + 20)]);
    await expectEnd('X1');
  });

  it("pending REMOVE, server applies X, E, R, both events before X's results-less ack → client ends removed", async () => {
    await setUp(0);
    const x = await remove();
    send(x);
    await event('E', T + 20);
    await removeEvent();
    ack(x, [stamp(x, T + 10)]);
    await expectEnd(undefined);
  });

  it('X1 PUT acked, X2 REMOVE pending, foreign R applied, X2 permanently refused → client ends removed', async () => {
    await setUp(0);
    const x1 = await put('X1');
    send(x1);
    const x2 = await remove();
    send(x2);
    ack(x1, [stamp(x1, T + 10)]);
    await removeEvent();
    reject(x2);
    await expectEnd(undefined);
  });

  it.each([
    ['before', true],
    ['after', false],
  ])(
    "server applies X2, X1, R, acks X1 then X2, R's event %s X1's ack → ends on X2's tombstone",
    async (_label, removeFirst) => {
      await setUp(HOUR);
      const x1 = await put('X1');
      send(x1);
      const x2 = await remove();
      send(x2);
      if (removeFirst) await removeEvent();
      ack(x1, [stamp(x1, T + 20)]);
      if (!removeFirst) await removeEvent();
      ack(x2, [stamp(x2, T + 10)]);
      await expectEnd(undefined);
    },
  );

  it('held winner during a `recordOperation` whose commit fails is adopted', async () => {
    await setUp(HOUR);
    let failCommit!: (err: Error) => void;
    storage.commitHook = () =>
      new Promise<void>((_resolve, rejectCommit) => {
        failCommit = rejectCommit;
      });
    const written = put('X').catch(() => undefined);
    await settle();
    await event('E', T + 10);
    expect(map.get(KEY)).toBe('X');
    failCommit(new Error('commit failed'));
    await written;
    await expectEnd('E');
  });

  it('refused PUT ends on the held winner', async () => {
    await setUp(HOUR);
    const x = await put('X');
    send(x);
    await event('E', T + 10);
    reject(x);
    await expectEnd('E');
  });

  it('old-connection held record not adopted at a replayed ack', async () => {
    await setUp(-HOUR);
    const x = await put('X');
    send(x);
    // Held on the old connection; the server applies X after E there, and
    // the ack is lost with the connection.
    await event('E', T + 5);
    priv().handleConnectionLost();
    send(x);
    // The resend is a replay (TG-SYNC-005): acknowledged with no stamp.
    ack(x);
    await expectEnd('X');
  });

  it("replayed copy's stampless ack before the original's stamped ack", async () => {
    await setUp(-HOUR);
    const x = await put('X');
    send(x);
    await event('E', T + 5);
    send(x); // the resend, in a second frame on the same connection
    ack(x); // the resend's answer: a replay, no stamp
    ack(x, [stamp(x, T + 10)]); // the original's answer, late
    await expectEnd('X');
  });

  it('NO_AUTH double apply with an interleaved foreign write', async () => {
    await setUp(-HOUR);
    const x = await put('X');
    send(x);
    send(x);
    ack(x, [stamp(x, T + 10)]);
    await event('W', T + 20);
    ack(x, [stamp(x, T + 30)]); // the second apply of the resend, late
    await expectEnd('X');
  });
});

/**
 * `resetConnection()` is a lost connection: what the old socket left behind must
 * not reach the new one (TG-LWW-002).
 */
describe('resetConnection() with a write pending', () => {
  let engine: SyncEngine;
  let storage: MemoryStorage;
  let map: LWWMap<string, string>;
  /** The frames the current socket was handed; a new one starts empty. */
  let sent: Array<{ type: string; payload: { ops: Array<{ id: string }> } }>;
  let listeners: Map<string, (...args: unknown[]) => void>;

  const say = async (message: unknown) => {
    listeners.get('message')!('node', new Uint8Array(serialize(message)).buffer);
    await settle();
  };
  /** The provider's socket opens. */
  const open = async () => {
    sent = [];
    listeners.get('connected')!('node');
    await settle();
  };
  const sentOps = () =>
    sent.filter((m) => m.type === 'OP_BATCH').flatMap((m) => m.payload.ops.map((op) => op.id));

  const setUp = async () => {
    storage = new MemoryStorage();
    listeners = new Map();
    sent = [];
    const provider = {
      connect: async () => undefined,
      getConnection: () => undefined,
      getAnyConnection: () => undefined,
      isConnected: () => true,
      getConnectedNodes: () => ['node'],
      on: (event: string, handler: (...args: unknown[]) => void) => listeners.set(event, handler),
      off: () => undefined,
      send: (data: Uint8Array) => void sent.push(deserialize(data)),
      forceReconnect: () => undefined,
      close: async () => undefined,
      transport: 'websocket',
    };
    engine = new SyncEngine({
      nodeId: 'device',
      connectionProvider: provider as unknown as SyncEngineConfig['connectionProvider'],
      storageAdapter: storage,
      heartbeat: { enabled: false },
    });
    // The device's clock is an hour behind: the older foreign record has the larger stamp.
    setClockOffset(engine, -HOUR);
    await settle();
    map = new LWWMap<string, string>(engine.getHLC());
    engine.registerMap(MAP, map);
  };

  afterEach(() => {
    engine.close();
  });

  it('the write goes out at the first admission and is not replaced by an older held record', async () => {
    await setUp();
    await open();
    await say({ type: 'AUTH_ACK' });
    const record = map.set(KEY, 'W');
    const id = await engine.recordOperation(
      MAP,
      'PUT',
      KEY,
      { record, timestamp: record.timestamp },
      [{ store: 'kv', type: 'put', key: `${MAP}:${KEY}`, value: record }],
    );
    expect(sentOps()).toEqual([id]);
    // The server applied F, then W; W's ack is lost with the connection.
    const T = Date.now();
    await say({
      type: 'SERVER_EVENT',
      payload: {
        mapName: MAP,
        eventType: 'PUT',
        key: KEY,
        record: { value: 'F', timestamp: { millis: T, counter: 0, nodeId: 'server' } },
      },
    });
    expect(map.get(KEY)).toBe('W');

    engine.resetConnection();
    await open();
    await say({ type: 'AUTH_ACK' });
    expect(sentOps()).toEqual([id]);
    await say({
      type: 'OP_ACK',
      payload: {
        lastId: id,
        achievedLevel: 'APPLIED',
        replayStamps: [{ opId: id, millis: T + 10, counter: 0, nodeId: 'server' }],
      },
    });
    expect(engine.getPendingOpsCount()).toBe(0);
    expect(map.get(KEY)).toBe('W');
    expect((storage.kv.get(`${MAP}:${KEY}`) as LWWRecord<string>).value).toBe('W');
  });

  it('a handshake waiting for its token across the reset sends nothing on the new socket', async () => {
    await setUp();
    const answers: Array<(token: string) => void> = [];
    engine.setTokenProvider(() => new Promise((resolve) => answers.push(resolve)));
    await open();
    expect(answers).toHaveLength(1);
    engine.resetConnection();
    await open();
    expect(answers).toHaveLength(2);
    answers[0]('token of the old socket');
    await settle();
    expect(sent).toEqual([]);
    answers[1]('token of the new socket');
    await settle();
    expect(sent).toEqual([{ type: 'AUTH', token: 'token of the new socket' }]);
  });

  it('a sync start waiting for storage across the reset sends nothing on the new socket', async () => {
    await setUp();
    let answer!: () => void;
    const held = new Promise<void>((resolve) => (answer = resolve));
    const keys = jest.spyOn(storage, 'getAllMetaKeys').mockImplementationOnce(async () => {
      await held;
      return [];
    });
    engine.setAuthToken('token');
    await open();
    await say({ type: 'AUTH_ACK' });
    expect(keys).toHaveBeenCalledTimes(1);
    // The init of an LWW map does not wait for the listing; what waits is the rest.
    expect(sent.map((m) => m.type)).toEqual(['AUTH', 'SYNC_INIT']);

    engine.resetConnection();
    await open();
    answer();
    await settle();
    expect(sent.map((m) => m.type)).toEqual(['AUTH']);
    await say({ type: 'AUTH_ACK' });
    expect(sent.map((m) => m.type)).toEqual(['AUTH', 'SYNC_INIT']);
  });

  it('the sync state of a record and the refusal listeners go on after the reset', async () => {
    await setUp();
    await open();
    await say({ type: 'AUTH_ACK' });
    const write = (key: string) => {
      const record = map.set(key, 'v');
      return engine.recordOperation(MAP, 'PUT', key, { record, timestamp: record.timestamp });
    };
    const refuse = (opId: string) =>
      say({
        type: 'OP_REJECTED',
        payload: { opId, reason: 'refused', code: 403, permanent: true },
      });
    const tracker = engine.getRecordSyncStateTracker();
    const refused: string[] = [];
    engine.onWriteRejected(({ key }) => refused.push(key!));
    const changes: unknown[] = [];
    tracker.onChange(MAP, (states) => changes.push(states.get('before')));
    const before = await write('before');
    expect(tracker.get(MAP, 'before')).toBe('pending');

    engine.resetConnection();
    expect(tracker.get(MAP, 'before')).toBe('local-only');
    await open();
    await say({ type: 'AUTH_ACK' });
    expect(tracker.get(MAP, 'before')).toBe('pending');
    const after = await write('after');
    expect(tracker.get(MAP, 'after')).toBe('pending');
    await refuse(before);
    await refuse(after);
    expect([tracker.get(MAP, 'before'), tracker.get(MAP, 'after')]).toEqual([
      'conflicted',
      'conflicted',
    ]);
    expect(refused).toEqual(['before', 'after']);
    expect([...new Set(changes)]).toEqual(['pending', 'local-only', 'conflicted']);
  });

  it('close() ends both, and tells no listener of it', async () => {
    await setUp();
    await open();
    await say({ type: 'AUTH_ACK' });
    const record = map.set(KEY, 'v');
    await engine.recordOperation(MAP, 'PUT', KEY, { record, timestamp: record.timestamp });
    const tracker = engine.getRecordSyncStateTracker();
    const listener = jest.fn();
    engine.onWriteRejected(listener);
    tracker.onChange(MAP, listener);
    engine.close();
    expect(tracker.get(MAP, KEY)).toBe('synced');
    await say({
      type: 'OP_REJECTED',
      payload: { opId: '1', reason: 'refused', code: 403, permanent: true },
    });
    expect(listener).not.toHaveBeenCalled();
  });
});
