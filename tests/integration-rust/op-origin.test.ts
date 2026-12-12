/**
 * Integration: every op a client sends carries the origin of the engine that
 * wrote its row, a resend carries the origin of its row, and the client reports
 * a floor per origin it minted in floors frames (an OP_BATCH with no ops)
 * (TG-SYNC-004 (e)). The server applies a replayed op once (TG-SYNC-005, the
 * cases are in op-replay.test.ts), and a floors frame gets no answer.
 *
 * Frames are observed at the client's outbound boundary, through a wrapper of
 * the connection provider that decodes what the engine hands it; the same
 * wrapper can withhold an inbound OP_ACK. Server state is read over HTTP /sync.
 */

import * as fs from 'fs';
import * as net from 'net';
import * as os from 'os';
import * as path from 'path';
import * as jwt from 'jsonwebtoken';

import { HLC, LWWMap, ORMap, deserialize } from '@topgunbuild/core';
import {
  HttpSyncProvider,
  SingleServerProvider,
  SyncEngine,
  TopGunClient,
  type IConnectionProvider,
  type IStorageAdapter,
} from '@topgunbuild/client';

import {
  createRustTestClient,
  createTestToken,
  MemoryStorageAdapter,
  spawnRustServer,
  SpawnedServer,
  TestClient,
  waitUntil,
} from './helpers';

const HEX32 = /^[0-9a-f]{32}$/;
const JWT_SECRET = 'test-e2e-secret';
const WAIT_MS = 15_000;
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded frames are read field by field
type Frame = any;
interface WireOp {
  id: string;
  mapName: string;
  key: string;
  opType: string;
  opOrigin?: string;
}

