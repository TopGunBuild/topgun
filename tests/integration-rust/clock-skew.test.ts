/**
 * Integration: clients whose clocks disagree with the server converge on the
 * server's values (TG-LWW-002).
 *
 * Three real clients share one server: one whose clock runs an hour ahead, one
 * an hour behind, one on time. Only each client's own HLC is skewed
 * (`setClockOffset`); the process's `Date.now()` is not, so timers, heartbeats
 * and token checks run on the real clock, as they would on the device.
 *
 * The server orders LWW writes by arrival, so the value of a key is the value
 * of the last write to reach it. After every scenario each client must hold
 * that value in memory and in storage, report a record `synced` only with that
 * value, and agree with what a fresh on-time client reads from the server.
 *
 * Runs the release binary named by RUST_SERVER_BINARY. Waits poll with a
 * ceiling, never a fixed sleep.
 */

import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

import { TopGunClient, SyncState } from '@topgunbuild/client';

import { setClockOffset } from '../../packages/client/src/__tests__/helpers/participantClock';
import { MerkleSyncHandler } from '../../packages/client/src/sync/MerkleSyncHandler';
import { WebSocketManager } from '../../packages/client/src/sync/WebSocketManager';
import { createTestToken, MemoryStorageAdapter } from './helpers';
import { spawnBinary, sleep, SpawnedBinary } from './helpers/two-binary';

const HOUR = 60 * 60 * 1000;
const SIGNAL_TIMEOUT_MS = 15_000;
const STOP_TIMEOUT_MS = 40_000;
const TTL_MS = 4_000;

type Value = { v: string };
type StoredRecord = { value: unknown; timestamp: unknown; ttlMs?: number };

async function until(
  what: string,
  probe: () => boolean | Promise<boolean>,
  ceilingMs = SIGNAL_TIMEOUT_MS,
): Promise<void> {
  const deadline = Date.now() + ceilingMs;
  for (;;) {
    if (await probe()) return;
    if (Date.now() >= deadline) throw new Error(`${what}: not within ${ceilingMs} ms`);
    await sleep(50);
  }
}

/**
 * Polls like `until` but does not throw at the ceiling: the caller asserts on
 * the state it reached, so a failure shows the values rather than a timeout.
 */
