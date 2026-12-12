/**
 * Integration: a client op that reaches the server twice is applied once
 * (TG-SYNC-005). An op has an identity when it carries `opOrigin` and a
 * canonical decimal `id`; the server keeps, per caller (tenant, principal,
 * kind) and origin, a mark of every op it applied and the floor the client
 * reports, and acknowledges a replay without applying it again.
 *
 * Each case runs for an LWW map and an OR map. A replay is made observable by
 * a write that lands between the first copy and the replay: for an LWW map the
 * replay would overwrite it (the server re-stamps a client write), for an OR
 * map the write removes the added tag. Every case is read twice: through a
 * second client's subscription (how many events the first write produced) and
 * through the server's state (a fresh client's sync, read once a sentinel
 * written after the replay has arrived).
 *
 * An OR add of a tag the key already holds changes nothing and is not
 * published, and a removed tag stays removed whoever adds it again (TG-OR-009),
 * so on an OR map a replay applied again looks like one skipped in both
 * reads. Every case therefore also reads the server's own count of skipped
 * replays, `topgun_op_replay_skipped_total` on `/metrics`.
 */

import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import * as jwt from 'jsonwebtoken';
import WebSocket from 'ws';

import { HLC, LWWMap, ORMap, deserialize, serialize } from '@topgunbuild/core';
import {
  SingleServerProvider,
  SyncEngine,
  TopGunClient,
  type IConnectionProvider,
  type IStorageAdapter,
} from '@topgunbuild/client';

import { MemoryStorageAdapter, spawnRustServer, SpawnedServer, waitUntil } from './helpers';

const JWT_SECRET = 'test-e2e-secret';
const WAIT_MS = 15_000;
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded frames are read field by field
type Frame = any;
// eslint-disable-next-line @typescript-eslint/no-explicit-any -- wire ops are plain msgpack objects
type WireOp = Record<string, any>;

const token = (sub: string, extra: Record<string, unknown> = {}) =>
  jwt.sign({ sub, roles: ['USER'], ...extra }, JWT_SECRET, { expiresIn: '1h' });

const hlc = new HLC('op-replay');
let originCounter = 0;
/** A fresh origin per call, so no two cases share evidence by accident. */
const newOrigin = () =>
  (Date.now().toString(16) + (++originCounter).toString(16).padStart(8, '0'))
    .padStart(32, 'a')
    .slice(-32);

// ---------------------------------------------------------------------------
// Raw socket
// ---------------------------------------------------------------------------

interface Raw {
  ws: WebSocket;
  frames: Frame[];
  bytes: Buffer[];
  send: (message: unknown) => void;
  close: () => void;
}

/**
 * A raw WebSocket client. With a token it answers AUTH_REQUIRED and resolves
 * on AUTH_ACK; without one (a NO_AUTH server) it resolves once open.
 */
async function connect(port: number, jwtToken: string | null): Promise<Raw> {
  const ws = new WebSocket(`ws://127.0.0.1:${port}/ws`);
  ws.binaryType = 'nodebuffer';
  const raw: Raw = {
    ws,
    frames: [],
    bytes: [],
    send: (message) => ws.send(serialize(message)),
    close: () => ws.close(),
  };
  let authed = false;
  ws.on('message', (data: Buffer) => {
    raw.bytes.push(Buffer.from(data));
    const frame = deserialize<Frame>(new Uint8Array(data));
    raw.frames.push(frame);
    if (frame?.type === 'AUTH_REQUIRED' && jwtToken) raw.send({ type: 'AUTH', token: jwtToken });
    if (frame?.type === 'AUTH_ACK') authed = true;
  });
  await new Promise<void>((resolve, reject) => {
    ws.once('open', () => resolve());
    ws.once('error', reject);
  });
  if (jwtToken) await waitUntil(() => authed, WAIT_MS);
  else await sleep(200);
  return raw;
}

const acksOf = (raw: Raw, lastId: string) =>
  raw.frames.filter((f) => f?.type === 'OP_ACK' && f.payload?.lastId === lastId).length;

