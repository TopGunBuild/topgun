/**
 * What a client sends of its writes, in which frames and when (TG-SYNC-004 (f)): the
 * real client over a storage double and a scripted server, which ends a connection on a
 * message above 2 MiB as the real one does, and may apply the frames it holds in the
 * reverse of their arrival.
 */
import { deserialize, serialize } from '@topgunbuild/core';
import type { WriteRejection } from '@topgunbuild/core';
import { RecordSyncStateTracker } from '../RecordSyncState';
import type { SyncEngine, OpLogEntry } from '../SyncEngine';
import { TopGunClient } from '../TopGunClient';
import type { TopGunClientConfig } from '../TopGunClient';
import { logger } from '../utils/logger';
import { Disk, Storage } from './helpers/orMapHarness';
import { MESSAGE_LIMIT, Socket, startServer } from './helpers/scriptedServer';
import type { Message, Server } from './helpers/scriptedServer';

jest.mock('@topgunbuild/core', () => {
  const core = jest.requireActual('@topgunbuild/core');
  return { ...core, serialize: jest.fn(core.serialize) };
});

const KIB = 1024;
const FRAME_LIMIT = 128 * KIB;
const FRAME_OPS = 500;
const MAP = 'm';

let server: Server;

const stamp = (millis: number) => ({ millis, counter: 0, nodeId: 'earlier' });
const ORIGIN = 'a'.repeat(32);

const settle = () => jest.advanceTimersByTimeAsync(20);

