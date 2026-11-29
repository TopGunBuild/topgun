/**
 * The op budget belongs to a caller, not to a connection (TG-RATE-002), on the
 * shipped binary: the variables TOPGUN_OP_RATE_PER_SEC and TOPGUN_OP_RATE_BURST
 * set it, and WebSocket connections and HTTP `/sync` requests of one principal
 * draw on it together.
 *
 * Every server here refills one token per second up to 50, so what a test spends
 * in its first seconds stays spent for the rest of it. A wait that runs out fails
 * the test; nothing is concluded from one.
 *
 * The HTTP case runs the client's SyncEngine over HttpSyncProvider, the engine
 * and the transport of a client that cannot hold a WebSocket: TopGunClient itself
 * takes no connection provider.
 */

import { HLC, deserialize, serialize } from '@topgunbuild/core';
import { HttpSyncProvider, SyncEngine } from '@topgunbuild/client';

import {
  createLWWRecord,
  createRustTestClient,
  createTestToken,
  MemoryStorageAdapter,
  spawnRustServer,
  SpawnedServer,
  TestClient,
  waitUntil,
} from './helpers';

const BURST = 50;
const WAIT_MS = 8_000;

function spawnLimited(): Promise<SpawnedServer> {
  return spawnRustServer({
    env: { TOPGUN_OP_RATE_PER_SEC: '1', TOPGUN_OP_RATE_BURST: String(BURST) },
  });
}

/** `n` writes to `mapName`, with ids and keys of their own under `tag`. */
function ops(mapName: string, tag: string, n: number) {
  return Array.from({ length: n }, (_, i) => ({
    id: `${tag}-${i}`,
    mapName,
    opType: 'PUT',
    key: `${tag}-${i}`,
    record: createLWWRecord({ tag, i }),
  }));
}

async function connect(port: number, userId: string): Promise<TestClient> {
  const client = await createRustTestClient(port, { userId, roles: ['ADMIN'] });
  await client.waitForMessage('AUTH_ACK', WAIT_MS);
  return client;
}

const refusals = (client: TestClient) =>
  client.messages.filter((m) => m.type === 'ERROR' && (m.payload?.code === 429 || m.code === 429));

/** Sends one OP_BATCH and waits until the server has acknowledged it. */
async function writeAcked(client: TestClient, mapName: string, tag: string, n: number) {
  client.send({ type: 'OP_BATCH', payload: { ops: ops(mapName, tag, n) } });
  const lastId = `${tag}-${n - 1}`;
  await waitUntil(
    () => client.messages.some((m) => m.type === 'OP_ACK' && m.payload?.lastId === lastId),
    WAIT_MS,
  );
}

/** Sends one OP_BATCH and waits until the server has refused it. */
async function writeRefused(client: TestClient, mapName: string, tag: string, n: number) {
  const before = refusals(client).length;
  client.send({ type: 'OP_BATCH', payload: { ops: ops(mapName, tag, n) } });
  await waitUntil(() => refusals(client).length > before, WAIT_MS);
}

function postSync(port: number, token: string, operations: unknown[]): Promise<Response> {
  const body = serialize({
    clientId: 'raw-http',
    clientHlc: { millis: Date.now(), counter: 0, nodeId: 'raw-http' },
    operations,
  });
  return fetch(`http://127.0.0.1:${port}/sync`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/msgpack', Authorization: `Bearer ${token}` },
    body: Buffer.from(body),
  });
}

/** The keys the server holds of `mapName`, read as `userId`. */
async function serverKeys(port: number, userId: string, mapName: string): Promise<string[]> {
  const reader = await connect(port, userId);
  try {
    reader.send({
      type: 'QUERY_SUB',
      payload: { queryId: `q-${mapName}`, mapName, query: {} },
    });
    const response = await reader.waitForMessage('QUERY_RESP', WAIT_MS);
    return response.payload.results.map((r: { key: string }) => r.key).sort();
  } finally {
    reader.close();
  }
}

/** `topgun_op_rate_refusals_total` of `transport`; `null` when the series is absent. */
async function refusalsMetric(port: number, transport: 'ws' | 'http'): Promise<number | null> {
  const text = await (await fetch(`http://127.0.0.1:${port}/metrics`)).text();
  const series = `topgun_op_rate_refusals_total{transport="${transport}"} `;
  const line = text.split('\n').find((l) => l.startsWith(series));
  return line ? Number(line.slice(series.length)) : null;
}