/** Sends one OP_BATCH frame and waits for its ack (one more ack naming its last op id). */
async function sendBatch(raw: Raw, ops: WireOp[]): Promise<void> {
  const lastId = ops[ops.length - 1].id;
  const before = acksOf(raw, lastId);
  raw.send({ type: 'OP_BATCH', payload: { ops } });
  await waitUntil(() => acksOf(raw, lastId) > before, WAIT_MS);
}

/** Reports floors in a floors frame (an OP_BATCH with no ops); nothing answers it. */
const sendFloors = (raw: Raw, floors: Record<string, number>) =>
  raw.send({ type: 'OP_BATCH', payload: { ops: [], opOriginFloors: floors } });

// ---------------------------------------------------------------------------
// Ops
// ---------------------------------------------------------------------------

const withOrigin = (op: WireOp, origin?: string) => (origin ? { ...op, opOrigin: origin } : op);

function put(id: string, mapName: string, key: string, value: unknown, origin?: string): WireOp {
  const ts = hlc.now();
  return withOrigin(
    { id, mapName, opType: 'PUT', key, record: { value, timestamp: ts }, timestamp: ts },
    origin,
  );
}

function orAdd(id: string, mapName: string, key: string, value: unknown, origin?: string): WireOp {
  const orRecord = new ORMap<string, unknown>(hlc).add(key, value);
  return withOrigin(
    { id, mapName, opType: 'OR_ADD', key, orRecord, timestamp: orRecord.timestamp },
    origin,
  );
}

function orRemove(id: string, mapName: string, key: string, tag: string, origin?: string): WireOp {
  return withOrigin(
    { id, mapName, opType: 'OR_REMOVE', key, orTag: tag, timestamp: hlc.now() },
    origin,
  );
}

type KindName = 'lww' | 'or';
const KINDS: KindName[] = ['lww', 'or'];

/**
 * One case's map of one kind: the first write (the op that gets replayed), the
 * write that would be undone by a replay of it, and a sentinel written last.
 */
class Subject {
  readonly mapName: string;
  readonly first: WireOp;

  constructor(
    readonly kind: KindName,
    name: string,
    firstId: string,
    origin?: string,
    readonly key = 'k',
  ) {
    this.mapName = name.includes('.') ? `${name}_${kind}` : `opr_${name}_${kind}`;
    this.first =
      kind === 'lww'
        ? put(firstId, this.mapName, key, 'first', origin)
        : orAdd(firstId, this.mapName, key, 'first', origin);
  }

  get tag(): string {
    return this.first.orRecord?.tag;
  }

  /** The write that a replay of `first` would undo: a newer value, or the tag's removal. */
  undo(id: string, origin?: string): WireOp {
    return this.kind === 'lww'
      ? put(id, this.mapName, this.key, 'second', origin)
      : orRemove(id, this.mapName, this.key, this.tag, origin);
  }

  sentinel(id: string): WireOp {
    return this.kind === 'lww'
      ? put(id, this.mapName, 'end', 'end')
      : orAdd(id, this.mapName, 'end', 'end');
  }

  /** Subscription events the first write produced on the subscriber. */
  firstEvents(sub: Raw, from = 0): number {
    return sub.frames
      .slice(from)
      .filter(
        (f) =>
          f?.type === 'SERVER_EVENT' &&
          f.payload?.mapName === this.mapName &&
          f.payload?.key === this.key &&
          (this.kind === 'lww'
            ? f.payload?.record?.value === 'first'
            : f.payload?.eventType === 'OR_ADD' &&
              (f.payload?.orTag ?? f.payload?.orRecord?.tag) === this.tag),
      ).length;
  }

  /** Whether a subscriber has seen the sentinel. */
  sawSentinel(sub: Raw): boolean {
    return sub.frames.some(
      (f) =>
        f?.type === 'SERVER_EVENT' &&
        f.payload?.mapName === this.mapName &&
        f.payload?.key === 'end',
    );
  }

  subscribe(sub: Raw): void {
    sub.send({
      type: 'QUERY_SUB',
      payload: { queryId: `q-${this.mapName}`, mapName: this.mapName, query: {} },
    });
  }

