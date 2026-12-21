/**
 * Integration: the server confirms a connection's own LWW write on its live
 * queries (TG-LIVE-008), on the release binary, read as raw frames.
 *
 * The confirm target is the writing connection, never its principal: a write
 * over HTTP `/sync` has no connection, so it confirms nothing, even to a
 * WebSocket connection authenticated as the same principal, which is sent the
 * unstamped LEAVE every other subscriber is sent, byte for byte.
 *
 * A live snapshot says which writes it covers: `watermark`, below which it
 * holds every write, and `ownStamps`, the connection's own writes it captured
 * while it was being built. A subscribe that races the writer's own writes ends each of them by
 * the client end rule — a stamped frame, or a snapshot that covers it — on a
 * row at least as new as the write, and an empty snapshot carries `watermark`
 * too.
 *
 * A client that replays an op the server already applied, on a new connection
 * after a drop, is acknowledged with a cover stamp in `replayStamps` and gets
 * one frame of the key stamped with it on each of its live queries; another
 * connection whose query shows the key gets nothing.
 *
 * Runs the binary named by RUST_SERVER_BINARY. Waits poll with a ceiling.
 */

import { serialize, deserialize } from '@topgunbuild/core';
import WebSocket from 'ws';

import { spawnRustServer, createTestToken, SpawnedServer } from './helpers';

const WAIT_MS = 10_000;
/** How long a frame that must not come is waited for, after the frames that must. */
const QUIET_MS = 500;

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function until(what: string, probe: () => boolean, ceilingMs = WAIT_MS): Promise<void> {
  const deadline = Date.now() + ceilingMs;
  for (;;) {
    if (probe()) return;
    if (Date.now() >= deadline) throw new Error(`${what}: not within ${ceilingMs} ms`);
    await sleep(25);
  }
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- inbound frames have no single static shape
type Frame = { raw: Uint8Array; msg: any };

/** A WebSocket connection that keeps every inbound frame raw and decoded. */
class RawConn {
  readonly frames: Frame[] = [];

  private constructor(private readonly ws: WebSocket) {
    ws.on('message', (data: Buffer) => {
      const raw = new Uint8Array(data);
      this.frames.push({ raw, msg: deserialize(raw) });
    });
  }

  static async open(port: number, token: string): Promise<RawConn> {
    const ws = new WebSocket(`ws://127.0.0.1:${port}/ws`);
    const conn = new RawConn(ws);
    await new Promise<void>((resolve, reject) => {
      ws.once('open', () => resolve());
      ws.once('error', reject);
    });
    await until('AUTH_REQUIRED', () => conn.has('AUTH_REQUIRED'));
    conn.send({ type: 'AUTH', token });
    await until('AUTH_ACK', () => conn.has('AUTH_ACK'));
    return conn;
  }

  has(type: string): boolean {
    return this.frames.some((f) => f.msg?.type === type);
  }

  send(message: unknown): void {
    this.ws.send(serialize(message));
  }

  /** Subscribes `queryId` to `query` on `mapName` and waits for its snapshot. */
  async subscribe(queryId: string, mapName: string, query: Record<string, unknown>) {
    this.send({ type: 'QUERY_SUB', payload: { queryId, mapName, query } });
    await until(`QUERY_RESP ${queryId}`, () =>
      this.frames.some((f) => f.msg?.type === 'QUERY_RESP' && f.msg.payload.queryId === queryId),
    );
    const resp = this.frames.find(
      (f) => f.msg?.type === 'QUERY_RESP' && f.msg.payload.queryId === queryId,
    )!;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- a snapshot row
    return resp.msg.payload.results.map((r: any) => r.key as string);
  }

  /**
   * Sends one op with an id over this connection and waits for its OP_ACK;
   * returns the stamp the ack names for it.
   */
  async write(op: Record<string, unknown> & { id: string }): Promise<Stamp> {
    this.send({ type: 'OP_BATCH', payload: { ops: [op] } });
    await until(`OP_ACK ${op.id}`, () =>
      this.frames.some((f) => f.msg?.type === 'OP_ACK' && f.msg.payload.lastId === op.id),
    );
    const ack = this.frames.find(
      (f) => f.msg?.type === 'OP_ACK' && f.msg.payload.lastId === op.id,
    )!;
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- an OP_ACK stamp entry
    const entry = (ack.msg.payload.stamps ?? []).find((s: any) => s.opId === op.id);
    if (!entry) throw new Error(`OP_ACK of ${op.id} names no stamp`);
    return { millis: entry.millis, counter: entry.counter, nodeId: entry.nodeId };
  }

  /** The QUERY_UPDATE frames of `queryId`, in arrival order. */
  updates(queryId: string): Frame[] {
    return this.frames.filter(
      (f) => f.msg?.type === 'QUERY_UPDATE' && f.msg.payload.queryId === queryId,
    );
  }

  close(): void {
    this.ws.close();
  }
}

interface Stamp {
  millis: number;
  counter: number;
  nodeId: string;
}

/** `[changeType, key, stamp or null]` of each QUERY_UPDATE among `frames`. */
function changes(frames: Frame[]): Array<[string, string, Stamp | null]> {
  return frames.map((f) => [
    f.msg.payload.changeType,
    f.msg.payload.key,
    f.msg.payload.stamp ?? null,
  ]);
}

/** A msgpack fixstr (shorter than 32 bytes). */
function fixstr(s: string): number[] {
  const bytes = [...Buffer.from(s, 'utf8')];
  if (bytes.length >= 32) throw new Error(`not a fixstr: ${s}`);
  return [0xa0 | bytes.length, ...bytes];
}

/** The unstamped LEAVE `QUERY_UPDATE` of `key` the server encodes (arity 0x84, nil value). */
function unstampedLeave(queryId: string, key: string): Uint8Array {
  return Uint8Array.from([
    0x82,
    ...fixstr('type'),
    ...fixstr('QUERY_UPDATE'),
    ...fixstr('payload'),
    0x84,
    ...fixstr('queryId'),
    ...fixstr(queryId),
    ...fixstr('key'),
    ...fixstr(key),
    ...fixstr('value'),
    0xc0,
    ...fixstr('changeType'),
    ...fixstr('LEAVE'),
  ]);
}

async function postSync(port: number, token: string, operations: unknown[]) {
  const resp = await fetch(`http://127.0.0.1:${port}/sync`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/msgpack', Authorization: `Bearer ${token}` },
    body: Buffer.from(
      serialize({
        clientId: 'confirm-http',
        clientHlc: { millis: Date.now(), counter: 0, nodeId: 'confirm-http' },
        operations,
      }),
    ),
  });
  expect(resp.status).toBe(200);
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the HTTP sync response
  return deserialize<any>(new Uint8Array(await resp.arrayBuffer()));
}