async function settleOn(probe: () => boolean | Promise<boolean>, ceilingMs = SIGNAL_TIMEOUT_MS) {
  const deadline = Date.now() + ceilingMs;
  while (!(await probe()) && Date.now() < deadline) await sleep(50);
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- the tests reach into the client's engine
const engineOf = (client: TopGunClient): any => (client as any).syncEngine;

/** A record's value as a reader sees it: a tombstone (`null`) and no record are both absent. */
const valueOf = (record: { value: unknown } | undefined | null): unknown =>
  record?.value ?? undefined;

interface Participant {
  name: string;
  offsetMs: number;
  client: TopGunClient;
  storage: MemoryStorageAdapter;
}

describe('Integration: clients with skewed clocks converge on the server values', () => {
  let dir = '';
  let server: SpawnedBinary | null = null;
  let port = 0;
  const opened: TopGunClient[] = [];

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- outbound frames have no single static shape
  const sent: Array<{ on: unknown; msg: any }> = [];
  const roots: Array<{ on: unknown; mapName: string; done: Promise<void> }> = [];

  let ahead: Participant;
  let behind: Participant;
  let onTime: Participant;
  let all: Participant[];
  /** The ahead client's HLC readings, taken at the end of each scenario. */
  const aheadClock: number[] = [];

  let clientSeq = 0;
  const newClient = (storage: MemoryStorageAdapter, offsetMs: number): TopGunClient => {
    const token = createTestToken(`clock-skew-${clientSeq++}`, ['ADMIN']);
    const client = new TopGunClient({
      serverUrl: `ws://localhost:${port}/ws`,
      storage,
      auth: { getToken: () => Promise.resolve(token) },
      backoff: { initialDelayMs: 200, maxDelayMs: 400, jitter: true },
    });
    opened.push(client);
    // Before the first map or write, so every stamp this client mints is skewed.
    if (offsetMs !== 0) setClockOffset(client, offsetMs);
    return client;
  };

  const connected = (client: TopGunClient) =>
    until('client connects', () => client.getConnectionState() === SyncState.CONNECTED);

  const participant = async (name: string, offsetMs: number): Promise<Participant> => {
    const storage = new MemoryStorageAdapter();
    const client = newClient(storage, offsetMs);
    await client.start();
    await connected(client);
    return { name, offsetMs, client, storage };
  };

  /** A live query routes the map's SERVER_EVENTs to the client. */
  const subscribe = async (client: TopGunClient, mapName: string) => {
    const query = client.query(mapName, {});
    query.subscribe(() => undefined);
    await query.whenSettled();
  };

  const subscribeAll = async (mapName: string, or = false) => {
    for (const p of all) {
      if (or) p.client.getORMap<string, string>(mapName);
      else p.client.getMap<string, Value>(mapName);
      await subscribe(p.client, mapName);
    }
  };

  /**
   * Waits for the ack of the write just made. The op is counted as pending only
   * once its commit resolved, a few microtasks after the call, so a check in the
   * same turn would find nothing pending and not wait at all.
   */
  const acked = async (p: Participant, what: string) => {
    await sleep(0);
    await until(`${p.name}: ${what} acked`, () => p.client.getPendingOpsCount() === 0);
  };

  /** Writes and waits for the server's ack, which fixes the write's place in the server order. */
  const put = async (p: Participant, mapName: string, key: string, v: string, ttlMs?: number) => {
    p.client.getMap<string, Value>(mapName).set(key, { v }, ttlMs);
    await acked(p, `${mapName}/${key}=${v}`);
  };

  const remove = async (p: Participant, mapName: string, key: string) => {
    p.client.getMap<string, Value>(mapName).remove(key);
    await acked(p, `${mapName}/${key} remove`);
  };

  /**
   * Lets the next writer see the previous write first, as a user writing
   * after another device would. Without it, a client that compares its own
   * stamp with the server's loses a write made in the same millisecond as the
   * previous server stamp whatever its clock, and the arm would not isolate
   * the skew. Does not throw: a client that never sees it fails the
   * convergence check.
   */
  const sawWrite = (p: Participant, mapName: string, key: string, v: string) =>
    settleOn(
      () =>
        JSON.stringify(valueOf(p.client.getMap<string, Value>(mapName).getRecord(key))) ===
        JSON.stringify({ v }),
    );

  /** What a fresh on-time client reads from the server. */
  const freshRead = async (mapName: string, key: string): Promise<unknown> => {
    const client = newClient(new MemoryStorageAdapter(), 0);
    await client.start();
    await connected(client);
    const rows = await client.queryOnce<Value>(mapName, {});
    await client.close();
    const row = rows.find((r) => r._key === key);
    return row ? { v: row.v } : undefined;
  };

  /** One client's view of a key: memory, storage and record sync state. */
  const viewOf = async (p: Participant, mapName: string, key: string) => ({
    memory: valueOf(p.client.getMap<string, Value>(mapName).getRecord(key)),
    storage: valueOf(await p.storage.get(`${mapName}:${key}`)),
    state: p.client.getRecordSyncStateTracker().get(mapName, key),
  });

  /**
   * The convergence check: for every client, memory value = storage value =
   * the value a fresh on-time client reads, and a record reported `synced`
   * holds that value.
   */
  const expectConverged = async (mapName: string, key: string, expected: Value | undefined) => {
    expect(await freshRead(mapName, key)).toEqual(expected);
    const holds = async (p: Participant) => {
      const view = await viewOf(p, mapName, key);
      return (
        JSON.stringify(view.memory) === JSON.stringify(expected) &&
        JSON.stringify(view.storage) === JSON.stringify(expected)
      );
    };
    await settleOn(async () => (await Promise.all(all.map(holds))).every(Boolean));
    for (const p of all) {
      const view = await viewOf(p, mapName, key);
      expect({ client: p.name, memory: view.memory, storage: view.storage }).toEqual({
        client: p.name,
        memory: expected,
        storage: expected,
      });
      if (view.state === 'synced') {
        expect({ client: p.name, synced: view.memory }).toEqual({
          client: p.name,
          synced: expected,
        });
      }
    }
  };

  beforeAll(async () => {
    const originalSend = WebSocketManager.prototype.sendMessage;
    jest.spyOn(WebSocketManager.prototype, 'sendMessage').mockImplementation(function (
      this: WebSocketManager,
      message,
      key,
    ) {
      sent.push({ on: this, msg: message });
      return originalSend.call(this, message, key);
    });
    const originalRoot = MerkleSyncHandler.prototype.handleSyncRespRoot;
    jest.spyOn(MerkleSyncHandler.prototype, 'handleSyncRespRoot').mockImplementation(function (
      this: MerkleSyncHandler,
      payload,
    ) {
      const done = originalRoot.call(this, payload);
      roots.push({ on: this, mapName: payload.mapName, done });
      return done;
    });

    const binary = process.env.RUST_SERVER_BINARY;
    if (!binary)
      throw new Error('RUST_SERVER_BINARY must point at a release build of topgun-server');
    dir = fs.mkdtempSync(path.join(os.tmpdir(), 'clock-skew-'));
    server = await spawnBinary({
      binaryPath: binary,
      label: 'clock-skew',
      env: {
        STORAGE_BACKEND: 'rocksdb',
        TOPGUN_DATA_DIR: path.join(dir, 'topgun-data'),
        TOPGUN_REDB_PATH: path.join(dir, 'topgun.redb'),
        TOPGUN_WAL_DIR: path.join(dir, 'wal'),
        TOPGUN_INDEX_PATH: path.join(dir, 'scalar_indexes.json'),
        TOPGUN_VECTOR_INDEX_PATH: path.join(dir, 'vector_indexes.json'),
      },
    });
    if (server.port === null) {
      throw new Error(`server did not start:\n${server.stderr()}\n${server.stdout()}`);
    }
    port = server.port;

    ahead = await participant('+1 h', HOUR);
    behind = await participant('-1 h', -HOUR);
    onTime = await participant('0', 0);
    all = [ahead, behind, onTime];
  });

  afterEach(() => {
    if (ahead) aheadClock.push(engineOf(ahead.client).getHLC().now().millis);
  });

  afterAll(async () => {
    for (const client of opened) await client.close();
    await server?.stop('SIGTERM', STOP_TIMEOUT_MS);
    if (dir) fs.rmSync(dir, { recursive: true, force: true });
    jest.restoreAllMocks();
  });

  describe('S1: LWW put conflict', () => {
    test('the +1 h write acked first, a 0-skew write later: every client ends on the later write', async () => {
      const MAP = 'skew_s1_ahead_first';
      await subscribeAll(MAP);
      await put(ahead, MAP, 'k', 'ahead');
      await sawWrite(onTime, MAP, 'k', 'ahead');
      await put(onTime, MAP, 'k', 'on-time');
      await expectConverged(MAP, 'k', { v: 'on-time' });
    });

    // The 0-skew client writes before it has seen the +1 h write: its stamp may
    // fall in the millisecond of the server's, and it still ends on its own
    // later write, because it settles on the server's stamps.
    test('the +1 h write acked first, a 0-skew write unaware of it: every client ends on the later write', async () => {
      const MAP = 'skew_s1_ahead_first_unseen';
      await subscribeAll(MAP);
      await put(ahead, MAP, 'k', 'ahead');
      await put(onTime, MAP, 'k', 'on-time');
      await expectConverged(MAP, 'k', { v: 'on-time' });
    });

    const orders: Array<[number, string, string, string]> = [
      [1, '+1 h', '-1 h', '0'],
      [2, '+1 h', '0', '-1 h'],
      [3, '-1 h', '+1 h', '0'],
      [4, '-1 h', '0', '+1 h'],
      [5, '0', '+1 h', '-1 h'],
      [6, '0', '-1 h', '+1 h'],
    ];
    test.each(orders)(
      'order %i: %s, then %s, then %s: the last to reach the server wins',
      async (n, ...order) => {
        const MAP = `skew_s1_order_${n}`;
        await subscribeAll(MAP);
        let previous: string | null = null;
        for (const name of order) {
          const writer = all.find((p) => p.name === name)!;
          if (previous !== null) await sawWrite(writer, MAP, 'k', previous);
          await put(writer, MAP, 'k', `by ${name}`);
          previous = `by ${name}`;
        }
        await expectConverged(MAP, 'k', { v: `by ${order[2]}` });
      },
    );
  });

  test('S2: a +1 h put removed by the -1 h client, then put again by +1 h, is visible everywhere', async () => {
    const MAP = 'skew_s2';
    await subscribeAll(MAP);
    await put(ahead, MAP, 'k', 'first');
    await until(
      'the -1 h client sees the put',
      () => valueOf(behind.client.getMap<string, Value>(MAP).getRecord('k')) !== undefined,
    );
    await remove(behind, MAP, 'k');
    await expectConverged(MAP, 'k', undefined);
    await put(ahead, MAP, 'k', 'second');
    await expectConverged(MAP, 'k', { v: 'second' });
  });

  test('S3: OR-Map adds by all three and a -1 h remove of the +1 h tag give equal tags and roots', async () => {
    const MAP = 'skew_s3';
    await subscribeAll(MAP, true);
    for (const p of all) {
      p.client.getORMap<string, string>(MAP).add('k', `by ${p.name}`);
      await acked(p, 'OR add');
    }
    const liveTags = (c: TopGunClient) =>
      c
        .getORMap<string, string>(MAP)
        .getRecords('k')
        .map((r) => `${r.value}@${r.tag}`)
        .sort();
    await until('the -1 h client holds all three adds', () => liveTags(behind.client).length === 3);
    behind.client.getORMap<string, string>(MAP).remove('k', 'by +1 h');
    await acked(behind, 'OR remove');

    const fresh = newClient(new MemoryStorageAdapter(), 0);
    fresh.getORMap<string, string>(MAP);
    await fresh.start();
    await connected(fresh);
    await settleOn(() =>
      [...all.map((p) => p.client), fresh].every(
        (c) =>
          liveTags(c).length === 2 &&
          JSON.stringify(liveTags(c)) === JSON.stringify(liveTags(fresh)),
      ),
    );
    const want = liveTags(fresh);
    expect(want.map((t) => t.split('@')[0])).toEqual(['by -1 h', 'by 0']);
    const freshRoot = fresh.getORMap(MAP).getMerkleTree().getRootHash();
    for (const p of all) {
      expect({ client: p.name, tags: liveTags(p.client) }).toEqual({ client: p.name, tags: want });
      expect({
        client: p.name,
        root: p.client.getORMap(MAP).getMerkleTree().getRootHash(),
      }).toEqual({
        client: p.name,
        root: freshRoot,
      });
    }
  });

  test('S4: a +1 h TTL write is stored alike everywhere and expires by the server clock', async () => {
    const MAP = 'skew_s4';
    await subscribeAll(MAP);
    // Every second a client removes what has expired by its own clock, and for the one an
    // hour ahead the record has at once: for that one, what it stored last is kept here.
    let lastOfAhead: StoredRecord | undefined;
    const { kv } = ahead.storage as unknown as { kv: Map<string, StoredRecord> };
    const set = kv.set.bind(kv);
    jest.spyOn(kv, 'set').mockImplementation((key, record) => {
      if (key === `${MAP}:k`) lastOfAhead = record;
      return set(key, record);
    });
    const storedBy = async (p: Participant): Promise<StoredRecord | undefined> =>
      p === ahead ? lastOfAhead : p.storage.get(`${MAP}:k`);
    await put(ahead, MAP, 'k', 'short-lived', TTL_MS);

    const fresh = newClient(new MemoryStorageAdapter(), 0);
    const freshMap = fresh.getMap<string, Value>(MAP);
    await fresh.start();
    await connected(fresh);
    await until(
      'the fresh client loads the TTL record',
      () => freshMap.getRecord('k') !== undefined,
    );
    const serverRecord = freshMap.getRecord('k')!;
    const stored = (r: StoredRecord | undefined) =>
      r && { value: r.value, timestamp: r.timestamp, ttlMs: r.ttlMs };

    // Local visibility on a skewed client is not asserted: the client decides
    // expiry by its own clock, the server by the server clock.
    await settleOn(async () => {
      const views = await Promise.all(all.map(storedBy));
      return views.every((r) => JSON.stringify(stored(r)) === JSON.stringify(stored(serverRecord)));
    });
    for (const p of all) {
      expect({ client: p.name, stored: stored(await storedBy(p)) }).toEqual({
        client: p.name,
        stored: stored(serverRecord),
      });
    }

    const expiresAt = serverRecord.timestamp.millis + TTL_MS;
    expect(Date.now()).toBeLessThan(expiresAt);
    expect(await freshRead(MAP, 'k')).toEqual({ v: 'short-lived' });
    await until('the server expiry passes', () => Date.now() > expiresAt + 100, TTL_MS + 1_000);
    expect(await freshRead(MAP, 'k')).toBeUndefined();
  });

  test('S5: live queries on every client show the server rows after convergence', async () => {
    const MAP = 'skew_s5';
    const live = new Map<string, Map<string, string>>();
    for (const p of all) {
      p.client.getMap<string, Value>(MAP);
      const query = p.client.query<Value>(MAP, {});
      query.subscribe((items) => {
        live.set(p.name, new Map(items.map((i) => [i._key, i.v])));
      });
      await query.whenSettled();
    }
    // Each key's last write is by a different client, after another client's write.
    const writes: Array<[Participant, string, string]> = [
      [ahead, 'a', 'ahead-a'],
      [behind, 'b', 'behind-b'],
      [onTime, 'c', 'on-time-c'],
      [onTime, 'a', 'on-time-a'],
      [ahead, 'b', 'ahead-b'],
      [behind, 'c', 'behind-c'],
    ];
    for (const [p, key, v] of writes) await put(p, MAP, key, v);
    const server: Record<string, string> = { a: 'on-time-a', b: 'ahead-b', c: 'behind-c' };

    const keys = Object.keys(server);
    const liveView = () =>
      Object.fromEntries(all.map((p) => [p.name, keys.map((key) => live.get(p.name)?.get(key))]));
    const wantLive = Object.fromEntries(all.map((p) => [p.name, keys.map((key) => server[key])]));
    await settleOn(() => JSON.stringify(liveView()) === JSON.stringify(wantLive));
    expect(liveView()).toEqual(wantLive);

    for (const key of Object.keys(server)) await expectConverged(MAP, key, { v: server[key] });

    // A query opened now on each client answers every row with the server's value.
    const rowsNow = await Promise.all(
      all.map(async (p) => {
        const items = await p.client.queryOnce<Value>(MAP, {});
        return [p.name, Object.fromEntries(items.map((i) => [i._key, i.v]))];
      }),
    );
    expect(Object.fromEntries(rowsNow)).toEqual(
      Object.fromEntries(all.map((p) => [p.name, server])),
    );
  });

  test('S6: offline +1 h write wins on reconnect, a later 0 write is adopted, and the roots agree', async () => {
    const MAP = 'skew_s6';
    await subscribeAll(MAP);
    await put(ahead, MAP, 'k', 'before');
    await expectConverged(MAP, 'k', { v: 'before' });

    // Hold the +1 h client down: its reconnects go to a closed port.
    const engine = engineOf(ahead.client);
    const provider = engine.webSocketManager.connectionProvider;
    const url = provider.url;
    provider.url = 'ws://localhost:1/ws';
    provider.forceReconnect();
    await until(
      'the +1 h client is offline',
      () => ahead.client.getConnectionState() !== SyncState.CONNECTED,
    );

    ahead.client.getMap<string, Value>(MAP).set('k', { v: 'offline' });
    await put(onTime, MAP, 'k', 'online');

    provider.url = url;
    provider.forceReconnect();
    await connected(ahead.client);
    await until('the offline write is acked', () => ahead.client.getPendingOpsCount() === 0);
    await expectConverged(MAP, 'k', { v: 'offline' });

    await put(onTime, MAP, 'k', 'again');
    await expectConverged(MAP, 'k', { v: 'again' });

    // An online write of its own: the ack's stamp is what the server stored.
    await put(ahead, MAP, 'own', 'ahead-own');
    await expectConverged(MAP, 'own', { v: 'ahead-own' });

    const fresh = newClient(new MemoryStorageAdapter(), 0);
    const freshMap = fresh.getMap<string, Value>(MAP);
    await fresh.start();
    await connected(fresh);
    await until(
      'the fresh client loads the map',
      () => freshMap.get('k')?.v === 'again' && freshMap.get('own')?.v === 'ahead-own',
    );
    const aheadMap = ahead.client.getMap<string, Value>(MAP);
    expect(aheadMap.getMerkleTree().getRootHash()).toBe(freshMap.getMerkleTree().getRootHash());

    // The next sync of this puts-only map walks nothing.
    const rootsBefore = roots.length;
    const sentBefore = sent.length;
    provider.forceReconnect();
    const answered = () =>
      roots
        .slice(rootsBefore)
        .filter((r) => r.on === engine.merkleSyncHandler && r.mapName === MAP);
    await until('the +1 h client gets its LWW root answered again', () => answered().length >= 1);
    await Promise.all(answered().map((r) => r.done));
    const walks = sent
      .slice(sentBefore)
      .filter((f) => f.on === engine.webSocketManager)
      .filter((f) => f.msg?.type === 'MERKLE_REQ_BUCKET' && f.msg?.payload?.mapName === MAP);
    expect(walks).toEqual([]);
    expect(aheadMap.getMerkleTree().getRootHash()).toBe(freshMap.getMerkleTree().getRootHash());
  });

  test('S7: the -1 h clock is past every server stamp it holds; the +1 h clock never went back', async () => {
    const MAPS = ['skew_s1_ahead_first', 'skew_s2', 'skew_s4', 'skew_s5', 'skew_s6'];
    let highest = 0;
    for (const mapName of MAPS) {
      const map = behind.client.getMap<string, Value>(mapName);
      for (const key of map.allKeys()) {
        highest = Math.max(highest, map.getRecord(key)?.timestamp.millis ?? 0);
      }
    }
    expect(highest).toBeGreaterThan(0);
    expect(engineOf(behind.client).getHLC().now().millis).toBeGreaterThanOrEqual(highest);

    const now = engineOf(ahead.client).getHLC().now().millis;
    const readings = [...aheadClock, now];
    for (let i = 1; i < readings.length; i++) {
      expect(readings[i]).toBeGreaterThanOrEqual(readings[i - 1]);
    }
    expect(now).toBeGreaterThanOrEqual(Date.now() + HOUR - 1_000);
  });
});