  /**
   * Whether the server's state holds the first write: the key's value for an
   * LWW map, a live entry under the first tag for an OR map. Read through a
   * fresh client once it holds the sentinel, which was written after every op
   * the case sends.
   */
  async firstLiveOnServer(port: number, jwtToken: string | null): Promise<boolean> {
    const reader = new TopGunClient({
      serverUrl: `ws://127.0.0.1:${port}/ws`,
      storage: new MemoryStorageAdapter(),
      ...(jwtToken ? { auth: { getToken: async () => jwtToken } } : {}),
    });
    try {
      if (this.kind === 'lww') {
        const l: LWWMap<string, unknown> = reader.getMap<string, unknown>(this.mapName);
        await reader.start();
        await waitUntil(() => l.get('end') !== undefined, WAIT_MS);
        return l.get(this.key) === 'first';
      }
      const o: ORMap<string, unknown> = reader.getORMap<string, unknown>(this.mapName);
      await reader.start();
      await waitUntil(() => o.get('end').length > 0, WAIT_MS);
      return o.getRecords(this.key).some((r) => r.tag === this.tag);
    } finally {
      await reader.close();
    }
  }
}

/** Writes the sentinel and waits until the subscriber has seen it. */
async function finish(subject: Subject, writer: Raw, sub: Raw, id: string): Promise<void> {
  await sendBatch(writer, [subject.sentinel(id)]);
  await waitUntil(() => subject.sawSentinel(sub), WAIT_MS);
}

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------

async function metric(port: number, series: string): Promise<number> {
  const text = await (await fetch(`http://127.0.0.1:${port}/metrics`)).text();
  const line = text.split('\n').find((l) => l.startsWith(`${series} `));
  return line ? Number(line.slice(series.length + 1)) : 0;
}

const FLOORS = 'topgun_op_replay_floors';

/** Replays the server skipped, by mark or below a floor; 0 on a server that skips none. */
async function skipped(port: number): Promise<number> {
  let sum = 0;
  for (const evidence of ['mark', 'floor']) {
    sum += await metric(port, `topgun_op_replay_skipped_total{evidence="${evidence}"}`);
  }
  return sum;
}

/**
 * Events of the first write a subscriber sees when the first write is applied
 * twice: a re-stamped LWW write is a newer write and is published again, an OR
 * add of a tag the key holds changes nothing and is not.
 */
const appliedTwiceEvents = (kind: KindName) => (kind === 'lww' ? 2 : 1);

/**
 * Waits until the server holds at least `expected` floor entries. A floors
 * frame and the op that follows it travel on different sockets and partition
 * workers, so a case that sends an op below a floor waits for the floor to be
 * installed first. Returns the last reading and never throws: a server that
 * keeps no floors is judged by the case's own assertions.
 */
async function awaitFloors(port: number, expected: number, ms = 10_000): Promise<number> {
  const deadline = Date.now() + ms;
  let seen = await metric(port, FLOORS);
  while (seen < expected && Date.now() < deadline) {
    await sleep(100);
    seen = await metric(port, FLOORS);
  }
  return seen;
}

// ---------------------------------------------------------------------------
// Engine with a wrapped connection provider
// ---------------------------------------------------------------------------

/**
 * A connection provider wrapped so that outbound frames are decoded and kept,
 * OP_BATCH frames can be held back and released, and inbound OP_ACKs can be
 * withheld.
 */
function observe(inner: IConnectionProvider) {
  const out: Frame[] = [];
  const held: Array<[Uint8Array, string | undefined]> = [];
  const control = {
    dropAcks: 0,
    onDrop: () => undefined as void,
    hold: false,
    release(): void {
      control.hold = false;
      for (const [data, key] of held.splice(0)) inner.send(data, key);
    },
  };
  const wrapped = new Map<unknown, unknown>();
  const proxy = new Proxy(inner, {
    get(target, prop) {
      if (prop === 'send') {
        return (data: Uint8Array, key?: string) => {
          const frame = deserialize<Frame>(data);
          out.push(frame);
          if (control.hold && frame?.type === 'OP_BATCH') {
            held.push([data, key]);
            return;
          }
          return target.send(data, key);
        };
      }
      if (prop === 'on') {
        return (event: string, handler: (...args: unknown[]) => void) => {
          if (event !== 'message') return target.on(event as never, handler as never);
          const filtered = (nodeId: unknown, data: Uint8Array) => {
            const message = deserialize<Frame>(new Uint8Array(data));
            if (message?.type === 'OP_ACK' && control.dropAcks > 0) {
              control.dropAcks -= 1;
              control.onDrop();
              return;
            }
            handler(nodeId, data);
          };
          wrapped.set(handler, filtered);
          return target.on('message', filtered as never);
        };
      }
      if (prop === 'off') {
        return (event: string, handler: unknown) =>
          target.off(event as never, (wrapped.get(handler) ?? handler) as never);
      }
      const value = Reflect.get(target, prop, target);
      return typeof value === 'function' ? value.bind(target) : value;
    },
  });
  return { provider: proxy as IConnectionProvider, out, control };
}