/** `a` before `b` in the server's stamp order: millis, counter, node id by code point. */
function stampCmp(a: Stamp, b: Stamp): number {
  if (a.millis !== b.millis) return a.millis < b.millis ? -1 : 1;
  if (a.counter !== b.counter) return a.counter < b.counter ? -1 : 1;
  return a.nodeId < b.nodeId ? -1 : a.nodeId > b.nodeId ? 1 : 0;
}

/** The op stamps every OP_ACK on `conn` names, by op id. */
function ackedStamps(conn: RawConn): Map<string, Stamp> {
  const stamps = new Map<string, Stamp>();
  for (const f of conn.frames) {
    if (f.msg?.type !== 'OP_ACK') continue;
    for (const s of f.msg.payload.stamps ?? []) {
      stamps.set(s.opId, { millis: s.millis, counter: s.counter, nodeId: s.nodeId });
    }
  }
  return stamps;
}

/**
 * The client end rule of TG-LIVE-008 on `queryId`'s frames of `conn`: each own
 * op `[key, id]` with ack stamp `c` must end at a QUERY_UPDATE of `key` stamped
 * at least `c`, or at a code-less QUERY_RESP with `watermark > c` or
 * `ownStamps[key] >= c`; the row it ends on must be a write stamped at least
 * `c` (`stamps`, by op id; every row value names its op id). Returns the
 * problems found, empty when every op ends so.
 */
function endRuleProblems(
  conn: RawConn,
  queryId: string,
  own: Array<[string, string]>,
  stamps: Map<string, Stamp>,
): string[] {
  const problems: string[] = [];
  for (const [key, id] of own) {
    const c = stamps.get(id)!;
    let view = new Map<string, string>();
    let ended: string | null = null;
    for (const f of conn.frames) {
      const payload = f.msg?.payload;
      if (payload?.queryId !== queryId) continue;
      let ends = false;
      if (f.msg.type === 'QUERY_RESP') {
        if (payload.code !== undefined) {
          problems.push(`${queryId}: a coded answer ${payload.code}`);
          continue;
        }
        // eslint-disable-next-line @typescript-eslint/no-explicit-any -- a snapshot row
        view = new Map(payload.results.map((r: any) => [r.key, r.value.id]));
        // eslint-disable-next-line @typescript-eslint/no-explicit-any -- an ownStamps entry
        const mine = (payload.ownStamps ?? []).find((s: any) => s.key === key);
        ends =
          (payload.watermark !== undefined && stampCmp(payload.watermark, c) > 0) ||
          (mine !== undefined && stampCmp(mine, c) >= 0);
      } else if (f.msg.type === 'QUERY_UPDATE') {
        if (payload.changeType === 'LEAVE') view.delete(payload.key);
        else view.set(payload.key, payload.value.id);
        ends = payload.key === key && payload.stamp && stampCmp(payload.stamp, c) >= 0;
      }
      if (ends) {
        const row = view.get(key);
        ended = row ?? 'no row';
        if (row === undefined || stampCmp(stamps.get(row)!, c) < 0) {
          problems.push(`${queryId}: own op ${id} of ${key} ends on ${ended}`);
        }
        break;
      }
    }
    if (ended === null) problems.push(`${queryId}: nothing ends own op ${id} of ${key}`);
  }
  return problems;
}

