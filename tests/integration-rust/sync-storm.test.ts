/**
 * Integration: many clients that open one map at once, as after a server restart, all get
 * the whole map, and the server refuses none of their sync requests (TG-SYNC-006).
 *
 * Runs the binary named by RUST_SERVER_BINARY. Waits poll with a ceiling.
 */

import { TopGunClient, SyncState } from '@topgunbuild/client';

import { spawnRustServer, createTestToken, SpawnedServer } from './helpers';
import { MemoryStorageAdapter } from './helpers/memory-storage';

const CLIENTS = 40;
const ROWS = 2000;
const WAIT_MS = 60_000;

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** Polls until `probe` holds, or goes on at the ceiling: the assertion after it says more. */
async function until(probe: () => boolean): Promise<void> {
  const deadline = Date.now() + WAIT_MS;
  while (!probe() && Date.now() < deadline) await sleep(20);
}

const kinds = {
  LWW: {
    open: (client: TopGunClient) => void client.getMap('big'),
    put: (client: TopGunClient, i: number) => void client.getMap('big').set(`k${i}`, i),
    size: (client: TopGunClient) => client.getMap('big').size,
  },
  OR: {
    open: (client: TopGunClient) => void client.getORMap('big'),
    put: (client: TopGunClient, i: number) => void client.getORMap('big').add(`k${i}`, i),
    size: (client: TopGunClient) => client.getORMap('big').allKeys().length,
  },
};

describe.each(['LWW', 'OR'] as const)('Integration: a storm of sync requests, %s', (name) => {
  const { open, put, size } = kinds[name];
  const opened: TopGunClient[] = [];
  const errors: unknown[] = [];
  let server: SpawnedServer;

  /** `open` runs before the connection. */
  function connect(before?: (client: TopGunClient) => void): TopGunClient {
    const user = `user-${opened.length}`;
    const client = new TopGunClient({
      serverUrl: `ws://localhost:${server.port}/ws`,
      storage: new MemoryStorageAdapter(),
      auth: { getToken: async () => createTestToken(user, ['admin']) },
    });
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the frames of the engine, which is private
    (client as any).syncEngine.on('message', (message: { type: string; payload?: unknown }) => {
      if (message.type === 'ERROR') errors.push(message.payload);
    });
    opened.push(client);
    before?.(client);
    void client.start();
    return client;
  }

  beforeAll(async () => {
    server = await spawnRustServer({ env: { STORAGE_BACKEND: 'null' } });
  });

  afterAll(async () => {
    await Promise.all(opened.map((client) => client.close()));
    await server?.cleanup();
  });

  it(`${CLIENTS} clients hold all ${ROWS} rows and are refused nothing`, async () => {
    const writer = connect();
    await until(() => writer.getConnectionState() === SyncState.CONNECTED);
    for (let i = 0; i < ROWS; i++) put(writer, i);
    // An op is counted only once its commit has ended.
    await sleep(0);
    await until(() => writer.getPendingOpsCount() === 0);
    expect(writer.getPendingOpsCount()).toBe(0);

    const readers = Array.from({ length: CLIENTS }, () => connect(open));
    await until(() => readers.every((client) => size(client) === ROWS) || errors.length > 0);
    expect(errors).toEqual([]);
    expect(readers.map(size)).toEqual(readers.map(() => ROWS));
  }, 150_000);
});