function wsEngine(port: number, storage: IStorageAdapter, jwtToken: string, nodeId: string) {
  const inner = new SingleServerProvider({
    url: `ws://127.0.0.1:${port}/ws`,
    maxReconnectAttempts: Infinity,
    reconnectDelayMs: 100,
    maxReconnectDelayMs: 500,
  });
  const observed = observe(inner as unknown as IConnectionProvider);
  const engine = new SyncEngine({
    nodeId,
    connectionProvider: observed.provider,
    storageAdapter: storage,
    heartbeat: { enabled: false },
  });
  engine.setAuthToken(jwtToken);
  return { engine, inner, ...observed };
}

const opsOf = (frames: Frame[]): WireOp[] =>
  frames.filter((m) => m?.type === 'OP_BATCH').flatMap((m) => m.payload.ops ?? []);

/** Records the subject's first write through the engine, as an app would. */
async function recordFirst(engine: SyncEngine, subject: Subject): Promise<void> {
  const op = subject.first;
  if (subject.kind === 'lww') {
    await engine.recordOperation(subject.mapName, 'PUT', subject.key, {
      record: op.record,
      timestamp: op.timestamp,
    });
  } else {
    await engine.recordOperation(subject.mapName, 'OR_ADD', subject.key, {
      orRecord: op.orRecord,
      timestamp: op.timestamp,
    });
  }
}

// ---------------------------------------------------------------------------
// Store directories for the restart cases
// ---------------------------------------------------------------------------

function storeEnv(dir: string): Record<string, string> {
  return {
    STORAGE_BACKEND: 'rocksdb',
    // An acknowledged op is durable, so the restart keeps every acked write.
    TOPGUN_WAL_FSYNC_POLICY: 'per_op',
    TOPGUN_DATA_DIR: path.join(dir, 'topgun-data'),
    TOPGUN_REDB_PATH: path.join(dir, 'topgun.redb'),
    TOPGUN_WAL_DIR: path.join(dir, 'wal'),
    TOPGUN_INDEX_PATH: path.join(dir, 'scalar_indexes.json'),
    TOPGUN_VECTOR_INDEX_PATH: path.join(dir, 'vector_indexes.json'),
  };
}

// ---------------------------------------------------------------------------
// Cases on one authenticated server
// ---------------------------------------------------------------------------

