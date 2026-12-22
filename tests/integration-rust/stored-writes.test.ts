/**
 * Integration: a write an earlier session left unsent reaches the server before a
 * newer write of its key, however late the storage answers (TG-SYNC-004 (f)).
 *
 * The server orders LWW writes by arrival (TG-KEY-001), so the last one to reach
 * it is the value of the key on every device. Runs the binary named by
 * RUST_SERVER_BINARY. Waits poll with a ceiling.
 */

import { TopGunClient, SyncState } from '@topgunbuild/client';
import type { OpLogEntry } from '@topgunbuild/client';

import { spawnRustServer, createTestToken, MemoryStorageAdapter, SpawnedServer } from './helpers';

const WAIT_MS = 15_000;
const MAP = 'stored-writes';
const KEYS = ['k1', 'k2', 'k3'];
const token = createTestToken('admin-1', ['admin']);

type Value = { v: string };

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function until(what: string, probe: () => boolean | Promise<boolean>): Promise<void> {
  const deadline = Date.now() + WAIT_MS;
  while (!(await probe())) {
    if (Date.now() >= deadline) throw new Error(`${what}: not within ${WAIT_MS} ms`);
    await sleep(10);
  }
}

/** Its read of the stored ops is taken when it is asked for, and answered when a test says so. */
class SlowReadStorage extends MemoryStorageAdapter {
  answer: Promise<void> = Promise.resolve();

  override async getPendingOps(): Promise<OpLogEntry[]> {
    const read = [...(await super.getPendingOps())];
    await this.answer;
    return read;
  }
}

describe('Integration: writes stored by an earlier session', () => {
  let server: SpawnedServer;
  const opened: TopGunClient[] = [];

  async function start(storage: MemoryStorageAdapter, online = true): Promise<TopGunClient> {
    const client = new TopGunClient({
      storage,
      ...(online && {
        serverUrl: `ws://localhost:${server.port}/ws`,
        auth: { getToken: async () => token },
        backoff: { initialDelayMs: 200, maxDelayMs: 400 },
      }),
    });
    opened.push(client);
    // Open before the connection, whose sync start pulls the open maps.
    client.getMap<string, Value>(MAP);
    await client.start();
    if (online) {
      await until('the client connects', () => client.getConnectionState() === SyncState.CONNECTED);
    }
    return client;
  }

  beforeAll(async () => {
    server = await spawnRustServer({ env: { TOPGUN_ADMIN_SUBJECTS: 'admin-1' } });
  });

  afterAll(async () => {
    for (const client of opened) await client.close();
    await server?.cleanup();
  });

  test('the newer write wins on the client, on the server and on a fresh client', async () => {
    const storage = new SlowReadStorage();
    const offline = await start(storage, false);
    for (const key of KEYS) offline.getMap<string, Value>(MAP).set(key, { v: 'a' });
    await until('the writes are stored', () => offline.getPendingOpsCount() === KEYS.length);
    await offline.close();

    let answer!: () => void;
    storage.answer = new Promise((resolve) => (answer = resolve));
    const client = await start(storage);
    const map = client.getMap<string, Value>(MAP);
    for (const key of KEYS) map.set(key, { v: 'b' });
    // Time for the newer writes to reach the server, if they were sent now.
    await sleep(300);
    answer();
    await until(
      'every write is acknowledged',
      async () => (await storage.getPendingOps()).length === 0,
    );
    expect(client.getPendingOpsCount()).toBe(0);

    const expected = Object.fromEntries(KEYS.map((key) => [key, { v: 'b' }]));
    const held = (of: TopGunClient) =>
      Object.fromEntries(KEYS.map((key) => [key, of.getMap<string, Value>(MAP).get(key)]));
    const fresh = await start(new MemoryStorageAdapter());
    const rows = await fresh.queryOnce<Value>(MAP, {});
    expect(Object.fromEntries(rows.map(({ _key, v }) => [_key, { v }]))).toEqual(expected);
    await until('the fresh client is synced', () =>
      Object.values(held(fresh)).every((value) => value !== undefined),
    );
    expect(held(fresh)).toEqual(expected);
    expect(held(client)).toEqual(expected);
    for (const key of KEYS) {
      expect(((await storage.get(`${MAP}:${key}`)) as { value: Value }).value).toEqual({ v: 'b' });
    }
  });
});
