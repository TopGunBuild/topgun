/**
 * What a client sends of its writes, in which frames and when (TG-SYNC-004 (f)): the
 * real client over a storage double and a scripted server, which ends a connection on a
 * message above 2 MiB as the real one does, and may apply the frames it holds in the
 * reverse of their arrival.
 */
import { deserialize, serialize } from '@topgunbuild/core';
import type { WriteRejection } from '@topgunbuild/core';
import type { SyncEngine, OpLogEntry } from '../SyncEngine';
import { TopGunClient } from '../TopGunClient';
import type { TopGunClientConfig } from '../TopGunClient';
import { logger } from '../utils/logger';
import { Disk, Storage } from './helpers/orMapHarness';

jest.mock('@topgunbuild/core', () => {
  const core = jest.requireActual('@topgunbuild/core');
  return { ...core, serialize: jest.fn(core.serialize) };
});

const KIB = 1024;
const MESSAGE_LIMIT = 2 * KIB * KIB;
const FRAME_LIMIT = 128 * KIB;
const FRAME_OPS = 500;
const MAP = 'm';

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded frames are read field by field
type Message = any;
/** What the server does with a frame of ops. */
type Verdict = 'apply' | 'error' | { retryable: string };

interface Frame {
  at: number;
  bytes: number;
  data: Uint8Array;
  ids: string[];
  ops: OpLogEntry[];
  socket: Socket;
  answered: boolean;
}

class Server {
  readonly sockets: Socket[] = [];
  readonly frames: Frame[] = [];
  readonly messages: Message[] = [];
  /** The value of each LWW key, by map and key; a removed key has none. */
  readonly state = new Map<string, unknown>();
  /** ORMAP_PUSH_DIFF records the server holds, by key and tag. */
  readonly records = new Map<string, Set<string>>();
  /** At each new frame, how many had no answer and were first sent less than 30 s ago. */
  private readonly open: number[] = [];
  latency = 1;
  /** While set, no connection opens. */
  down = false;
  /** While set, frames wait for `release()`. */
  held = false;
  reversed = false;
  verdict: (frame: Frame) => Verdict = () => 'apply';
  private waiting: Frame[] = [];
  private readonly applied = new Set<string>();
  private readonly firstSent = new Map<string, number>();

  receive(socket: Socket, data: Uint8Array): void {
    if (data.length > MESSAGE_LIMIT) {
      setTimeout(() => socket.end(), 0);
      return;
    }
    const message = deserialize<Message>(data);
    this.messages.push(message);
    if (message.type === 'AUTH') setTimeout(() => socket.say({ type: 'AUTH_ACK' }), 0);
    if (message.type === 'PING') {
      socket.say({ type: 'PONG', timestamp: message.timestamp, serverTime: Date.now() });
    }
    if (message.type === 'QUERY_SUB') {
      const { queryId } = message.payload;
      setTimeout(() => socket.say({ type: 'QUERY_RESP', payload: { queryId, results: [] } }), 0);
    }
    if (message.type !== 'OP_BATCH' || message.payload.ops.length === 0) return;

    const ops: OpLogEntry[] = message.payload.ops;
    const ids = ops.map((op) => op.id);
    const at = performance.now();
    const frame = { at, bytes: data.length, data, ids, ops, socket, answered: false };
    this.frames.push(frame);
    this.waiting.push(frame);
    const id = ids[ids.length - 1];
    if (!this.firstSent.has(id)) {
      this.firstSent.set(id, at);
      const open = new Set(
        this.frames
          .filter((f) => !f.answered)
          .map((f) => f.ids[f.ids.length - 1])
          .filter((last) => at - this.firstSent.get(last)! < 30_000),
      );
      this.open.push(open.size);
    }
    if (!this.held) setTimeout(() => this.release(), this.latency);
  }

  /** The most frames open at once while ops were left to cut: what is left at the end goes whole. */
  mostOpen(framesAtOnce = 1): number {
    return Math.max(...this.open.slice(0, -framesAtOnce));
  }

  /** Answers what waits; reversed, the frame that came last is applied first. */
  release(which: (frame: Frame) => boolean = () => true): void {
    // Slow answers go one by one, each its latency after its frame.
    const due = this.waiting.filter(
      (f) => which(f) && (this.held || performance.now() - f.at >= this.latency),
    );
    this.waiting = this.waiting.filter((frame) => !due.includes(frame));
    for (const frame of this.reversed ? due.reverse() : due) this.answer(frame);
  }

  private answer(frame: Frame): void {
    const verdict = this.verdict(frame);
    if (verdict === 'error') {
      frame.socket.say({ type: 'ERROR', payload: { code: 429, message: 'rate limit exceeded' } });
      return;
    }
    const refused = typeof verdict === 'object' ? verdict.retryable : undefined;
    const taken = frame.ops.filter((op) => op.id !== refused);
    for (const op of taken) {
      const mark = `${op.opOrigin}/${op.id}`;
      if (this.applied.has(mark)) continue;
      this.applied.add(mark);
      const slot = `${op.mapName}/${op.key}`;
      if (op.opType === 'PUT') this.state.set(slot, op.record?.value);
      if (op.opType === 'REMOVE') this.state.delete(slot);
    }
    if (refused !== undefined) {
      frame.socket.say({
        type: 'OP_REJECTED',
        payload: { opId: refused, reason: 'later', code: 500, permanent: false },
      });
    }
    if (taken.length === 0) return;
    frame.answered = true;
    const lastId = taken[taken.length - 1].id;
    frame.socket.say({
      type: 'OP_ACK',
      payload: {
        lastId,
        achievedLevel: 'APPLIED',
        ...(refused !== undefined && {
          results: taken.map(({ id }) => ({ opId: id, success: true, achievedLevel: 'APPLIED' })),
        }),
      },
    });
  }

  /** The keys of each frame of ops, in the order they came. */
  keys(from = 0): string[][] {
    return this.frames.slice(from).map((frame) => frame.ops.map((op) => op.key));
  }
}

let server: Server;

/** The server's end of one connection. */
class Socket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 3;

  readyState = Socket.CONNECTING;
  binaryType = 'blob';
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer }) => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  onerror: ((error: unknown) => void) | null = null;

  constructor(readonly url: string) {
    server.sockets.push(this);
    setTimeout(() => {
      if (this.readyState !== Socket.CONNECTING) return;
      if (server.down) return this.end();
      this.readyState = Socket.OPEN;
      this.onopen?.();
    }, 0);
  }

  send(data: Uint8Array): void {
    if (this.readyState === Socket.OPEN) server.receive(this, data);
  }

  say(message: unknown): void {
    if (this.readyState !== Socket.OPEN) return;
    this.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
  }

  close(): void {
    this.readyState = Socket.CLOSED;
  }

  /** The connection is lost. */
  end(): void {
    if (this.readyState === Socket.CLOSED) return;
    this.readyState = Socket.CLOSED;
    this.onclose?.({ code: 1006 });
  }
}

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
    server = new Server();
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
      // The trial with its neighbour, its measure, and its own frame, all in the first flush.
      expect(encodings().ops.filter((id) => id === 'row-x')).toHaveLength(1);
      expect(encodings().frames.filter((f) => f.ids.includes('row-x'))).toHaveLength(2);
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