/** A connection provider wrapped so that every outbound frame is decoded and kept. */
function observe(inner: IConnectionProvider) {
  const out: Frame[] = [];
  const control = {
    dropAcks: 0,
    /** Acks withheld by the id they name, each once. */
    dropAckIds: new Set<string>(),
    /** The id every OP_ACK named, withheld or not. */
    ackedIds: new Set<string>(),
    onDrop: () => undefined as void,
  };
  const wrapped = new Map<unknown, unknown>();
  const proxy = new Proxy(inner, {
    get(target, prop) {
      if (prop === 'send') {
        return (data: Uint8Array, key?: string) => {
          out.push(deserialize(data));
          return target.send(data, key);
        };
      }
      if (prop === 'on') {
        return (event: string, handler: (...args: unknown[]) => void) => {
          if (event !== 'message') return target.on(event as never, handler as never);
          const filtered = (nodeId: unknown, data: Uint8Array) => {
            const message = deserialize<Frame>(new Uint8Array(data));
            if (message?.type === 'OP_ACK') {
              control.ackedIds.add(message.payload?.lastId);
              const byId = control.dropAckIds.delete(message.payload?.lastId);
              if (byId || control.dropAcks > 0) {
                if (!byId) control.dropAcks -= 1;
                control.onDrop();
                return;
              }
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

const opsOf = (frames: Frame[]): WireOp[] =>
  frames.filter((m) => m?.type === 'OP_BATCH').flatMap((m) => m.payload.ops ?? []);
const floorsFramesOf = (frames: Frame[]) =>
  frames.filter((m) => m?.type === 'OP_BATCH' && (m.payload.ops ?? []).length === 0);
const originOf = (frames: Frame[], id: string) =>
  opsOf(frames).find((op) => op.id === id)?.opOrigin;
/** Every origin floors frames named, with the floors reported for it. */
function floorsOf(frames: Frame[]): Map<string, number[]> {
  const out = new Map<string, number[]>();
  for (const frame of floorsFramesOf(frames)) {
    for (const [origin, floor] of Object.entries(frame.payload.opOriginFloors ?? {})) {
      out.set(origin, [...(out.get(origin) ?? []), floor as number]);
    }
  }
  return out;
}

/** An engine over WebSocket to `port`, its frames observed. */
function wsEngine(port: number, storage: IStorageAdapter, token: string, nodeId = 'writer') {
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
  engine.setAuthToken(token);
  return { engine, inner, ...observed };
}

/**
 * Writes one op of each type to an LWW map and an OR map. `settle`, when given,
 * is awaited after each op with the op's id.
 */
async function writeAll(
  engine: SyncEngine,
  nodeId: string,
  lww: string,
  or: string,
  key: string,
  settle: (id: string) => Promise<void> = async () => undefined,
): Promise<string> {
  const hlc = new HLC(nodeId);
  const put = hlc.now();
  await settle(
    await engine.recordOperation(lww, 'PUT', key, {
      record: { value: { v: 1 }, timestamp: put },
      timestamp: put,
    }),
  );
  const gone = hlc.now();
  await settle(
    await engine.recordOperation(lww, 'PUT', `${key}-gone`, {
      record: { value: { v: 0 }, timestamp: gone },
      timestamp: gone,
    }),
  );
  const remove = hlc.now();
  await settle(
    await engine.recordOperation(lww, 'REMOVE', `${key}-gone`, {
      record: { value: null, timestamp: remove },
      timestamp: remove,
    }),
  );
  const orMap = new ORMap<string, unknown>(hlc);
  const kept = orMap.add(key, { v: 'kept' });
  await settle(
    await engine.recordOperation(or, 'OR_ADD', key, { orRecord: kept, timestamp: kept.timestamp }),
  );
  const doomed = orMap.add(`${key}-gone`, { v: 'doomed' });
  await settle(
    await engine.recordOperation(or, 'OR_ADD', `${key}-gone`, {
      orRecord: doomed,
      timestamp: doomed.timestamp,
    }),
  );
  const removed = hlc.now();
  await settle(
    await engine.recordOperation(or, 'OR_REMOVE', `${key}-gone`, {
      orTag: doomed.tag,
      timestamp: removed,
    }),
  );
  return doomed.tag;
}

/**
 * Reads the server's state through a second client: it syncs both maps from the
 * server and resolves once `holds` is true of them.
 */
async function readServer(
  port: number,
  token: string,
  lww: string,
  or: string,
  holds: (l: LWWMap<string, unknown>, o: ORMap<string, unknown>) => boolean,
): Promise<void> {
  const reader = new TopGunClient({
    serverUrl: `ws://127.0.0.1:${port}/ws`,
    storage: new MemoryStorageAdapter(),
    auth: { getToken: async () => token },
  });
  try {
    const l = reader.getMap<string, unknown>(lww);
    const o = reader.getORMap<string, unknown>(or);
    await reader.start();
    await waitUntil(() => holds(l, o), WAIT_MS);
  } finally {
    await reader.close();
  }
}

/** The server holds what `writeAll` wrote: the kept keys, and not the removed ones. */
const expectApplied = (
  port: number,
  token: string,
  lww: string,
  or: string,
  key: string,
  tag: string,
) =>
  readServer(
    port,
    token,
    lww,
    or,
    (l, o) =>
      l.get(key) !== undefined &&
      // Its PUT went first: had the REMOVE not been applied, its value would be here.
      l.get(`${key}-gone`) === undefined &&
      o.get(key).length > 0 &&
      o.isTombstoned(tag),
  );

/** The ops of `frames` in first-sent order, each once. */
const firstSent = (frames: Frame[]): WireOp[] => {
  const seen = new Set<string>();
  return opsOf(frames).filter((op) => !seen.has(op.id) && seen.add(op.id) !== undefined);
};

/** A port nothing listens on at the moment of the call. */
function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const probe = net.createServer();
    probe.once('error', reject);
    probe.listen(0, '127.0.0.1', () => {
      const { port } = probe.address() as net.AddressInfo;
      probe.close(() => resolve(port));
    });
  });
}

describe('op-origin: ops carry their row origin and the client reports floors', () => {
  let server: SpawnedServer;
  const token = createTestToken('writer', ['USER']);
  const engines: SyncEngine[] = [];
  const raw: TestClient[] = [];

  beforeAll(async () => {
    server = await spawnRustServer();
  });
  afterEach(async () => {
    for (const engine of engines.splice(0)) engine.close();
    for (const client of raw.splice(0)) client.close();
  });
  afterAll(async () => {
    await server?.cleanup();
  });

  test('every op type reaches the server with the writer origin and is applied as before (WebSocket)', async () => {
    const w = wsEngine(server.port, new MemoryStorageAdapter(), token);
    engines.push(w.engine);
    // Each op is written once the one before it was applied: the server runs the
    // frames of one socket concurrently, so a remove sent at once could be
    // applied before its add.
    const tag = await writeAll(w.engine, 'writer', 'oo_lww_ws', 'oo_or_ws', 'k', (id) =>
      waitUntil(() => w.control.ackedIds.has(id), WAIT_MS),
    );
    await waitUntil(() => w.engine.getPendingOpsCount() === 0, WAIT_MS);
    const ops = firstSent(w.out);
    for (const op of opsOf(w.out)) expect(op.opOrigin).toBe(ops[0].opOrigin);
    expect(ops.map((op) => op.opType)).toEqual([
      'PUT',
      'PUT',
      'REMOVE',
      'OR_ADD',
      'OR_ADD',
      'OR_REMOVE',
    ]);
    expect(ops[0].opOrigin).toMatch(HEX32);
    for (const op of ops) expect(op.opOrigin).toBe(ops[0].opOrigin);
    await expectApplied(server.port, token, 'oo_lww_ws', 'oo_or_ws', 'k', tag);
  });

  test('every op type reaches the server with the writer origin and is applied as before (HTTP)', async () => {
    const bodies: Frame[] = [];
    const inner = new HttpSyncProvider({
      url: `http://127.0.0.1:${server.port}`,
      clientId: 'http-writer',
      hlc: new HLC('http-writer'),
      authToken: token,
      pollIntervalMs: 100,
      fetchImpl: async (input, init) => {
        bodies.push(deserialize(new Uint8Array(init!.body as ArrayBuffer)));
        return fetch(input, init);
      },
    });
    const observed = observe(inner as unknown as IConnectionProvider);
    const engine = new SyncEngine({
      nodeId: 'http-writer',
      connectionProvider: observed.provider,
      storageAdapter: new MemoryStorageAdapter(),
      heartbeat: { enabled: false },
    });
    engines.push(engine);
    const tag = await writeAll(engine, 'http-writer', 'oo_lww_http', 'oo_or_http', 'k');
    await waitUntil(() => engine.getPendingOpsCount() === 0, WAIT_MS);
    const all: WireOp[] = bodies.flatMap((b) => b.operations ?? []);
    const seen = new Set<string>();
    const operations = all.filter((op) => !seen.has(op.id) && seen.add(op.id) !== undefined);
    for (const op of all) expect(op.opOrigin).toBe(operations[0].opOrigin);
    expect(operations.map((op) => op.opType)).toEqual([
      'PUT',
      'PUT',
      'REMOVE',
      'OR_ADD',
      'OR_ADD',
      'OR_REMOVE',
    ]);
    expect(operations[0].opOrigin).toMatch(HEX32);
    for (const op of operations) expect(op.opOrigin).toBe(operations[0].opOrigin);
    await expectApplied(server.port, token, 'oo_lww_http', 'oo_or_http', 'k', tag);
    // The floors reach the request body, and the server answers it as before.
    await waitUntil(
      () => bodies.some((b) => b.opOriginFloors?.[operations[0].opOrigin!] === 7),
      WAIT_MS,
    );
  });

  test('an op resent after a lost ack carries its first origin', async () => {
    const w = wsEngine(server.port, new MemoryStorageAdapter(), token);
    engines.push(w.engine);
    await waitUntil(() => w.engine.getConnectionState() === 'CONNECTED', WAIT_MS);
    // The acks of the PUT and the OR_ADD of the keys removed next (ops 2 and 5)
    // are lost, while their removes (ops 3 and 6) are acknowledged; the
    // reconnect then resends the two adds after their removes. Each op is
    // written once the one before it was applied: the server runs the frames
    // of one socket concurrently, so a remove sent at once could be applied
    // before its add.
    w.control.dropAckIds = new Set(['2', '5']);
    const tag = await writeAll(w.engine, 'writer', 'oo_lww_lost', 'oo_or_lost', 'k', (id) =>
      waitUntil(() => w.control.ackedIds.has(id), WAIT_MS),
    );
    await waitUntil(
      () => w.control.dropAckIds.size === 0 && w.engine.getPendingOpsCount() === 2,
      WAIT_MS,
    );
    w.inner.forceReconnect();
    await waitUntil(() => w.engine.getPendingOpsCount() === 0, WAIT_MS);
    // Every op sent more than once must carry, each time, the origin of its
    // first send.
    const ops = opsOf(w.out);
    const firstSend = new Map<string, WireOp>();
    const resent: WireOp[] = [];
    for (const op of ops) {
      if (firstSend.has(op.id)) resent.push(op);
      else firstSend.set(op.id, op);
    }
    expect(resent.map((op) => op.id).sort()).toEqual(['2', '5']);
    for (const op of resent) {
      expect(op.opOrigin).toMatch(HEX32);
      expect(op.opOrigin).toBe(firstSend.get(op.id)!.opOrigin);
    }
    // The resent adds landed after their removes. The server re-stamps a client
    // write, so applied again they would bring the removed keys back; applied
    // once, the keys stay removed. Read half a second after the reader first
    // holds the kept keys, so a removed key brought back has arrived too.
    let gone: { lww: unknown; or: unknown[] } | undefined;
    let since = 0;
    await readServer(server.port, token, 'oo_lww_lost', 'oo_or_lost', (l, o) => {
      if (!(l.get('k') !== undefined && o.get('k').length > 0 && o.isTombstoned(tag))) return false;
      since ||= Date.now();
      gone = { lww: l.get('k-gone'), or: o.get('k-gone') };
      return Date.now() - since >= 500;
    });
    expect(gone).toEqual({ lww: undefined, or: [] });
  });

  test('a reloaded store sends its old rows under their old origin', async () => {
    const storage = new MemoryStorageAdapter();
    const offline = wsEngine(await freePort(), storage, token, 'tab-1');
    await writeAll(offline.engine, 'tab-1', 'oo_lww_reload', 'oo_or_reload', 'k');
    offline.engine.close();
    const before = (await storage.getPendingOps()).map(
      (op) => (op as { opOrigin?: string }).opOrigin,
    );
    expect(before[0]).toMatch(HEX32);

    const w = wsEngine(server.port, storage, token, 'tab-2');
    engines.push(w.engine);
    await waitUntil(() => w.engine.getConnectionState() === 'CONNECTED', WAIT_MS);
    const hlc = new HLC('tab-2');
    const ts = hlc.now();
    await w.engine.recordOperation('oo_lww_reload', 'PUT', 'new', {
      record: { value: { v: 2 }, timestamp: ts },
      timestamp: ts,
    });
    await waitUntil(() => w.engine.getPendingOpsCount() === 0, WAIT_MS);
    const ops = opsOf(w.out);
    for (const op of ops.filter((o) => o.key !== 'new')) expect(op.opOrigin).toBe(before[0]);
    const fresh = ops.find((o) => o.key === 'new')!;
    expect(fresh.opOrigin).toMatch(HEX32);
    expect(fresh.opOrigin).not.toBe(before[0]);
  });

  test('two tabs on one store: ops of each carry its origin; floors of each name only its origins', async () => {
    const storage = new MemoryStorageAdapter();
    const a = wsEngine(server.port, storage, token, 'tab-a');
    engines.push(a.engine);
    await waitUntil(() => a.engine.getConnectionState() === 'CONNECTED', WAIT_MS);
    a.control.dropAcks = 100; // tab A's ops stay pending, so tab B loads them
    await writeAll(a.engine, 'tab-a', 'oo_lww_tabs', 'oo_or_tabs', 'a');
    const b = wsEngine(server.port, storage, token, 'tab-b');
    engines.push(b.engine);
    await waitUntil(() => opsOf(b.out).length >= 6, WAIT_MS);
    await writeAll(b.engine, 'tab-b', 'oo_lww_tabs', 'oo_or_tabs', 'b');
    await waitUntil(() => b.engine.getPendingOpsCount() === 0, WAIT_MS);
    const oA = opsOf(a.out)[0].opOrigin!;
    const oB = opsOf(b.out).find((op) => op.key.startsWith('b'))!.opOrigin!;
    expect(oA).toMatch(HEX32);
    expect(oB).toMatch(HEX32);
    expect(oB).not.toBe(oA);
    for (const op of opsOf(b.out)) expect(op.opOrigin).toBe(op.key.startsWith('a') ? oA : oB);
    await waitUntil(() => floorsOf(b.out).has(oB), WAIT_MS);
    await sleep(1_200);
    expect([...floorsOf(b.out).keys()]).toEqual([oB]);
    expect([...floorsOf(a.out).keys()].every((o) => o === oA)).toBe(true);
  });

  test('a frame without opOrigin or opOriginFloors (an older client) is applied as before', async () => {
    const client = await createRustTestClient(server.port, { userId: 'writer' });
    raw.push(client);
    await waitUntil(() => client.isAuthenticated, WAIT_MS);
    const from = client.messages.length;
    const ts = { millis: Date.now(), counter: 0, nodeId: 'old' };
    client.send({
      type: 'OP_BATCH',
      payload: {
        ops: [
          {
            id: '1',
            mapName: 'oo_lww_old',
            opType: 'PUT',
            key: 'k',
            record: { value: 1, timestamp: ts },
          },
          {
            id: '2',
            mapName: 'oo_or_old',
            opType: 'OR_ADD',
            key: 'k',
            orRecord: { value: 1, timestamp: ts, tag: `${ts.millis}:0:old` },
          },
        ],
      },
    });
    await waitUntil(() => client.messages.slice(from).some((m) => m.type === 'OP_ACK'), WAIT_MS);
    await readServer(
      server.port,
      token,
      'oo_lww_old',
      'oo_or_old',
      (l, o) => l.get('k') === 1 && o.get('k').length === 1,
    );
  });

  test('a floors frame gets no answer', async () => {
    const client = await createRustTestClient(server.port, { userId: 'writer' });
    raw.push(client);
    await waitUntil(() => client.isAuthenticated, WAIT_MS);
    await sleep(300);
    const from = client.messages.length;
    client.send({
      type: 'OP_BATCH',
      payload: { ops: [], opOriginFloors: { ['0'.repeat(32)]: 7, ['f'.repeat(32)]: 2 ** 33 } },
    });
    await sleep(2_000);
    const answers = client.messages.slice(from).filter((m) => ['OP_ACK', 'ERROR'].includes(m.type));
    expect(answers).toEqual([]);
  });

  test('no frame a second client receives contains the writer origin', async () => {
    const subscriber = await createRustTestClient(server.port, { userId: 'reader' });
    raw.push(subscriber);
    await waitUntil(() => subscriber.isAuthenticated, WAIT_MS);
    const bytes: Buffer[] = [];
    subscriber.ws.on('message', (data: Buffer) => bytes.push(Buffer.from(data)));
    for (const mapName of ['oo_lww_seen', 'oo_or_seen']) {
      subscriber.send({ type: 'QUERY_SUB', payload: { queryId: mapName, mapName, query: {} } });
    }
    await sleep(300);
    const w = wsEngine(server.port, new MemoryStorageAdapter(), token);
    engines.push(w.engine);
    await writeAll(w.engine, 'writer', 'oo_lww_seen', 'oo_or_seen', 'k');
    await waitUntil(() => w.engine.getPendingOpsCount() === 0, WAIT_MS);
    await waitUntil(() => floorsFramesOf(w.out).length > 0, WAIT_MS);
    await sleep(1_000);
    const origin = opsOf(w.out)[0].opOrigin!;
    expect(origin).toMatch(HEX32);
    expect(bytes.length).toBeGreaterThan(0);
    for (const frame of bytes) expect(frame.includes(Buffer.from(origin))).toBe(false);
  });
});

describe('op-origin: a refused op pins its floor and rotates the origin', () => {
  let server: SpawnedServer;
  const adminToken = createTestToken('admin-1', ['admin']);
  const token = createTestToken('user-1', ['USER']);
  let engine: SyncEngine | undefined;

  beforeAll(async () => {
    server = await spawnRustServer({ env: { TOPGUN_ADMIN_SUBJECTS: 'admin-1' } });
    for (const mapPattern of ['oo_allowed', 'oo_allowed_or']) {
      const resp = await fetch(`http://127.0.0.1:${server.port}/api/admin/policies`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${adminToken}` },
        body: JSON.stringify({
          id: `allow-${mapPattern}`,
          mapPattern,
          action: 'write',
          effect: 'allow',
        }),
      });
      expect(resp.ok).toBe(true);
    }
  });
  afterAll(async () => {
    engine?.close();
    await server?.cleanup();
  });

  test('a refused op pins its floor and rotates the origin (LWW and OR)', async () => {
    const w = wsEngine(server.port, new MemoryStorageAdapter(), token, 'refused');
    engine = w.engine;
    const refusals: string[] = [];
    engine.onWriteRejected((r) => refusals.push(r.mapName ?? ''));
    await waitUntil(() => engine!.getConnectionState() === 'CONNECTED', WAIT_MS);
    const hlc = new HLC('refused');
    const t1 = hlc.now();
    await engine.recordOperation('oo_forbidden', 'PUT', 'k', {
      record: { value: 1, timestamp: t1 },
      timestamp: t1,
    }); // 1: refused
    await waitUntil(() => refusals.length === 1, WAIT_MS);
    const t2 = hlc.now();
    await engine.recordOperation('oo_allowed', 'PUT', 'k', {
      record: { value: 2, timestamp: t2 },
      timestamp: t2,
    }); // 2
    const orRecord = new ORMap<string, unknown>(hlc).add('k', { v: 3 });
    await engine.recordOperation('oo_allowed_or', 'OR_ADD', 'k', {
      orRecord,
      timestamp: orRecord.timestamp,
    }); // 3
    await waitUntil(() => engine!.getPendingOpsCount() === 0, WAIT_MS);
    const before = originOf(w.out, '1');
    const after = originOf(w.out, '2');
    expect(before).toMatch(HEX32);
    expect(after).toMatch(HEX32);
    expect(after).not.toBe(before);
    expect(originOf(w.out, '3')).toBe(after);
    await waitUntil(() => (floorsOf(w.out).get(after!) ?? []).includes(4), WAIT_MS);
    expect(Math.max(...(floorsOf(w.out).get(before!) ?? [0]))).toBe(1);
  });
});

describe('op-origin: two tenants writing equal op ids', () => {
  let server: SpawnedServer;
  const engines: SyncEngine[] = [];
  const tenantToken = (sub: string, tenant: string) =>
    jwt.sign({ sub, roles: ['USER'], org_id: tenant }, JWT_SECRET, { expiresIn: '1h' });

  beforeAll(async () => {
    server = await spawnRustServer({ env: { TOPGUN_TENANT_CLAIM: 'org_id' } });
  });
  afterAll(async () => {
    for (const engine of engines) engine.close();
    await server?.cleanup();
  });

  test('origins differ and both writes are applied in their tenants', async () => {
    const tenants = ['ta', 'tb'].map((tenant) => {
      const w = wsEngine(
        server.port,
        new MemoryStorageAdapter(),
        tenantToken(`u-${tenant}`, tenant),
        tenant,
      );
      engines.push(w.engine);
      return { tenant, ...w };
    });
    const tags = new Map<string, string>();
    // Each op is written once the one before it was applied: the server runs the
    // frames of one socket concurrently, so a remove sent at once could be
    // applied before its add.
    for (const t of tenants) {
      tags.set(
        t.tenant,
        await writeAll(t.engine, t.tenant, `${t.tenant}.lww`, `${t.tenant}.or`, 'k', (id) =>
          waitUntil(() => t.control.ackedIds.has(id), WAIT_MS),
        ),
      );
    }
    for (const t of tenants) await waitUntil(() => t.engine.getPendingOpsCount() === 0, WAIT_MS);
    const [a, b] = tenants.map((t) => opsOf(t.out));
    expect(a[0].id).toBe(b[0].id);
    expect(a[0].opOrigin).toMatch(HEX32);
    expect(b[0].opOrigin).toMatch(HEX32);
    expect(a[0].opOrigin).not.toBe(b[0].opOrigin);
    for (const t of tenants) {
      await expectApplied(
        server.port,
        tenantToken(`u-${t.tenant}`, t.tenant),
        `${t.tenant}.lww`,
        `${t.tenant}.or`,
        'k',
        tags.get(t.tenant)!,
      );
    }
  });
});

describe('op-origin: a server restart', () => {
  let dir: string;
  let server: SpawnedServer | undefined;
  let engine: SyncEngine | undefined;
  const token = createTestToken('writer', ['USER']);
  const storeEnv = () => ({
    STORAGE_BACKEND: 'rocksdb',
    TOPGUN_DATA_DIR: path.join(dir, 'topgun-data'),
    TOPGUN_REDB_PATH: path.join(dir, 'topgun.redb'),
    TOPGUN_WAL_DIR: path.join(dir, 'wal'),
    TOPGUN_INDEX_PATH: path.join(dir, 'scalar_indexes.json'),
    TOPGUN_VECTOR_INDEX_PATH: path.join(dir, 'vector_indexes.json'),
  });

  beforeAll(() => {
    dir = fs.mkdtempSync(path.join(os.tmpdir(), 'op-origin-'));
  });
  afterAll(async () => {
    engine?.close();
    await server?.cleanup();
    fs.rmSync(dir, { recursive: true, force: true });
  });

  test('after a server restart the unacked op is resent under its origin and every floor is reported again', async () => {
    server = await spawnRustServer({ env: storeEnv() });
    const port = server.port;
    const w = wsEngine(port, new MemoryStorageAdapter(), token);
    engine = w.engine;
    await writeAll(w.engine, 'writer', 'oo_lww_restart', 'oo_or_restart', 'k'); // ids 1..6
    await waitUntil(() => w.engine.getPendingOpsCount() === 0, WAIT_MS);
    const origin = opsOf(w.out)[0].opOrigin!;
    expect(origin).toMatch(HEX32);
    await waitUntil(() => (floorsOf(w.out).get(origin) ?? []).includes(7), WAIT_MS);

    // Op 7 reaches the server; its ack never reaches the engine, and the server dies.
    w.control.dropAcks = 1;
    let dropped = false;
    w.control.onDrop = () => {
      dropped = true;
    };
    const hlc = new HLC('writer');
    const ts = hlc.now();
    await w.engine.recordOperation('oo_lww_restart', 'PUT', 'late', {
      record: { value: { v: 7 }, timestamp: ts },
      timestamp: ts,
    });
    await waitUntil(() => dropped, WAIT_MS);
    server.process.kill('SIGKILL');
    await sleep(300);
    const sentBefore = w.out.length;
    server = await spawnRustServer({ port, env: storeEnv() });

    await waitUntil(() => w.engine.getPendingOpsCount() === 0, WAIT_MS * 2);
    const after = w.out.slice(sentBefore);
    const resent = opsOf(after).find((op) => op.id === '7');
    expect(resent?.opOrigin).toBe(origin);
    const floors = floorsFramesOf(after).map((f) => f.payload.opOriginFloors);
    expect(floors.length).toBeGreaterThan(0);
    expect(floors[0]).toEqual({ [origin]: 7 });
    await readServer(
      port,
      token,
      'oo_lww_restart',
      'oo_or_restart',
      (l) => l.get('late') !== undefined,
    );
  });
});