describe('op-replay: a replayed op is applied once', () => {
  let server: SpawnedServer;
  const writerToken = token('writer');
  const readerToken = token('reader');
  const raws: Raw[] = [];
  const engines: SyncEngine[] = [];
  const open = async (jwtToken: string | null = writerToken) => {
    const raw = await connect(server.port, jwtToken);
    raws.push(raw);
    return raw;
  };
  /** A subscriber of the subject's map, as another user. */
  const subscriber = async (subject: Subject) => {
    const sub = await open(readerToken);
    subject.subscribe(sub);
    await sleep(300);
    return sub;
  };

  beforeAll(async () => {
    server = await spawnRustServer();
  });
  afterEach(async () => {
    for (const engine of engines.splice(0)) engine.close();
    for (const raw of raws.splice(0)) raw.close();
  });
  afterAll(async () => {
    await server?.cleanup();
  });

  test.each(KINDS)('an op resent after a lost ack is applied once (%s)', async (kind) => {
    const subject = new Subject(kind, 'lost_ack', '1');
    const sub = await subscriber(subject);
    const other = await open();
    const w = wsEngine(server.port, new MemoryStorageAdapter(), writerToken, `lost-${kind}`);
    engines.push(w.engine);
    await waitUntil(() => w.engine.getConnectionState() === 'CONNECTED', WAIT_MS);
    let dropped = false;
    w.control.dropAcks = 1;
    w.control.onDrop = () => {
      dropped = true;
    };
    await recordFirst(w.engine, subject);
    await waitUntil(() => dropped, WAIT_MS);
    const sent = opsOf(w.out)[0];
    expect(sent.opOrigin).toMatch(/^[0-9a-f]{32}$/);

    await sendBatch(other, [subject.undo('u1')]);
    const before = await skipped(server.port);
    w.inner.forceReconnect();
    await waitUntil(() => w.engine.getPendingOpsCount() === 0, WAIT_MS);
    expect(opsOf(w.out).filter((op) => op.id === sent.id).length).toBeGreaterThanOrEqual(2);
    await finish(subject, other, sub, 's1');

    expect(subject.firstEvents(sub)).toBe(1);
    expect(await subject.firstLiveOnServer(server.port, writerToken)).toBe(false);
    expect((await skipped(server.port)) - before).toBe(1);
  });

  test.each(KINDS)('the same frame sent twice on one socket is applied once (%s)', async (kind) => {
    const origin = newOrigin();
    const subject = new Subject(kind, 'same_socket', '1', origin);
    const sub = await subscriber(subject);
    const writer = await open();
    const other = await open();
    const before = await skipped(server.port);
    // The resend of a client that timed out while the first copy still runs.
    writer.send({ type: 'OP_BATCH', payload: { ops: [subject.first] } });
    writer.send({ type: 'OP_BATCH', payload: { ops: [subject.first] } });
    await waitUntil(() => acksOf(writer, '1') === 2, WAIT_MS);
    await sendBatch(other, [subject.undo('u1')]);
    // And a resend after the newer write.
    await sendBatch(writer, [subject.first]);
    await finish(subject, other, sub, 's1');

    expect(subject.firstEvents(sub)).toBe(1);
    expect(await subject.firstLiveOnServer(server.port, writerToken)).toBe(false);
    expect((await skipped(server.port)) - before).toBe(2);
  });

  test.each(KINDS)(
    'a WebSocket op whose ack was lost and that is resent over HTTP is applied once (%s)',
    async (kind) => {
      const origin = newOrigin();
      const subject = new Subject(kind, 'ws_then_http', '1', origin);
      const sub = await subscriber(subject);
      const writer = await open();
      const other = await open();
      await sendBatch(writer, [subject.first]); // its ack is taken as lost
      await sendBatch(other, [subject.undo('u1')]);
      const before = await skipped(server.port);

      const resp = await fetch(`http://127.0.0.1:${server.port}/sync`, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/msgpack',
          Authorization: `Bearer ${writerToken}`,
        },
        body: Buffer.from(
          serialize({
            clientId: 'http-tab',
            clientHlc: hlc.now(),
            operations: [subject.first],
          }),
        ),
      });
      expect(resp.status).toBe(200);
      const body = deserialize<Frame>(new Uint8Array(await resp.arrayBuffer()));
      expect(body.ack?.lastId).toBe('1');
      await finish(subject, other, sub, 's1');

      expect(subject.firstEvents(sub)).toBe(1);
      expect(await subject.firstLiveOnServer(server.port, writerToken)).toBe(false);
      expect((await skipped(server.port)) - before).toBe(1);
    },
  );

  test.each(KINDS)(
    "a second tab's copy of an op the first tab saw acknowledged is not applied (%s)",
    async (kind) => {
      const subject = new Subject(kind, 'two_tabs', '1');
      const sub = await subscriber(subject);
      const other = await open();
      const storage = new MemoryStorageAdapter();
      const a = wsEngine(server.port, storage, writerToken, `tab-a-${kind}`);
      engines.push(a.engine);
      a.control.hold = true;
      await waitUntil(() => a.engine.getConnectionState() === 'CONNECTED', WAIT_MS);
      await recordFirst(a.engine, subject);
      await waitUntil(() => opsOf(a.out).length > 0, WAIT_MS);
      const sent = opsOf(a.out)[0];

      // Tab B opens the same store while tab A's op is still pending, and loads it.
      const b = wsEngine(server.port, storage, writerToken, `tab-b-${kind}`);
      engines.push(b.engine);
      b.control.hold = true;
      await waitUntil(() => opsOf(b.out).some((op) => op.id === sent.id), WAIT_MS);
      expect(opsOf(b.out).find((op) => op.id === sent.id)!.opOrigin).toBe(sent.opOrigin);

      // Tab A's copy is applied and acknowledged; another write follows it.
      a.control.release();
      await waitUntil(() => a.engine.getPendingOpsCount() === 0, WAIT_MS);
      await sendBatch(other, [subject.undo('u1')]);

      // Then tab B's stale copy arrives.
      const before = await skipped(server.port);
      b.control.release();
      await waitUntil(() => b.engine.getPendingOpsCount() === 0, WAIT_MS);
      await finish(subject, other, sub, 's1');

      expect(subject.firstEvents(sub)).toBe(1);
      expect(await subject.firstLiveOnServer(server.port, writerToken)).toBe(false);
      // By tab A's mark, or below the floor tab A reported after its ack.
      expect((await skipped(server.port)) - before).toBe(1);
    },
  );

  test.each(KINDS)(
    'an op without opOrigin (an older client) resent is applied again, as before (%s)',
    async (kind) => {
      const subject = new Subject(kind, 'no_origin', '1');
      const sub = await subscriber(subject);
      const writer = await open();
      const other = await open();
      const before = await skipped(server.port);
      await sendBatch(writer, [subject.first]);
      await waitUntil(() => subject.firstEvents(sub) === 1, WAIT_MS);
      if (kind === 'lww') await sendBatch(other, [subject.undo('u1')]);
      await sendBatch(writer, [subject.first]);
      await finish(subject, other, sub, 's1');

      expect(subject.firstEvents(sub)).toBe(appliedTwiceEvents(kind));
      expect(await subject.firstLiveOnServer(server.port, writerToken)).toBe(true);
      expect((await skipped(server.port)) - before).toBe(0);
    },
  );

  test('no frame the second client receives contains the origin', async () => {
    const origin = newOrigin();
    const subjects = KINDS.map((kind) => new Subject(kind, 'no_leak', '1', origin));
    const sub = await open(readerToken);
    for (const s of subjects) s.subscribe(sub);
    await sleep(300);
    const writer = await open();
    for (const [i, s] of subjects.entries()) {
      const first = { ...s.first, id: String(i + 1) };
      await sendBatch(writer, [first]);
      await sendBatch(writer, [first]); // a replay
    }
    sendFloors(writer, { [origin]: 3 });
    for (const [i, s] of subjects.entries()) await finish(s, writer, sub, `s${i}`);
    await sleep(500);

    expect(sub.bytes.length).toBeGreaterThan(0);
    const hex = Buffer.from(origin);
    const binary = Buffer.from(origin, 'hex');
    for (const frame of sub.bytes) {
      expect(frame.includes(hex)).toBe(false);
      expect(frame.includes(binary)).toBe(false);
    }
  });
});