describe('Integration: one op budget per subject (TG-RATE-002)', () => {
  let server: SpawnedServer;
  let clients: TestClient[];

  beforeEach(async () => {
    clients = [];
    server = await spawnLimited();
  });

  afterEach(async () => {
    for (const client of clients) client.close();
    await server.cleanup();
  });

  async function open(userId: string): Promise<TestClient> {
    const client = await connect(server.port, userId);
    clients.push(client);
    return client;
  }

  test('three connections of one subject share one budget', async () => {
    expect(await refusalsMetric(server.port, 'ws')).toBe(0);
    expect(await refusalsMetric(server.port, 'http')).toBe(0);

    const tabs = [await open('alice'), await open('alice'), await open('alice')];
    for (const [i, n] of [17, 17, 16].entries()) {
      await writeAcked(tabs[i], 'shared', `drain-${i}`, n);
    }
    const drainedAt = Date.now();

    // 20 ops are more than the 10 tokens that refill within 10 s of the drain.
    await Promise.all(tabs.map((tab, i) => writeRefused(tab, 'shared', `over-${i}`, 20)));
    expect(Date.now() - drainedAt).toBeLessThan(10_000);
    for (const tab of tabs) {
      expect(refusals(tab)).toHaveLength(1);
      expect(tab.ws.readyState).toBe(tab.ws.OPEN);
    }
    expect(await refusalsMetric(server.port, 'ws')).toBe(3);
  });

  test('a /sync flood is answered 429 with Retry-After and applies nothing of what it refuses', async () => {
    const token = createTestToken('alice', ['ADMIN']);
    const started = Date.now();
    const acceptedTags: string[] = [];
    let refused = 0;
    for (let i = 0; i < 15; i++) {
      const tag = `flood-${String(i).padStart(2, '0')}`;
      const response = await postSync(server.port, token, ops('flood', tag, 10));
      if (response.status === 200) {
        acceptedTags.push(tag);
        const decoded = deserialize<any>(new Uint8Array(await response.arrayBuffer()));
        expect(decoded.ack?.lastId).toBe(`${tag}-9`);
      } else {
        refused += 1;
        expect(response.status).toBe(429);
        const retryAfter = response.headers.get('retry-after');
        expect(retryAfter).toMatch(/^[1-9][0-9]*$/);
        expect(response.headers.get('content-type')).toBe('application/json');
        expect(await response.json()).toEqual({
          code: 429,
          message: 'rate limit exceeded, slow down',
        });
      }
    }
    const elapsedS = (Date.now() - started) / 1000;
    expect(acceptedTags.length).toBeGreaterThanOrEqual(BURST / 10);
    expect(acceptedTags.length).toBeLessThanOrEqual(Math.floor((BURST + elapsedS) / 10));
    expect(refused).toBe(15 - acceptedTags.length);

    const applied = acceptedTags.flatMap((tag) => ops('flood', tag, 10).map((op) => op.key));
    expect(await serverKeys(server.port, 'reader', 'flood')).toEqual(applied.sort());
    expect(await refusalsMetric(server.port, 'http')).toBe(refused);
    expect(await refusalsMetric(server.port, 'ws')).toBe(0);
  });

  test('a /sync request finds the budget its principal spent on a WebSocket', async () => {
    const tab = await open('alice');
    await writeAcked(tab, 'both', 'ws', BURST);
    const response = await postSync(
      server.port,
      createTestToken('alice', ['ADMIN']),
      ops('both', 'http', 20),
    );
    expect(response.status).toBe(429);
    expect(await refusalsMetric(server.port, 'http')).toBe(1);
  });

  test('a second subject is not held to the budget the first spent', async () => {
    const alice = await open('alice');
    const bob = await open('bob');
    await writeAcked(alice, 'split', 'alice', BURST);
    await writeAcked(bob, 'split', 'bob', BURST);
    expect(refusals(bob)).toHaveLength(0);

    // The first is still drained.
    await writeRefused(alice, 'split', 'alice-over', 20);
    expect(await refusalsMetric(server.port, 'ws')).toBe(1);
  });

  test('the operations of a refused HTTP client request arrive once the budget refills', async () => {
    const WRITES = 10;
    const token = createTestToken('alice', ['ADMIN']);
    let opsRefused = 0;
    // The op ids of every request the server did not refuse.
    const opsNotRefused: string[] = [];
    const hlc = new HLC('http-writer');
    const provider = new HttpSyncProvider({
      url: `http://127.0.0.1:${server.port}`,
      clientId: 'http-writer',
      hlc,
      authToken: token,
      pollIntervalMs: 300,
      fetchImpl: async (input, init) => {
        const response = await fetch(input, init);
        const sent = deserialize<any>(new Uint8Array(init!.body as ArrayBuffer));
        const ids = (sent.operations ?? []).map((op: { id: string }) => op.id);
        if (response.status === 429) opsRefused += ids.length;
        else opsNotRefused.push(...ids);
        return response;
      },
    });
    const engine = new SyncEngine({
      nodeId: 'http-writer',
      connectionProvider: provider,
      storageAdapter: new MemoryStorageAdapter(),
      heartbeat: { enabled: false },
    });
    try {
      await waitUntil(() => engine.getConnectionState() === 'CONNECTED', WAIT_MS);

      // Spend what is left, whatever the polls so far have taken.
      let drained = false;
      for (let i = 0; i < 4 * BURST && !drained; i++) {
        const response = await postSync(server.port, token, ops('drain', `d-${i}`, 5));
        drained = response.status === 429;
      }
      expect(drained).toBe(true);

      const write = (key: string) => {
        const timestamp = hlc.now();
        return engine.recordOperation('converge', 'PUT', key, {
          record: { value: { key }, timestamp },
          timestamp,
        });
      };
      // Polls are refused meanwhile, so some of these writes may be made while the
      // engine is disconnected; they are flushed when it recovers.
      const keys = Array.from({ length: WRITES }, (_, i) => `k-${i}`);
      const ids: string[] = [];
      for (const key of keys) ids.push(await write(key));
      expect(engine.getPendingOpsCount()).toBe(WRITES);

      // A refused request takes no tokens, so the budget refills to the cost of
      // the writes while the polls are refused.
      await waitUntil(() => engine.getPendingOpsCount() === 0, 30_000);
      expect(opsRefused).toBeGreaterThan(0);

      // A client whose polls are refused more often than not still sends what is
      // written after a recovery.
      ids.push(await write('later'));
      await waitUntil(() => engine.getPendingOpsCount() === 0, 30_000);

      expect(await serverKeys(server.port, 'reader', 'converge')).toEqual(
        [...keys, 'later'].sort(),
      );
      expect([...opsNotRefused].sort()).toEqual([...ids].sort());
      expect(await refusalsMetric(server.port, 'http')).toBeGreaterThan(0);
    } finally {
      engine.close();
    }
  });
});