describe('Integration: own-write confirm (TG-LIVE-008)', () => {
  let server: SpawnedServer | null = null;
  const conns: RawConn[] = [];

  beforeAll(async () => {
    server = await spawnRustServer();
  });

  afterAll(async () => {
    for (const conn of conns) conn.close();
    await server?.cleanup();
  });

  /** `{"t": t, "v": v}`. */
  const row = (t: string, v: number) => ({ t, v });
  const ts = (node: string) => ({ millis: Date.now(), counter: 0, nodeId: node });
  const put = (id: string, mapName: string, key: string, value: unknown) => ({
    id,
    mapName,
    opType: 'PUT',
    key,
    record: { value, timestamp: ts('confirm-ws') },
  });

  /**
   * The writer W and an observer O each hold three live queries of the map,
   * under the same ids: `all` shows `k`; `ta`, placed in a field index by its
   * equality conjunct, rejects `k`'s old and new value; `top1` keeps `k` past
   * its limit before and after the write. Returns the open connections.
   */
  async function threeQueries(mapName: string): Promise<{ w: RawConn; o: RawConn }> {
    const port = server!.port;
    const w = await RawConn.open(port, createTestToken('confirm-w', ['ADMIN']));
    const o = await RawConn.open(port, createTestToken('confirm-o', ['ADMIN']));
    conns.push(w, o);
    await w.write(put('seed-a', mapName, 'a', row('a', 1)));
    await w.write(put('seed-k', mapName, 'k', row('b', 9)));
    for (const conn of [w, o]) {
      expect((await conn.subscribe('all', mapName, {})).sort()).toEqual(['a', 'k']);
      expect(await conn.subscribe('ta', mapName, { where: { t: 'a' } })).toEqual(['a']);
      expect(
        await conn.subscribe('top1', mapName, {
          sort: [{ field: 'v', direction: 'asc' }],
          limit: 1,
        }),
      ).toEqual(['a']);
    }
    return { w, o };
  }

  const hex = (conn: RawConn, queryId: string) =>
    conn.updates(queryId).map((f) => Buffer.from(f.raw).toString('hex'));

  test('an own PUT reaches each live query of the writer once, stamped; the observer gets what it got before', async () => {
    const mapName = 'confirm-put';
    const { w, o } = await threeQueries(mapName);

    const c = await w.write(put('own-put', mapName, 'k', row('b', 10)));
    await until(
      "the writer's three frames",
      () =>
        ['all', 'ta', 'top1'].every((q) => w.updates(q).length > 0) && o.updates('all').length > 0,
    );
    await sleep(QUIET_MS);

    // One assertion over every stream, so a wrong confirm shows on each at once.
    expect({
      wAll: changes(w.updates('all')),
      wTa: changes(w.updates('ta')),
      wTop1: changes(w.updates('top1')),
      oAll: changes(o.updates('all')),
      oTa: changes(o.updates('ta')),
      oTop1: changes(o.updates('top1')),
    }).toEqual({
      // The query that shows k gets its stamped UPDATE and no confirm.
      wAll: [['UPDATE', 'k', c]],
      // The other two get one confirm each: a LEAVE of k with the ack stamp.
      wTa: [['LEAVE', 'k', c]],
      wTop1: [['LEAVE', 'k', c]],
      oAll: [['UPDATE', 'k', c]],
      oTa: [],
      oTop1: [],
    });
    expect(w.updates('all')[0].msg.payload.value).toEqual(row('b', 10));
    expect(w.updates('ta')[0].msg.payload.value).toBeNull();
    // A PUT's deltas carry the record's stamp for every subscriber, so the
    // observer's frame is the writer's, byte for byte.
    expect(hex(o, 'all')).toEqual(hex(w, 'all'));
  });

  test("an own REMOVE is stamped on the writer's queries and unstamped on the observer's", async () => {
    const mapName = 'confirm-remove';
    const { w, o } = await threeQueries(mapName);

    const c = await w.write({
      id: 'own-rm',
      mapName,
      opType: 'REMOVE',
      key: 'k',
      record: null,
      timestamp: ts('confirm-ws'),
    });
    await until(
      "the writer's three frames",
      () =>
        ['all', 'ta', 'top1'].every((q) => w.updates(q).length > 0) && o.updates('all').length > 0,
    );
    await sleep(QUIET_MS);

    expect({
      wAll: changes(w.updates('all')),
      wTa: changes(w.updates('ta')),
      wTop1: changes(w.updates('top1')),
      oAll: hex(o, 'all'),
      oTa: hex(o, 'ta'),
      oTop1: hex(o, 'top1'),
    }).toEqual({
      wAll: [['LEAVE', 'k', c]],
      wTa: [['LEAVE', 'k', c]],
      wTop1: [['LEAVE', 'k', c]],
      oAll: [Buffer.from(unstampedLeave('all', 'k')).toString('hex')],
      oTa: [],
      oTop1: [],
    });
  });

  test('an HTTP /sync REMOVE confirms nothing, also to a connection of its principal', async () => {
    const port = server!.port;
    const mapName = 'confirm-http';
    const key = 'k';
    // One token for the WebSocket principal and the HTTP writer, so a confirm
    // keyed by principal would find P.
    const token = createTestToken('confirm-writer', ['ADMIN']);
    const ts = () => ({ millis: Date.now(), counter: 0, nodeId: 'confirm-http' });
    const seeded = await postSync(port, token, [
      {
        id: 'seed',
        mapName,
        opType: 'PUT',
        key,
        record: { value: { kind: 'a' }, timestamp: ts() },
      },
    ]);
    expect(seeded.ack?.lastId).toBe('seed');

    const p = await RawConn.open(port, token);
    const o = await RawConn.open(port, createTestToken('confirm-observer', ['ADMIN']));
    conns.push(p, o);
    expect(await p.subscribe('shows', mapName, { where: { kind: 'a' } })).toEqual([key]);
    expect(await p.subscribe('hides', mapName, { where: { kind: 'b' } })).toEqual([]);
    expect(await o.subscribe('shows', mapName, { where: { kind: 'a' } })).toEqual([key]);

    // The REMOVE carries an id, so it has an ack stamp a confirm could carry.
    const removed = await postSync(port, token, [
      { id: 'rm', mapName, opType: 'REMOVE', key, record: null, timestamp: ts() },
    ]);
    expect(removed.ack?.lastId).toBe('rm');

    await until('the LEAVEs', () => p.updates('shows').length > 0 && o.updates('shows').length > 0);
    await sleep(QUIET_MS);

    // One assertion over every stream, so a wrong confirm shows on each of
    // them at once: P's and O's LEAVE byte for byte, and P's other query.
    const hex = (conn: RawConn, queryId: string) =>
      conn.updates(queryId).map((f) => Buffer.from(f.raw).toString('hex'));
    const leave = [Buffer.from(unstampedLeave('shows', key)).toString('hex')];
    expect({ pShows: hex(p, 'shows'), oShows: hex(o, 'shows'), pHides: hex(p, 'hides') }).toEqual({
      pShows: leave,
      oShows: leave,
      pHides: [],
    });
  });
  test('a live snapshot of an empty map, and one a filter leaves empty, carries a watermark', async () => {
    const port = server!.port;
    const mapName = 'confirm-empty';
    const w = await RawConn.open(port, createTestToken('confirm-empty', ['ADMIN']));
    conns.push(w);
    expect(await w.subscribe('none', mapName, {})).toEqual([]);
    await w.write(put('seed', mapName, 'a', row('a', 1)));
    expect(await w.subscribe('miss', mapName, { where: { t: 'never' } })).toEqual([]);

    for (const queryId of ['none', 'miss']) {
      const resp = w.frames.find(
        (f) => f.msg?.type === 'QUERY_RESP' && f.msg.payload.queryId === queryId,
      )!.msg.payload;
      expect(resp.code).toBeUndefined();
      expect(resp.watermark).toEqual({
        millis: expect.any(Number),
        counter: expect.any(Number),
        nodeId: expect.any(String),
      });
      expect(resp.ownStamps).toBeUndefined();
    }
  });

  test('a replay on a new connection is acknowledged with replayStamps and confirmed at that stamp on its queries only', async () => {
    const port = server!.port;
    const mapName = 'confirm-replay';
    const token = createTestToken('confirm-replayer', ['ADMIN']);
    const op = {
      ...put('41', mapName, 'k', row('b', 4)),
      opOrigin: '0123456789abcdef0123456789abcdef',
    };
    const before = await RawConn.open(port, token);
    conns.push(before);
    const c = await before.write(op);
    before.close();

    const h = await RawConn.open(port, token);
    const o = await RawConn.open(port, createTestToken('confirm-replay-o', ['ADMIN']));
    conns.push(h, o);
    expect(await h.subscribe('all', mapName, {})).toEqual(['k']);
    expect(await h.subscribe('miss', mapName, { where: { t: 'never' } })).toEqual([]);
    expect(await o.subscribe('all', mapName, {})).toEqual(['k']);
    const observed = o.frames.length;

    h.send({ type: 'OP_BATCH', payload: { ops: [op] } });
    await until("the replay's OP_ACK", () => h.has('OP_ACK'));
    const ack = h.frames.find((f) => f.msg?.type === 'OP_ACK')!.msg.payload;
    expect(ack.stamps).toBeUndefined();
    expect(ack.replayStamps).toHaveLength(1);
    const { opId, ...r } = ack.replayStamps[0];
    expect(opId).toBe('41');
    expect(stampCmp(r, c)).toBeGreaterThan(0);

    await until("the replayer's two frames", () =>
      ['all', 'miss'].every((q) => h.updates(q).length > 0),
    );
    await sleep(QUIET_MS);
    expect({
      all: changes(h.updates('all')),
      miss: changes(h.updates('miss')),
      observer: o.frames.slice(observed).map((f) => f.msg?.type),
    }).toEqual({
      all: [['UPDATE', 'k', r]],
      miss: [['LEAVE', 'k', r]],
      observer: [],
    });
    expect(h.updates('all')[0].msg.payload.value).toEqual(row('b', 4));
  });

  test("subscribes racing the writer's own writes end each own write by a stamped frame or a covering snapshot", async () => {
    const port = server!.port;
    const mapName = 'confirm-race';
    const KEYS = 40;
    const SUBSCRIBES = 24;
    const ROUNDS_PER_SUBSCRIBE = 6;
    const BATCH = 4;
    const w = await RawConn.open(port, createTestToken('confirm-race-w', ['ADMIN']));
    const writers = [w];
    for (let i = 0; i < 2; i++) {
      writers.push(await RawConn.open(port, createTestToken(`confirm-race-x${i}`, ['ADMIN'])));
    }
    conns.push(...writers);

    // Every connection streams batches of ops with ids to the same keys; the
    // writer also subscribes a new live query every few rounds, so each
    // subscribe's scan, fence and close race its own writes and the others'.
    const own: Array<[string, string]> = [];
    const sent = new Map<RawConn, number>();
    const queryIds: string[] = [];
    let n = 0;
    for (let round = 0; round < SUBSCRIBES * ROUNDS_PER_SUBSCRIBE; round++) {
      if (round % ROUNDS_PER_SUBSCRIBE === 0) {
        const queryId = `race-${queryIds.length}`;
        queryIds.push(queryId);
        w.send({ type: 'QUERY_SUB', payload: { queryId, mapName, query: {} } });
      }
      writers.forEach((conn, who) => {
        const ops = [];
        for (let b = 0; b < BATCH; b++) {
          const id = `${who}-${n++}`;
          const key = `k${(round * BATCH + b + who * 7) % KEYS}`;
          ops.push(put(id, mapName, key, { id, v: n }));
          if (conn === w) own.push([key, id]);
        }
        conn.send({ type: 'OP_BATCH', payload: { ops } });
        sent.set(conn, (sent.get(conn) ?? 0) + BATCH);
      });
      await sleep(1);
    }
    await until(
      'every OP_ACK and every snapshot',
      () =>
        writers.every((conn) => ackedStamps(conn).size === sent.get(conn)) &&
        queryIds.every((q) =>
          w.frames.some((f) => f.msg?.type === 'QUERY_RESP' && f.msg.payload.queryId === q),
        ),
      30_000,
    );
    await sleep(QUIET_MS);

    const stamps = new Map<string, Stamp>();
    for (const conn of writers) for (const [id, s] of ackedStamps(conn)) stamps.set(id, s);
    const problems = queryIds.flatMap((q) => endRuleProblems(w, q, own, stamps));
    expect(problems.slice(0, 10)).toEqual([]);
  }, 60_000);
});