// ---------------------------------------------------------------------------
// Restart cases
// ---------------------------------------------------------------------------

describe('op-replay: across a server restart', () => {
  let dir: string;
  let server: SpawnedServer | undefined;
  const writerToken = token('writer');
  const readerToken = token('reader');
  const raws: Raw[] = [];
  const open = async (jwtToken: string = writerToken) => {
    const raw = await connect(server!.port, jwtToken);
    raws.push(raw);
    return raw;
  };
  const restart = async () => {
    for (const raw of raws.splice(0)) raw.close();
    await server!.cleanup();
    server = await spawnRustServer({ env: storeEnv(dir) });
  };

  beforeEach(async () => {
    dir = fs.mkdtempSync(path.join(os.tmpdir(), 'op-replay-'));
    server = await spawnRustServer({ env: storeEnv(dir) });
  });
  afterEach(async () => {
    for (const raw of raws.splice(0)) raw.close();
    await server?.cleanup();
    server = undefined;
    fs.rmSync(dir, { recursive: true, force: true });
  });

  test.each(KINDS)(
    'after a restart, a stale copy below the re-reported floor is not applied (%s)',
    async (kind) => {
      const origin = newOrigin();
      const subject = new Subject(kind, 'restart_stale', '1', origin);
      const owner = await open();
      // Op 1, then op 2 (a newer write or the removal), both acknowledged.
      await sendBatch(owner, [subject.first]);
      await sendBatch(owner, [subject.undo('2', origin)]);
      await restart();

      const sub = await open(readerToken);
      subject.subscribe(sub);
      await sleep(300);
      // The owner reports its floor on its new socket: every op below 3 was acknowledged.
      const ownerAgain = await open();
      const before = await metric(server!.port, FLOORS);
      sendFloors(ownerAgain, { [origin]: 3 });
      const floors = await awaitFloors(server!.port, before + 1);

      // Another tab of the same user still holds a copy of op 1.
      const tab = await open();
      const skippedBefore = await skipped(server!.port);
      await sendBatch(tab, [subject.first]);
      await finish(subject, tab, sub, 's1');

      expect(subject.firstEvents(sub)).toBe(0);
      expect(await subject.firstLiveOnServer(server!.port, writerToken)).toBe(false);
      expect((await skipped(server!.port)) - skippedBefore).toBe(1);
      expect(floors).toBeGreaterThanOrEqual(before + 1);
    },
    120_000,
  );

  test.each(KINDS)(
    'after a restart, an op applied before it but never acknowledged is applied again (%s)',
    async (kind) => {
      const origin = newOrigin();
      const subject = new Subject(kind, 'restart_unacked', '1', origin);
      const owner = await open();
      // Op 1 is applied; its ack is taken as lost, so the owner's floor stays at 1.
      await sendBatch(owner, [subject.first]);
      if (kind === 'lww') await sendBatch(owner, [subject.undo('u1')]);
      await restart();

      const sub = await open(readerToken);
      subject.subscribe(sub);
      await sleep(300);
      const ownerAgain = await open();
      const before = await metric(server!.port, FLOORS);
      sendFloors(ownerAgain, { [origin]: 1 });
      await awaitFloors(server!.port, before + 1);
      // No mark survives the restart and the floor does not cover op 1: it is
      // applied again (the residue until the evidence is durable).
      await sendBatch(ownerAgain, [subject.first]);
      await finish(subject, ownerAgain, sub, 's1');

      // The subscriber joined after the restart, so it sees only the resend:
      // a newer LWW write, or an add of a tag the key holds (not published).
      expect(subject.firstEvents(sub)).toBe(appliedTwiceEvents(kind) - 1);
      expect(await subject.firstLiveOnServer(server!.port, writerToken)).toBe(true);
      expect(await skipped(server!.port)).toBe(0);
    },
    120_000,
  );
});