describe('what a client sends of its writes', () => {
  const realWebSocket = globalThis.WebSocket;
  let disk: Disk;
  let clients: TopGunClient[];
  let rejections: WriteRejection[];

  beforeEach(() => {
    jest.useFakeTimers({ doNotFake: ['setImmediate', 'nextTick', 'queueMicrotask'] });
    server = startServer();
    globalThis.WebSocket = Socket as unknown as typeof WebSocket;
    disk = new Disk();
    clients = [];
    rejections = [];
  });

  afterEach(async () => {
    for (const client of clients) client.close();
    globalThis.WebSocket = realWebSocket;
    jest.useRealTimers();
    jest.restoreAllMocks();
  });

  /** Stores a write an earlier session left unsent. */
  function seed(key: string, value: unknown, id: number | string = disk.nextId, mapName = MAP) {
    const record = { value, timestamp: stamp(1_000 + Number(id) || 1) };
    disk.kv.set(`${mapName}:${key}`, record);
    disk.rows.set(id as number, {
      id,
      mapName,
      key,
      opType: 'PUT',
      record,
      timestamp: record.timestamp,
      synced: 0,
      opOrigin: ORIGIN,
    });
    if (typeof id === 'number') disk.nextId = Math.max(disk.nextId, id + 1);
  }

  const seedSmall = (count: number) => {
    for (let i = 0; i < count; i++) seed(`s${disk.nextId}`, 1);
  };

  function open(config: Partial<TopGunClientConfig> = {}): TopGunClient {
    const client = new TopGunClient({
      nodeId: 'device',
      storage: new Storage(disk),
      serverUrl: 'ws://server',
      backoff: { initialDelayMs: 5, maxDelayMs: 5, jitter: false },
      backpressure: { maxPendingOps: 100_000 },
      ...config,
    } as TopGunClientConfig);
    clients.push(client);
    client.onWriteRejected((rejection) => rejections.push(rejection));
    client.setAuthToken('token');
    return client;
  }

  async function online(config: Partial<TopGunClientConfig> = {}): Promise<TopGunClient> {
    const client = open(config);
    await settle();
    return client;
  }

  const engineOf = (client: TopGunClient): SyncEngine =>
    (client as unknown as { syncEngine: SyncEngine }).syncEngine;

  /** Until `done`, in steps of 5 ms of the fake clock, at most `ms`. */
  async function within(ms: number, what: string, done: () => boolean): Promise<void> {
    const end = performance.now() + ms;
    while (!done()) {
      if (performance.now() >= end) throw new Error(`${what}: not within ${ms} ms`);
      await jest.advanceTimersByTimeAsync(5);
    }
  }

  const ids = () => server.frames.flatMap((frame) => frame.ids);
  const expectBounded = () => {
    for (const { bytes, ids: held } of server.frames) {
      expect(bytes).toBeLessThanOrEqual(FRAME_LIMIT);
      expect(held.length).toBeLessThanOrEqual(FRAME_OPS);
    }
  };

  describe('a backlog above the size of one message', () => {
    const VALUE = 'x'.repeat(2_200);

    test('goes out in bounded frames, in order, on one connection', async () => {
      for (let i = 0; i < 1_000; i++) seed(`k${i}`, VALUE);
      await online({ backpressure: {} });
      await within(5_000, 'every write is acknowledged', () => disk.rows.size === 0);

      expect(server.sockets).toHaveLength(1);
      expectBounded();
      expect(server.frames.length).toBeGreaterThanOrEqual(18);
      expect(server.frames.length).toBeLessThanOrEqual(22);
      expect(ids()).toEqual(Array.from({ length: 1_000 }, (_, i) => String(i + 1)));
      expect(server.state.size).toBe(1_000);
    });

    test('and through a provider that splits each frame between two nodes', async () => {
      for (let i = 0; i < 1_000; i++) seed(`k${i}`, VALUE);
      const client = open({ backpressure: {} });
      const provider = engineOf(client).getConnectionProvider();
      provider.sendBatch = (operations, onBatchSent) => {
        for (const node of [0, 1]) {
          const ops = operations.map((o) => o.message).filter((op) => Number(op.id) % 2 === node);
          if (ops.length === 0) continue;
          provider.send(serialize({ type: 'OP_BATCH', payload: { ops } }));
          onBatchSent?.(ops.map((op) => op.id));
        }
        return new Map(operations.map(({ key }) => [key, true]));
      };
      await within(5_000, 'every write is acknowledged', () => disk.rows.size === 0);
      expect(server.sockets).toHaveLength(1);
      expectBounded();
      expect(new Set(ids()).size).toBe(1_000);
      expect(ids()).toHaveLength(1_000);
      // The first of two parts to be answered makes room for the next two.
      expect(server.mostOpen(2)).toBe(3);
    });
  });

  describe('of two writes of one key the later wins, whatever order frames are applied in', () => {
    beforeEach(() => {
      server.reversed = true;
      server.latency = 5;
    });

    const valueOf = (key: string) => server.state.get(`${MAP}/${key}`);
    const drained = () => within(60_000, 'every write is acknowledged', () => disk.rows.size === 0);

    test('both in a backlog, in its first two frames', async () => {
      seedSmall(9);
      seed('k', 'older');
      seedSmall(589);
      seed('k', 'newer', 600);
      seedSmall(600);
      server.held = true;
      await online();
      expect(server.frames).toHaveLength(2);
      expect(server.frames[0].ids).toContain('10');
      expect(server.frames[0].ids).not.toContain('600');
      expect(server.frames[1].ids).not.toContain('600');
      expect(server.frames[1].ids).toContain('601');

      server.release((frame) => frame === server.frames[0]);
      expect(server.frames).toHaveLength(3);
      expect(server.frames[2].ids[0]).toBe('600');
      server.held = false;
      server.release();
      await drained();
      expect(valueOf('k')).toBe('newer');
    });

    test('quick writes: the first leaves at once, the others in one frame with its ack', async () => {
      const client = await online();
      server.held = true;
      const map = client.getMap<string, number>(MAP);
      for (const n of [1, 2, 3]) map.set('k', n);
      map.set('m', 1);
      await settle();
      expect(server.keys()).toEqual([['k'], ['m']]);

      server.release((frame) => frame.ops[0].key === 'k');
      expect(server.keys()).toEqual([['k'], ['m'], ['k', 'k']]);
      server.held = false;
      server.release();
      await drained();
      expect(valueOf('k')).toBe(3);
    });

    test('the first refused for the moment by an ERROR, the second made a second later', async () => {
      const client = await online();
      const map = client.getMap<string, string>(MAP);
      server.verdict = () => 'error';
      map.set('k', 'older');
      await settle();
      server.verdict = () => 'apply';
      await jest.advanceTimersByTimeAsync(1_000);
      map.set('k', 'newer');
      await drained();
      expect(valueOf('k')).toBe('newer');
    });

    test('the first in an ordinary frame without an answer, the second in the backlog after it', async () => {
      const client = await online();
      const map = client.getMap<string, string | number>(MAP);
      server.held = true;
      map.set('k', 'older');
      await settle();
      server.down = true;
      server.sockets[0].end();
      // In the first frame of the backlog.
      map.set('k', 'newer');
      for (let i = 0; i < 600; i++) map.set(`s${i}`, i);
      await settle();
      expect(server.frames).toHaveLength(1);
      server.held = false;
      server.down = false;
      await drained();
      expect(server.keys().slice(0, 2)).toEqual([['k'], ['k']]);
      expect(valueOf('k')).toBe('newer');
    });

    test.each(['a lost connection', 'a reset', 'a new session'])(
      'the first alone without an answer over %s, the second made after it',
      async (how) => {
        let client = await online();
        server.held = true;
        client.getMap<string, string>(MAP).set('k', 'older');
        await settle();
        if (how === 'a lost connection') server.sockets[0].end();
        if (how === 'a reset') engineOf(client).resetConnection();
        if (how === 'a new session') {
          client.close();
          client = open();
        }
        await settle();
        expect(server.keys()).toEqual([['k'], ['k']]);
        client.getMap<string, string>(MAP).set('k', 'newer');
        await settle();
        expect(server.keys()).toEqual([['k'], ['k']]);

        server.held = false;
        server.release();
        await drained();
        expect(valueOf('k')).toBe('newer');
      },
    );

    test('a resend that falls due holds its key too', async () => {
      const client = await online();
      const map = client.getMap<string, string>(MAP);
      const start = performance.now();
      server.verdict = () => (performance.now() - start < 9_000 ? 'error' : 'apply');
      map.set('k', 'older');
      await jest.advanceTimersByTimeAsync(9_990);
      map.set('k', 'newer');
      await drained();
      expect(valueOf('k')).toBe('newer');
    });

    test('OR writes: another tag of the key leaves at once, a remove of the same tag waits', async () => {
      const client = await online();
      server.held = true;
      const tags = client.getORMap<string, string>('tags');
      tags.add('k', 'red');
      tags.add('k', 'blue');
      tags.remove('k', 'red');
      await settle();
      const sent = () => server.frames.map((f) => f.ops.map((op) => op.opType));
      expect(sent()).toEqual([['OR_ADD'], ['OR_ADD']]);
      server.release((frame) => frame === server.frames[1]);
      expect(sent()).toHaveLength(2);
      server.release((frame) => frame === server.frames[0]);
      expect(sent()).toEqual([['OR_ADD'], ['OR_ADD'], ['OR_REMOVE']]);
    });
  });

  describe('the pace of a backlog', () => {
    /** The op ids of the first frame that carried `id`. */
    const frameOf = (id: string) => server.frames.find((frame) => frame.ids.includes(id))!.ids;
    const failing = (...stuck: string[]) => {
      server.verdict = (frame) => (stuck.some((id) => frame.ids.includes(id)) ? 'error' : 'apply');
    };
    const left = () => [...disk.rows.keys()].map(String);

    test('one op is answered with ERROR for ever: the others go through the second place at once', async () => {
      seedSmall(2_000);
      failing('5');
      await online();
      await within(1_000, 'the others are acknowledged', () => disk.rows.size <= 500);
      await settle();
      expect(left()).toEqual(frameOf('5'));
      expect(server.mostOpen()).toBe(2);
    });

    test('and through both places after 30 s', async () => {
      seedSmall(6_000);
      failing('5');
      server.latency = 8_000;
      const start = performance.now();
      await online();
      await within(200_000, 'the others are acknowledged', () => disk.rows.size <= 500);
      const firsts = server.frames.filter((f) => !f.ids.includes('5')).map((f) => f.at - start);
      const near = (at: number) => firsts.filter((t) => Math.abs(t - at) < 100).length;
      expect(near(8_000)).toBe(1);
      expect(firsts.filter((t) => t < 29_900)).toHaveLength(4);
      // From then on two leave in every 8 s.
      expect(firsts.filter((t) => t >= 29_900 && t < 45_900).length).toBeGreaterThanOrEqual(4);
      expect(server.mostOpen()).toBe(2);
    });

    test.each([
      ['on one connection', 31_000],
      ['with the connection lost every 20 s', 41_000],
      ['with the connection reset every 20 s', 41_000],
    ])('two such ops in different frames: the rest starts at 30 s, %s', async (how, by) => {
      seedSmall(2_000);
      failing('5', '600');
      const start = performance.now();
      const client = await online();
      expect(new Set(ids()).size).toBe(1_000);
      expect(frameOf('5')).not.toContain('600');
      const outside = 2_000 - frameOf('5').length - frameOf('600').length;

      const cut = setInterval(() => {
        if (how.includes('lost')) server.sockets[server.sockets.length - 1].end();
        if (how.includes('reset')) engineOf(client).resetConnection();
      }, 20_000);
      await jest.advanceTimersByTimeAsync(29_900 - (performance.now() - start));
      expect(disk.rows.size).toBe(2_000);
      await jest.advanceTimersByTimeAsync(by - 29_900);
      clearInterval(cut);
      expect(2_000 - disk.rows.size).toBe(outside);
      expect(server.mostOpen()).toBe(2);

      // A later write of a stuck op's key waits for it.
      const from = server.frames.length;
      client.getMap<string, string>(MAP).set('s5', 'later');
      await jest.advanceTimersByTimeAsync(500);
      expect(server.frames.slice(from).filter((f) => !f.ids.includes('5'))).toEqual([]);
    });

    test('a refusal for the moment by id does not free the key', async () => {
      const client = await online();
      const map = client.getMap<string, string>(MAP);
      server.verdict = (frame) => ({ retryable: frame.ids[0] });
      map.set('k', 'older');
      await settle();
      server.verdict = () => 'apply';
      map.set('k', 'newer');
      await jest.advanceTimersByTimeAsync(5_000);
      expect(server.keys()).toEqual([['k']]);
      await jest.advanceTimersByTimeAsync(6_000);
      expect(server.state.get(`${MAP}/k`)).toBe('newer');
      expect(disk.rows.size).toBe(0);
    });
  });

  describe('a write the server cannot take', () => {
    const BIG = 'x'.repeat(3 * KIB * KIB);
    const told = () => rejections.map(({ key, cause }) => [key, cause]);

    test('left by an earlier session: it is refused once and holds up no other', async () => {
      seedSmall(3);
      seed('big', BIG);
      seedSmall(2);
      const client = await online();
      expect(server.frames.map((f) => f.ids)).toEqual([
        ['1', '2', '3'],
        ['5', '6'],
      ]);
      expect(server.sockets).toHaveLength(1);
      expect(disk.rows.size).toBe(0);
      expect(told()).toEqual([['big', 'value_too_large']]);
      expect(rejections[0].attemptedValue).toBe(BIG);
      expect(rejections[0].keptLocally).toBe(true);
      expect(rejections[0].reason).toMatch(/not sent/);
      expect(rejections[0].reason).toContain(String(MESSAGE_LIMIT - 64 * KIB));
      expect(client.getPendingOpsCount()).toBe(0);
      expect(disk.kv.has(`${MAP}:big`)).toBe(true);

      client.close();
      const from = server.frames.length;
      await online();
      await jest.advanceTimersByTimeAsync(30_000);
      expect(rejections).toHaveLength(1);
      expect(server.frames).toHaveLength(from);
    });

    test('made in this session: the write is confirmed as rejected and leaves the live query, not the map', async () => {
      const client = await online();
      const handle = client.query<{ v: string }>(MAP, {});
      const shown: string[][] = [];
      handle.subscribe((rows) => shown.push(rows.map((row) => row._key)));
      await settle();
      const map = client.getMap<string, { v: string }>(MAP);
      map.set('big', { v: BIG });
      expect(handle.getSnapshot().map((row) => row._key)).toEqual(['big']);
      const confirmed = client.confirmWrite(MAP, 'big');
      map.set('small', { v: 'y' });
      await settle();
      expect(await confirmed).toBe('rejected');
      expect(told()).toEqual([['big', 'value_too_large']]);
      expect(handle.getSnapshot().map((row) => row._key)).not.toContain('big');
      expect(map.get('big')).toEqual({ v: BIG });
      expect(server.keys()).toEqual([['small']]);
      expect(server.sockets).toHaveLength(1);
      expect(disk.rows.size).toBe(0);
    });

    test('stored under an id that names no row: told once in a session, and skipped', async () => {
      seedSmall(1);
      seed('big', BIG, 'row-x');
      encoded.mockClear();
      const client = await online();
      const map = client.getMap<string, number>(MAP);
      for (let i = 0; i < 3; i++) {
        map.set(`later${i}`, i);
        await settle();
      }
      await jest.advanceTimersByTimeAsync(30_000);
      expect(told()).toEqual([['big', 'value_too_large']]);
      expect(server.frames.map((f) => f.ids)).toEqual([['1'], ['2'], ['3'], ['4']]);
      // Its own frame, in the first flush.
      expect(encodings().ops).toEqual([]);
      expect(encodings().frames.filter((f) => f.ids.includes('row-x'))).toHaveLength(1);
    });

    test('one of 1.5 MiB is sent alone', async () => {
      seedSmall(1);
      seed('large', 'x'.repeat(1.5 * KIB * KIB));
      seedSmall(1);
      await online();
      expect(server.frames.map((f) => f.ids)).toEqual([['1'], ['2'], ['3']]);
      expect(disk.rows.size).toBe(0);
      expect(rejections).toEqual([]);
      expect(server.sockets).toHaveLength(1);
    });

    test('a listener that closes the client: nothing is handed over after it', async () => {
      seedSmall(3);
      seed('big', BIG);
      seedSmall(2);
      const client = open();
      // What an admitted connection goes on to: its queries.
      client.query(MAP, {}).subscribe(() => undefined);
      const provider = engineOf(client).getConnectionProvider();
      const send = provider.send.bind(provider);
      let closed = false;
      const after: string[] = [];
      provider.send = (data, key) => {
        if (closed) after.push(deserialize<Message>(data as Uint8Array).type);
        send(data, key);
      };
      client.onWriteRejected(() => {
        client.close();
        closed = true;
      });
      await settle();
      expect(closed).toBe(true);
      expect(after).toEqual([]);
      expect(server.frames.map((f) => f.ids)).toEqual([
        ['1', '2', '3'],
        ['5', '6'],
      ]);
      expect(client.getConnectionState()).toBe('DISCONNECTED');
    });

    test('a listener that resets the connection: the others arrive, and it is told once', async () => {
      seedSmall(3);
      seed('big', BIG);
      seed('big2', BIG);
      seedSmall(2);
      const client = open();
      client.onWriteRejected(() => {
        if (rejections.length === 1) engineOf(client).resetConnection();
      });
      await settle();
      await jest.advanceTimersByTimeAsync(1_000);
      expect(told()).toEqual([
        ['big', 'value_too_large'],
        ['big2', 'value_too_large'],
      ]);
      expect(disk.rows.size).toBe(0);
      expect(server.state.size).toBe(5);
      expect(client.getConnectionState()).toBe('CONNECTED');
      expect(server.sockets).toHaveLength(2);
    });
  });

  /** What was encoded since the last `mockClear`: frames of ops (as op ids), and single ops. */
  const encoded = jest.mocked(serialize);
  function encodings() {
    const frames: { ids: string[]; data: Uint8Array }[] = [];
    const ops: string[] = [];
    encoded.mock.calls.forEach(([message], i) => {
      const value = message as Message;
      if (value?.type === 'OP_BATCH' && value.payload.ops.length > 0) {
        frames.push({
          ids: value.payload.ops.map((op: OpLogEntry) => op.id),
          data: encoded.mock.results[i].value,
        });
      }
      if (value?.opType) ops.push(value.id);
    });
    return { frames, ops };
  }

  describe('what the bounds cost', () => {
    beforeEach(() => encoded.mockClear());

    test('a write and a small flush are encoded once each, and those bytes are sent; a held write is not', async () => {
      seedSmall(100);
      const client = await online();
      const map = client.getMap<string, number>(MAP);
      server.held = true;
      map.set('k', 1);
      await settle();
      const { frames, ops } = encodings();
      expect(ops).toEqual([]);
      expect(frames.map((f) => f.ids)).toEqual(server.frames.map((f) => f.ids));
      expect(frames.map((f) => f.ids.length)).toEqual([100, 1]);
      frames.forEach((frame, i) => expect(server.frames[i].data).toBe(frame.data));

      map.set('k', 2);
      await settle();
      expect(encodings().frames).toHaveLength(2);
      expect(encodings().ops).toEqual([]);
    });

    test('above the byte bound each op is measured once and each frame encoded once', async () => {
      for (let i = 0; i < 1_000; i++) seed(`k${i}`, 'x'.repeat(2_200));
      await online();
      await within(5_000, 'every write is acknowledged', () => disk.rows.size === 0);
      const { frames, ops } = encodings();
      expect(new Set(ops).size).toBe(ops.length);
      const sent = new Set(server.frames.map((f) => f.data));
      const trials = frames.filter((f) => !sent.has(f.data));
      expect(frames.length - trials.length).toBe(server.frames.length);
      // One for the first 500 ops, one once what is left of them no longer fills a frame.
      expect(trials.length).toBeLessThanOrEqual(2);
      for (const trial of trials) expect(trial.data.length).toBeGreaterThan(FRAME_LIMIT);
    });

    test('a value that grew after it was measured takes no frame above the bound', async () => {
      for (let i = 0; i < 200; i++) seed(`k${i}`, 'x'.repeat(2_200));
      server.held = true;
      const client = await online();
      expect(server.frames).toHaveLength(2);
      const { opLog } = engineOf(client) as unknown as { opLog: OpLogEntry[] };
      for (const op of opLog.slice(110, 190)) op.record!.value = 'y'.repeat(20_000);
      server.held = false;
      server.release();
      await within(5_000, 'every write is acknowledged', () => disk.rows.size === 0);
      expectBounded();
      expect(new Set(ids()).size).toBe(200);
    });

    test('of a backlog of 50 000 no frame is encoded before it is due to go', async () => {
      for (let i = 0; i < 50_000; i++) seed(`k${i}`, 1, disk.nextId, `m${i % 100}`);
      server.held = true;
      await online();
      expect(server.frames).toHaveLength(2);
      const sentOrTried = () => encodings().frames.length - server.frames.length;
      expect(sentOrTried()).toBeLessThanOrEqual(2);
      for (let round = 0; round < 5; round++) server.release();
      expect(server.frames.length).toBeGreaterThanOrEqual(8);
      expect(sentOrTried()).toBeLessThanOrEqual(Math.ceil(server.frames.length / 2) + 2);
      expect(Math.max(...encodings().ops.map(Number))).toBeLessThan(6_000);
    });
  });

  describe('what does not fit one frame is not encoded to find that out', () => {
    const encodedBytes = () =>
      encodings().frames.reduce((sum, { data }) => sum + data.length, 0) +
      encoded.mock.calls.reduce(
        (sum, [value], i) => sum + ((value as Message)?.opType ? encodedLength(i) : 0),
        0,
      );
    const encodedLength = (call: number) => encoded.mock.results[call].value.length;

    test.each([
      ['100 ops of 1.9 MB', 100, 'x'.repeat(1_900_000), 100],
      ['600 ops of 2 KB', 600, 'x'.repeat(2_000), 11],
      ['600 ops of 2 KB of Cyrillic text', 600, 'ж'.repeat(1_000), 11],
      ['600 ops of 220 numbers', 600, Array.from({ length: 220 }, (_, i) => i / 7), 9],
    ])('%s: what is encoded is what is sent', async (_what, count, value, frames) => {
      for (let i = 0; i < count; i++) seed(`k${i}`, value);
      encoded.mockClear();
      await online();
      await within(5_000, 'every write is acknowledged', () => disk.rows.size === 0);
      const sent = server.frames.reduce((sum, { bytes }) => sum + bytes, 0);
      expect(encodedBytes()).toBe(sent);
      expect(server.frames).toHaveLength(frames);
      if (count === 600) expectBounded();
    });
  });

  test('a node that refuses the hand-over does not stop the writes for another', async () => {
    const client = open();
    const provider = engineOf(client).getConnectionProvider();
    let isAway = true;
    let calls = 0;
    provider.sendBatch = (operations, onBatchSent) => {
      calls += 1;
      const results = new Map<string, boolean>();
      for (const node of ['away', 'there']) {
        const ops = operations.map((o) => o.message).filter((op) => op.key.startsWith(node));
        const isTaken = ops.length > 0 && !(isAway && node === 'away');
        if (isTaken) {
          provider.send(serialize({ type: 'OP_BATCH', payload: { ops } }));
          onBatchSent?.(ops.map((op) => op.id));
        }
        for (const { key } of ops) results.set(key, isTaken);
      }
      return results;
    };
    // More than one frame for the node that is away, before the first op of the other.
    for (let i = 0; i < 1_200; i++) seed(`away${i}`, 1);
    for (let i = 0; i < 1_200; i++) seed(`there${i}`, 1);
    await settle();
    await within(1_000, 'the node that is there has its writes', () => disk.rows.size === 1_200);

    // They are tried again with the next writes, but not all of them with each write.
    const map = client.getMap<string, number>(MAP);
    for (let i = 0; i < 10; i++) {
      map.set(`there-later${i}`, i);
      await settle();
    }
    expect(disk.rows.size).toBe(1_200);
    expect(calls).toBeLessThan(40);
    // The node is back, but the first write of the key still waits to be tried again.
    isAway = false;
    map.set('away5', 2);
    await settle();
    expect(server.frames.flatMap((f) => f.ops).filter(({ key }) => key.startsWith('away'))).toEqual(
      [],
    );
    await within(11_000, 'the other has them too', () => disk.rows.size === 0);
    expect(server.state.get(`${MAP}/away5`)).toBe(2);
    expect(server.state.size).toBe(2_410);
  });

  describe('a write and an answer cost the same however long the op log is', () => {
    /**
     * The steps of `run`: fields read of an op of the op log or of what is kept of it,
     * look-ups in maps and sets, and items passed by an iterator or by a method of an
     * array. An index loop that reads no field is not seen, and `splice` is not counted.
     */
    async function stepsOf(
      client: TopGunClient,
      ops: OpLogEntry[],
      run: () => void,
    ): Promise<number> {
      const { entries } = (
        engineOf(client) as unknown as { outgoing: { entries: Map<string, object> } }
      ).outgoing;
      let steps = 0;
      const undo: Array<() => void> = [];
      const replace = (target: object, name: PropertyKey, by: (original: never) => unknown) => {
        const before = Object.getOwnPropertyDescriptor(target, name)!;
        Object.defineProperty(target, name, { ...before, value: by(before.value as never) });
        undo.push(() => Object.defineProperty(target, name, before));
      };
      const counting =
        (length: (self: { length: number }) => number) =>
        (original: (...args: unknown[]) => unknown) =>
          function (this: { length: number }, ...args: unknown[]) {
            steps += length(this);
            return original.apply(this, args);
          };
      const kept = ops.map((op) => entries.get(op.id)!);
      for (const each of [...ops, ...kept]) {
        for (const [field, initial] of Object.entries(each)) {
          let value = initial;
          Object.defineProperty(each, field, {
            get: () => {
              steps += 1;
              return value;
            },
            set: (next) => {
              value = next;
            },
            enumerable: true,
            configurable: true,
          });
          undo.push(() =>
            Object.defineProperty(each, field, { value, writable: true, enumerable: true }),
          );
        }
      }
      const iterators = [[], new Map(), new Set()].map((each) =>
        Object.getPrototypeOf(each[Symbol.iterator]()),
      );
      for (const iterator of iterators) {
        replace(
          iterator,
          'next',
          counting(() => 1),
        );
      }
      for (const type of [Map, WeakMap, Set]) {
        replace(
          type.prototype,
          type === Set ? 'has' : 'get',
          counting(() => 1),
        );
      }
      const methods = ['map', 'filter', 'some', 'every', 'find', 'findIndex', 'forEach'] as const;
      for (const method of [...methods, 'indexOf', 'includes', 'reduce', 'sort', 'slice']) {
        replace(
          Array.prototype,
          method,
          counting((self) => self.length),
        );
      }
      try {
        run();
        // What a storage call and its answer take.
        for (let i = 0; i < 100; i++) await Promise.resolve();
        return steps;
      } finally {
        for (const back of undo.reverse()) back();
      }
    }

    async function outstanding(count: number, strategy: 'pause' | 'drop-oldest') {
      const maxPendingOps = strategy === 'pause' ? 100_000 : count;
      const client = await online({ backpressure: { maxPendingOps, strategy } });
      const map = client.getMap<string, number>(MAP);
      const provider = engineOf(client).getConnectionProvider();
      const sent: string[] = [];
      provider.send = (data) => {
        const { type, payload } = deserialize<Message>(data as Uint8Array);
        if (type === 'OP_BATCH') sent.push(...(payload.ops ?? []).map((op: OpLogEntry) => op.id));
      };
      for (let i = 0; i < count; i++) map.set(`k${i}`, i);
      await jest.advanceTimersByTimeAsync(500);
      expect(sent).toHaveLength(count);
      const { opLog } = engineOf(client) as unknown as { opLog: OpLogEntry[] };
      return { client, map, sent, opLog };
    }

    test('with 1 000 and with 10 000 writes on the wire', async () => {
      const cost: Record<string, number[]> = {};
      for (const count of [1_000, 10_000]) {
        for (const strategy of ['pause', 'drop-oldest'] as const) {
          const { client, map, sent, opLog } = await outstanding(count, strategy);
          const priv = engineOf(client) as unknown as Record<string, (message: unknown) => void>;
          const others = opLog.slice(5, -5);
          const measured = async (what: string, run: () => void) =>
            (cost[`${what}, ${strategy}`] ??= []).push(await stepsOf(client, others, run));

          await measured('a write', () => map.set('one-more', 1));
          expect(sent).toHaveLength(count + 1);
          const left = opLog.length;
          const [first, last] = [opLog[0].id, opLog[opLog.length - 1].id];
          const ack = (lastId: string) => ({ payload: { lastId, achievedLevel: 'APPLIED' } });
          const refusal = { opId: opLog[1].id, reason: 'no', code: 403, permanent: true };
          await measured('the ack of the oldest', () => priv.handleOpAck(ack(first)));
          await measured('the ack of the newest', () => priv.handleOpAck(ack(last)));
          await measured('a refusal', () => priv.handleOpRejected({ payload: refusal }));
          expect(opLog).toHaveLength(left - 3);
          client.close();
        }
      }
      expectNoGrowth(cost);
    });

    test('and so does the ack of a frame of a backlog of 2 000 and of 20 000', async () => {
      const cost: Record<string, number[]> = {
        'the ack of a frame': [],
        'the first write behind it': [],
        'the next write': [],
      };
      for (const count of [2_000, 20_000]) {
        server = startServer();
        disk = new Disk();
        seedSmall(count);
        server.held = true;
        const client = await online();
        const map = client.getMap<string, number>(MAP);
        await settle();
        const { opLog } = engineOf(client) as unknown as { opLog: OpLogEntry[] };
        const others = opLog.slice(1_500);
        const [first] = server.frames;
        cost['the ack of a frame'].push(
          await stepsOf(client, others, () => server.release((frame) => frame === first)),
        );
        expect(opLog).toHaveLength(count - 500);
        expect(server.frames).toHaveLength(3);
        // The first one finds that the ops left do not fit a frame, by looking at 500.
        for (const what of ['the first write behind it', 'the next write']) {
          cost[what].push(await stepsOf(client, others, () => map.set(what, 1)));
        }
        expect(opLog).toHaveLength(count - 498);
        expect(server.frames).toHaveLength(3);
        client.close();
      }
      expectNoGrowth(cost);
      expect(Math.max(...cost['the next write'])).toBeLessThan(400);
    });

    test('and a write without a server, with 1 000 and with 5 000 before it', async () => {
      const cost: Record<string, number[]> = { 'a write': [] };
      for (const count of [1_000, 5_000]) {
        disk = new Disk();
        const client = await online({ serverUrl: undefined, backpressure: undefined });
        const map = client.getMap<string, number>(MAP);
        for (let i = 0; i < count; i++) map.set(`k${i}`, i);
        await settle();
        const { opLog } = engineOf(client) as unknown as { opLog: OpLogEntry[] };
        expect(opLog).toHaveLength(count);
        cost['a write'].push(
          await stepsOf(client, opLog.slice(5, -5), () => map.set('one-more', 1)),
        );
        expect(opLog).toHaveLength(count + 1);
      }
      expectNoGrowth(cost);
    });

    /** Not to the step: the hash trees of the map differ a little. */
    function expectNoGrowth(cost: Record<string, number[]>): void {
      for (const [what, [few, many]] of Object.entries(cost)) {
        expect(few).toBeGreaterThan(0);
        const isWithin = many <= 1.2 * few + 20;
        expect({ what, few, many, isWithin }).toEqual({ what, few, many, isWithin: true });
      }
    }
  });

  describe('the sync state of a map is told once per load and per ack', () => {
    const OTHER = 'other';
    /** The maps a snapshot was built of since the last `mockClear`. */
    let built: jest.SpyInstance;
    const builtOf = () => built.mock.calls.map(([mapName]) => mapName);

    beforeEach(() => {
      built = jest.spyOn(
        RecordSyncStateTracker.prototype as unknown as { buildSnapshot(name: string): unknown },
        'buildSnapshot',
      );
      server.held = true;
    });

    const trackerOf = (client: TopGunClient) => engineOf(client).getRecordSyncStateTracker();

    /** What a map's listener is told, call by call: how many keys are in each state. */
    function toldOf(client: TopGunClient, mapName: string): Array<Record<string, number>> {
      const told: Array<Record<string, number>> = [];
      trackerOf(client).onChange(mapName, (snapshot) => {
        const count: Record<string, number> = {};
        for (const state of snapshot.values()) count[state] = (count[state] ?? 0) + 1;
        told.push(count);
      });
      return told;
    }

    const clear = (...told: unknown[][]) => {
      built.mockClear();
      for (const each of told) each.length = 0;
    };

    /** A provider that sends the ops of each frame to the node of their map. */
    function splitByMap(client: TopGunClient): void {
      const provider = engineOf(client).getConnectionProvider();
      provider.sendBatch = (operations, onBatchSent) => {
        for (const node of [MAP, OTHER]) {
          const ops = operations.map((o) => o.message).filter((op) => op.mapName === node);
          if (ops.length === 0) continue;
          provider.send(serialize({ type: 'OP_BATCH', payload: { ops } }));
          onBatchSent?.(ops.map((op) => op.id));
        }
        return new Map(operations.map(({ key }) => [key, true]));
      };
    }

    test('of 5 000 stored writes and a frame of them acknowledged', async () => {
      for (let i = 0; i < 4_990; i++) seed(`k${i}`, i);
      for (let i = 0; i < 10; i++) seed(`o${i}`, i, disk.nextId, OTHER);
      server.down = true;
      const client = open();
      const [told, others, none] = [MAP, OTHER, 'untouched'].map((name) => toldOf(client, name));
      built.mockClear();
      await settle();
      expect(told).toEqual([{ 'local-only': 4_990 }]);
      expect(others).toEqual([{ 'local-only': 10 }]);
      expect(builtOf().sort()).toEqual([MAP, OTHER]);

      server.down = false;
      await within(5_000, 'the first frame', () => server.frames.length > 0);
      clear(told, others);
      const [first] = server.frames;
      server.release((frame) => frame === first);
      expect(told).toEqual([{ synced: first.ids.length, pending: 4_990 - first.ids.length }]);
      expect(others).toEqual([]);
      expect(none).toEqual([]);
      expect(builtOf()).toEqual([MAP]);
    });

    test('of 5 000 stored writes nobody listens to: no snapshot until one is asked for', async () => {
      for (let i = 0; i < 5_000; i++) seed(`k${i}`, i);
      const client = await online();
      server.release((frame) => frame === server.frames[0]);
      expect(built).not.toHaveBeenCalled();
      const states = [...trackerOf(client).getMapSnapshot(MAP).values()];
      expect(states.filter((state) => state === 'synced')).toHaveLength(
        server.frames[0].ids.length,
      );
      expect(states).toHaveLength(5_000);
    });

    test('of a frame with ops of two maps, each once, and of a map with no change nothing', async () => {
      for (let i = 0; i < 300; i++) seed(`k${i}`, i, disk.nextId, i % 3 === 0 ? OTHER : MAP);
      seed('k', 1, disk.nextId, 'same');
      const client = await online();
      // Writes behind the frame: their keys stay pending when the older ones are acknowledged.
      client.getMap<string, number>(OTHER).set('k0', -1);
      client.getMap<string, number>('same').set('k', -1);
      await settle();
      const [told, others, same] = [MAP, OTHER, 'same'].map((name) => toldOf(client, name));
      built.mockClear();
      server.release();
      expect(told).toEqual([{ synced: 200 }]);
      expect(others).toEqual([{ synced: 99, pending: 1 }]);
      expect(same).toEqual([]);
      expect(builtOf().sort()).toEqual([MAP, OTHER]);

      clear(told, others);
      client.getMap<string, number>(MAP).set('k1', -1);
      await settle();
      expect(told).toEqual([{ synced: 199, pending: 1 }]);
      expect(builtOf()).toEqual([MAP]);
    });

    test('of an ack from each of two nodes', async () => {
      for (let i = 0; i < 300; i++) seed(`k${i}`, i, disk.nextId, i % 3 === 0 ? OTHER : MAP);
      const client = open();
      splitByMap(client);
      const [told, others] = [MAP, OTHER].map((name) => toldOf(client, name));
      await settle();
      expect(server.frames).toHaveLength(2);
      clear(told, others);
      server.release();
      expect(told).toEqual([{ synced: 200 }]);
      expect(others).toEqual([{ synced: 100 }]);
      expect(builtOf().sort()).toEqual([MAP, OTHER]);
    });

    test('of an ack that lists its ops, after a refusal and with one that failed', async () => {
      for (let i = 0; i < 300; i++) seed(`k${i}`, i);
      const client = await online();
      const told = toldOf(client, MAP);
      const [{ ids: sent, socket }] = server.frames;
      const [refused, failed, ...taken] = sent;
      built.mockClear();
      socket.say({
        type: 'OP_REJECTED',
        payload: { opId: refused, reason: 'no', code: 403, permanent: true },
      });
      const result = (opId: string, success: boolean) => ({
        opId,
        success,
        achievedLevel: 'APPLIED',
      });
      const results = [result(failed, false), ...taken.map((id) => result(id, true))];
      socket.say({
        type: 'OP_ACK',
        payload: { lastId: sent[299], achievedLevel: 'APPLIED', results },
      });
      expect(told).toEqual([
        { conflicted: 1, pending: 299 },
        { conflicted: 1, pending: 1, synced: 298 },
      ]);
      expect(builtOf()).toEqual([MAP, MAP]);
    });

    test('a listener that writes and unsubscribes, at the load and at an ack, breaks nothing', async () => {
      for (let i = 0; i < 300; i++) seed(`k${i}`, i, disk.nextId, i % 3 === 0 ? OTHER : MAP);
      const client = open();
      const own = client.getMap<string, string>('own');
      const tracker = trackerOf(client);
      const stopFirst = tracker.onChange(OTHER, () => {
        stopFirst();
        own.set('k', 'at the load');
      });
      const told = toldOf(client, MAP);
      await settle();
      expect(told[0]).toEqual({ 'local-only': 200 });

      const stopSecond = tracker.onChange(OTHER, () => {
        stopSecond();
        own.set('k', 'at the ack');
      });
      server.held = false;
      server.release();
      await within(5_000, 'every write is acknowledged', () => disk.rows.size === 0);
      await settle();
      expect(told[told.length - 1]).toEqual({ synced: 200 });
      expect(server.state.size).toBe(301);
      expect(server.state.get('own/k')).toBe('at the ack');
      expect(disk.rows.size).toBe(0);
    });

    test('a listener that closes the client at the load: no write is sent, none is lost', async () => {
      const error = jest.spyOn(logger, 'error');
      seedSmall(300);
      const client = open();
      trackerOf(client).onChange(MAP, () => void client.close());
      await settle();
      expect(server.frames).toHaveLength(0);
      expect(disk.rows.size).toBe(300);
      expect(error).not.toHaveBeenCalled();
    });

    test('and at an ack: the acknowledged writes are not sent again', async () => {
      seedSmall(300);
      const client = await online();
      trackerOf(client).onChange(MAP, () => void client.close());
      server.release();
      await settle();
      expect(disk.rows.size).toBe(0);
    });
  });

  describe('the limit of pending writes', () => {
    const EVENTS = ['high', 'low', 'paused', 'resumed'] as const;

    /** Every back-pressure event the client emits from now on, by name. */
    function eventsOf(client: TopGunClient): string[] {
      const events: string[] = [];
      for (const name of EVENTS) {
        client.onBackpressure(`backpressure:${name}` as 'backpressure:paused', () =>
          events.push(name),
        );
      }
      client.onBackpressure('operation:dropped', () => events.push('dropped'));
      return events;
    }

    const write = (client: TopGunClient, from: number, to: number) => {
      const map = client.getMap<string, number>(MAP);
      for (let i = from; i < to; i++) map.set(`k${i}`, i);
    };

    test.each([
      ['by default', 'pause', undefined],
      ['with `throw`', 'throw', { strategy: 'throw' }],
      ['with `drop-oldest`', 'drop-oldest', { strategy: 'drop-oldest' }],
      ['with a limit of its own', 'pause', { maxPendingOps: 10 }],
    ] as const)(
      'there is none without a server, %s: every write is stored, and sent once there is one',
      async (_, strategy, backpressure) => {
        const local = { serverUrl: undefined, backpressure };
        const status = (pending: number) => ({
          pending,
          max: Infinity,
          percentage: 0,
          isPaused: false,
          strategy,
        });
        const first = await online(local);
        const events = eventsOf(first);
        // The last one apart: a write counts once its commit has returned.
        write(first, 0, 1_000);
        await settle();
        write(first, 1_000, 1_001);
        await settle();
        expect(disk.rows.size).toBe(1_001);
        expect(first.getBackpressureStatus()).toEqual(status(1_001));
        expect(events).toEqual([]);
        first.close();

        const second = await online(local);
        const eventsAfterReload = eventsOf(second);
        const map = second.getMap<string, number>(MAP);
        write(second, 1_001, 1_002);
        await settle();
        expect(disk.rows.size).toBe(1_002);
        expect(second.getBackpressureStatus()).toEqual(status(1_002));
        expect(eventsAfterReload).toEqual([]);
        for (let i = 0; i < 1_002; i++) expect(map.get(`k${i}`)).toBe(i);
        second.close();

        const third = await online({ backpressure });
        await within(5_000, 'every write is acknowledged', () => disk.rows.size === 0);
        expect(server.state.size).toBe(1_002);
        for (let i = 0; i < 1_002; i++) expect(server.state.get(`${MAP}/k${i}`)).toBe(i);
        expect(third.getBackpressureStatus()).toMatchObject({ pending: 0, isPaused: false });
      },
    );

    test('it holds for a client whose server is never reached', async () => {
      server.down = true;
      const client = await online({ backpressure: undefined });
      const events = eventsOf(client);
      write(client, 0, 1_000);
      await settle();
      write(client, 1_000, 1_001);
      await settle();
      expect(client.getConnectionState()).not.toBe('CONNECTED');
      expect(disk.rows.size).toBe(1_000);
      expect(client.getBackpressureStatus()).toEqual({
        pending: 1_000,
        max: 1_000,
        percentage: 1,
        isPaused: true,
        strategy: 'pause',
      });
      expect(events).toEqual(['high', 'paused']);
    });

    test('it holds from the start for a store that has more than that when it gets a server', async () => {
      const local = await online({ serverUrl: undefined, backpressure: undefined });
      write(local, 0, 1_100);
      await settle();
      expect(disk.rows.size).toBe(1_100);
      local.close();

      server.held = true;
      const client = await online({ backpressure: undefined });
      write(client, 1_100, 1_101);
      await settle();
      expect(client.getBackpressureStatus()).toMatchObject({
        pending: 1_100,
        max: 1_000,
        isPaused: true,
      });
      expect(disk.rows.size).toBe(1_100);

      server.held = false;
      server.release();
      await within(5_000, 'every write is acknowledged', () => server.state.size === 1_101);
      await settle();
      expect(disk.rows.size).toBe(0);
    });
  });

  describe('no other message ends the connection by its size', () => {
    test('a topic message of 3 MiB is not sent, with one ERROR that names it', async () => {
      const error = jest.spyOn(logger, 'error');
      const client = await online();
      client.topic('news').publish({ text: 'x'.repeat(3 * KIB * KIB) });
      client.topic('news').publish({ text: 'small' });
      await settle();
      expect(server.sockets).toHaveLength(1);
      expect(server.messages.filter((m) => m.type === 'TOPIC_PUB')).toHaveLength(1);
      const lines = error.mock.calls.filter(([fields]) => (fields as Message)?.type);
      expect(lines).toHaveLength(1);
      expect(lines[0][0]).toMatchObject({ type: 'TOPIC_PUB' });
      expect((lines[0][0] as unknown as { size: number }).size).toBeGreaterThan(3 * KIB * KIB);
    });
  });
});
