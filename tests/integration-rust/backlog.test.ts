/**
 * Integration: what a client left unsent reaches the server, however much it is, and of
 * two writes of one key the later one wins (TG-SYNC-004 (f)).
 *
 * The server ends a WebSocket connection on a message above 2 MiB and refuses such an
 * HTTP body, so a backlog that went out whole never arrived. Runs the binary named by
 * RUST_SERVER_BINARY. Waits poll with a ceiling.
 */

import { HLC } from '@topgunbuild/core';
import type { WriteRejection } from '@topgunbuild/core';
import { HttpSyncProvider, SyncEngine, TopGunClient } from '@topgunbuild/client';

import {
  createLWWRecord,
  createRustTestClient,
  createTestToken,
  MemoryStorageAdapter,
  spawnRustServer,
  SpawnedServer,
} from './helpers';

const WAIT_MS = 30_000;
type Value = { v: string };

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function until(what: string, probe: () => boolean | Promise<boolean>, ms = WAIT_MS) {
  const deadline = Date.now() + ms;
  while (!(await probe())) {
    if (Date.now() >= deadline) throw new Error(`${what}: not within ${ms} ms`);
    await sleep(20);
  }
}

describe('Integration: a backlog of writes', () => {
  let server: SpawnedServer | undefined;
  let closers: Array<() => unknown> = [];

  afterEach(async () => {
    for (const close of closers) await close();
    closers = [];
    await server?.cleanup();
    server = undefined;
  });

  /** A client of `userId`, or one without a server. */
  async function start(storage: MemoryStorageAdapter, userId?: string): Promise<TopGunClient> {
    const client = new TopGunClient({
      storage,
      backpressure: { maxPendingOps: 100_000 },
      ...(userId && {
        serverUrl: `ws://localhost:${server!.port}/ws`,
        auth: { getToken: async () => createTestToken(userId, ['ADMIN']) },
        backoff: { initialDelayMs: 200, maxDelayMs: 400 },
      }),
    });
    closers.push(() => client.close());
    await client.start();
    return client;
  }

  /** Writes that a session without a server left in its storage. */
  async function stored(mapName: string, values: Record<string, string>) {
    const storage = new MemoryStorageAdapter();
    const client = await start(storage);
    const map = client.getMap<string, Value>(mapName);
    const count = Object.keys(values).length;
    for (const [key, v] of Object.entries(values)) map.set(key, { v });
    await until('the writes are stored', () => client.getPendingOpsCount() === count);
    await client.close();
    return storage;
  }

  /** What the server holds, as a client that never saw it reads it. */
  async function onServer(mapName: string): Promise<Record<string, string>> {
    const client = await start(new MemoryStorageAdapter(), 'reader');
    const rows = await client.queryOnce<Value>(mapName, {});
    await client.close();
    return Object.fromEntries(rows.map(({ _key, v }) => [_key, v]));
  }

  const engineOf = (client: TopGunClient) =>
    (client as unknown as { syncEngine: SyncEngine }).syncEngine;

  /** Opens the stored session on a transport; counts the connections it lost. */
  const transports: Record<string, (storage: MemoryStorageAdapter) => Promise<SyncEngine>> = {
    WebSocket: async (storage) => engineOf(await start(storage, 'writer')),
    HTTP: async (storage) => {
      const hlc = new HLC('http-writer');
      const engine = new SyncEngine({
        nodeId: 'http-writer',
        connectionProvider: new HttpSyncProvider({
          url: `http://127.0.0.1:${server!.port}`,
          clientId: 'http-writer',
          hlc,
          authToken: createTestToken('writer', ['ADMIN']),
          pollIntervalMs: 200,
        }),
        storageAdapter: storage,
        backpressure: { maxPendingOps: 100_000 },
      });
      closers.push(() => engine.close());
      return engine;
    },
  };

  const drained = (storage: MemoryStorageAdapter, ms?: number) =>
    until(
      'every write has its answer',
      async () => (await storage.getPendingOps()).length === 0,
      ms,
    );

  describe.each(['WebSocket', 'HTTP'])('over %s', (transport) => {
    beforeEach(async () => {
      server = await spawnRustServer();
    });

    async function opened(storage: MemoryStorageAdapter) {
      const engine = await transports[transport](storage);
      const losses: string[] = [];
      engine.getConnectionProvider().on('disconnected', () => losses.push('lost'));
      return { engine, losses };
    }

    test('1 000 stored writes of 2.2 KB arrive, on one connection', async () => {
      const values = Object.fromEntries(
        Array.from({ length: 1_000 }, (_, i) => [`k${i}`, `${i}-`.padEnd(2_200, 'x')]),
      );
      const storage = await stored('large', values);
      const { losses } = await opened(storage);
      await drained(storage);
      expect(losses).toEqual([]);
      expect(await onServer('large')).toEqual(values);
    });

    test('a write of 3 MiB is refused once by the client and holds up none of the others', async () => {
      const small = Object.fromEntries(Array.from({ length: 10 }, (_, i) => [`s${i}`, `v${i}`]));
      const storage = await stored('mixed', {
        s0: 'v0',
        big: 'x'.repeat(3 * 1024 * 1024),
        ...small,
      });
      const { engine, losses } = await opened(storage);
      const rejections: WriteRejection[] = [];
      engine.onWriteRejected((rejection) => rejections.push(rejection));
      await drained(storage);
      await sleep(1_000);
      expect(rejections.map(({ key, cause }) => [key, cause])).toEqual([
        ['big', 'value_too_large'],
      ]);
      expect(losses).toEqual([]);
      expect(await onServer('mixed')).toEqual(small);
    });
  });

  test('the first of two writes of a key is refused for the moment: the later one stands', async () => {
    server = await spawnRustServer({
      env: { TOPGUN_OP_RATE_PER_SEC: '1', TOPGUN_OP_RATE_BURST: '50' },
    });
    // Five writes in one frame: at one token a second it stays refused for some seconds.
    const storage = await stored('order', { a: 'a', b: 'b', c: 'c', d: 'd', k: 'older' });

    const raw = await createRustTestClient(server.port, { userId: 'writer', roles: ['ADMIN'] });
    closers.push(() => raw.close());
    await raw.waitForMessage('AUTH_ACK', WAIT_MS);
    const ops = Array.from({ length: 50 }, (_, i) => ({
      id: `drain-${i}`,
      mapName: 'drain',
      opType: 'PUT',
      key: `drain-${i}`,
      record: createLWWRecord({ i }),
    }));
    raw.send({ type: 'OP_BATCH', payload: { ops } });
    await raw.waitForMessage('OP_ACK', WAIT_MS);

    const client = await start(storage, 'writer');
    let refusals = 0;
    engineOf(client).on('message', (message) => {
      const { type, payload } = message as { type: string; payload?: { code?: number } };
      if (type === 'ERROR' && payload?.code === 429) refusals += 1;
    });
    const map = client.getMap<string, Value>('order');
    await until('the first write is refused', () => refusals > 0);
    expect(await storage.getPendingOps()).toHaveLength(5);
    await sleep(2_000);
    map.set('k', { v: 'newer' });
    // The repeat of the refused sync request takes a token too, so the later write may be
    // refused once itself, and is then sent again after another 10 s.
    await drained(storage, 40_000);
    expect(await onServer('order')).toEqual({ a: 'a', b: 'b', c: 'c', d: 'd', k: 'newer' });
    expect(map.get('k')).toEqual({ v: 'newer' });
  }, 90_000);

  test('5 000 writes arrive through a budget of 1 000 a second', async () => {
    server = await spawnRustServer({
      env: { TOPGUN_OP_RATE_PER_SEC: '1000', TOPGUN_OP_RATE_BURST: '1000' },
    });
    const values = Object.fromEntries(Array.from({ length: 5_000 }, (_, i) => [`k${i}`, `${i}`]));
    const storage = await stored('budget', values);
    await start(storage, 'writer');
    await drained(storage, 90_000);
    expect(Object.keys(await onServer('budget'))).toHaveLength(5_000);
  }, 150_000);
});