// ---------------------------------------------------------------------------
// Scope: principals and tenants
// ---------------------------------------------------------------------------

describe('op-replay: evidence is kept per principal and per tenant', () => {
  let server: SpawnedServer;
  const raws: Raw[] = [];
  const tenantToken = (sub: string, tenant: string) => token(sub, { org_id: tenant });
  const open = async (jwtToken: string) => {
    const raw = await connect(server.port, jwtToken);
    raws.push(raw);
    return raw;
  };

  beforeAll(async () => {
    server = await spawnRustServer({ env: { TOPGUN_TENANT_CLAIM: 'org_id' } });
  });
  afterEach(() => {
    for (const raw of raws.splice(0)) raw.close();
  });
  afterAll(async () => {
    await server?.cleanup();
  });

  test.each(KINDS)(
    'two principals presenting the same origin and id are both applied (%s)',
    async (kind) => {
      const origin = newOrigin();
      const subject = new Subject(kind, 'ta.principals', '1', origin);
      const sub = await open(tenantToken('reader', 'ta'));
      subject.subscribe(sub);
      await sleep(300);
      const alice = await open(tenantToken('alice', 'ta'));
      const bob = await open(tenantToken('bob', 'ta'));
      const before = await skipped(server.port);
      await sendBatch(alice, [subject.first]);
      if (kind === 'lww') await sendBatch(alice, [subject.undo('u1')]);
      // Bob's op carries Alice's origin and id, on the same key: a copy of
      // Alice's op only if evidence were keyed by origin alone.
      await sendBatch(bob, [subject.first]);
      await finish(subject, alice, sub, 's1');

      expect(subject.firstEvents(sub)).toBe(appliedTwiceEvents(kind));
      expect(await subject.firstLiveOnServer(server.port, tenantToken('reader', 'ta'))).toBe(true);
      expect((await skipped(server.port)) - before).toBe(0);
    },
  );

  test.each(KINDS)(
    "a floor reported by one principal does not skip another principal's op of that origin (%s)",
    async (kind) => {
      const origin = newOrigin();
      const subject = new Subject(kind, 'ta.floor_scope', '5', origin);
      const sub = await open(tenantToken('reader', 'ta'));
      subject.subscribe(sub);
      await sleep(300);
      const alice = await open(tenantToken('alice', 'ta'));
      const bob = await open(tenantToken('bob', 'ta'));
      const before = await metric(server.port, FLOORS);
      sendFloors(alice, { [origin]: 100 });
      await awaitFloors(server.port, before + 1);
      const skippedBefore = await skipped(server.port);
      await sendBatch(bob, [subject.first]);
      await finish(subject, bob, sub, 's1');

      expect(subject.firstEvents(sub)).toBe(1);
      expect(await subject.firstLiveOnServer(server.port, tenantToken('reader', 'ta'))).toBe(true);
      expect((await skipped(server.port)) - skippedBefore).toBe(0);
    },
  );

  test.each(KINDS)('two tenants, equal origin and id, both applied (%s)', async (kind) => {
    const origin = newOrigin();
    const before = await skipped(server.port);
    for (const tenant of ['ta', 'tb']) {
      const subject = new Subject(kind, `${tenant}.tenants`, '1', origin);
      const sub = await open(tenantToken('reader', tenant));
      subject.subscribe(sub);
      await sleep(300);
      // The same subject id in both tenants, the same origin and op id.
      const writer = await open(tenantToken('writer', tenant));
      await sendBatch(writer, [subject.first]);
      await finish(subject, writer, sub, 's1');
      expect(subject.firstEvents(sub)).toBe(1);
      expect(await subject.firstLiveOnServer(server.port, tenantToken('reader', tenant))).toBe(
        true,
      );
    }
    expect((await skipped(server.port)) - before).toBe(0);
  });
});

