import { LWWMap } from '@topgunbuild/core';
import type { LWWRecord } from '@topgunbuild/core';
import { SyncEngine } from '../SyncEngine';
import type { IStorageAdapter, OpLogEntry, StorageMutation } from '../IStorageAdapter';
import { NullConnectionProvider } from '../connection/NullConnectionProvider';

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
  private nextId = 1;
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
    return [];
  }
  async markOpsSynced(): Promise<void> {}
  async deleteOp(): Promise<void> {}
  async commitWrite(mutations: StorageMutation[]): Promise<number> {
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