// ---------------------------------------------------------------------------
// NO_AUTH
// ---------------------------------------------------------------------------

describe('op-replay: a server without authentication', () => {
  let server: SpawnedServer;
  const raws: Raw[] = [];

  beforeAll(async () => {
    server = await spawnRustServer({ env: { TOPGUN_NO_AUTH: 'true' } });
  });
  afterAll(async () => {
    for (const raw of raws.splice(0)) raw.close();
    await server?.cleanup();
  });

  test.each(KINDS)('on a NO_AUTH server a replay is applied again (%s)', async (kind) => {
    const origin = newOrigin();
    const subject = new Subject(kind, 'no_auth', '1', origin);
    const sub = await connect(server.port, null);
    const writer = await connect(server.port, null);
    raws.push(sub, writer);
    subject.subscribe(sub);
    await sleep(300);
    const before = await skipped(server.port);
    await sendBatch(writer, [subject.first]);
    if (kind === 'lww') await sendBatch(writer, [subject.undo('u1')]);
    // A floor would not cover it either: floors are ignored without a principal.
    sendFloors(writer, { [origin]: 100 });
    await sleep(300);
    await sendBatch(writer, [subject.first]);
    await finish(subject, writer, sub, 's1');

    expect(subject.firstEvents(sub)).toBe(appliedTwiceEvents(kind));
    expect(await subject.firstLiveOnServer(server.port, null)).toBe(true);
    expect((await skipped(server.port)) - before).toBe(0);
  });
});
