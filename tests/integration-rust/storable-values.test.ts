/**
 * Integration: what one client writes is what every other client reads (TG-VAL-001),
 * against the release binary. A Date arrives as its ISO text on every way a value takes:
 * a live query, the walk of a sync and a one-shot query.
 *
 * Runs the binary named by RUST_SERVER_BINARY. Waits poll with a ceiling.
 */

import { Predicates } from '@topgunbuild/core';
import { TopGunClient, SyncState } from '@topgunbuild/client';

import { spawnRustServer, createTestToken, SpawnedServer } from './helpers';
import { MemoryStorageAdapter } from './helpers/memory-storage';

const WAIT_MS = 15_000;
const MAP = 'dated';
const LIST = 'dated-list';
type Row = { at: unknown; n: number };

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** Polls until `probe` holds, or goes on at the ceiling: the assertion after it says more. */
async function until(probe: () => boolean): Promise<void> {
  const deadline = Date.now() + WAIT_MS;
  while (!probe() && Date.now() < deadline) await sleep(10);
}

const hour = (n: number) => new Date(Date.UTC(2026, 11, 22, n));
/** The order by time is not the order by key, nor the one of the writes. */
const HOURS = { a: 3, b: 1, c: 2 };
const stored = Object.fromEntries(
  Object.entries(HOURS).map(([key, n]) => [key, { at: hour(n).toISOString(), n }]),
);

describe('Integration: a Date is the same for every client (TG-VAL-001)', () => {
  let server: SpawnedServer;
  const opened: TopGunClient[] = [];

  beforeAll(async () => {
    server = await spawnRustServer();
  });

  afterAll(async () => {
    await Promise.all(opened.map((client) => client.close()));
    await server.cleanup();
  });

  /** `open` runs before the connection, so what it opens is filled by the sync's walk. */
  async function connect(open?: (client: TopGunClient) => void): Promise<TopGunClient> {
    const client = new TopGunClient({
      serverUrl: `ws://localhost:${server.port}/ws`,
      storage: new MemoryStorageAdapter(),
      auth: { getToken: async () => createTestToken('admin-1', ['admin']) },
    });
    opened.push(client);
    open?.(client);
    await client.start();
    await until(() => client.getConnectionState() === SyncState.CONNECTED);
    expect(client.getConnectionState()).toBe(SyncState.CONNECTED);
    return client;
  }

  it('from one client over the server to two others', async () => {
    const [a, b] = [await connect(), await connect()];
    const filter = {
      predicate: Predicates.greaterThan('at', hour(1)),
      sort: { at: 'asc' as const },
      limit: 2,
    };
    const live = b.query<Row>(MAP, filter);
    live.subscribe(() => undefined);
    await live.whenSettled();
    // The server tells a client only of the maps it has a query on, from the time it has it.
    const listQuery = b.query(LIST, {});
    listQuery.subscribe(() => undefined);
    await listQuery.whenSettled();
    const [mapOfB, listOfB] = [b.getMap<string, Row>(MAP), b.getORMap<string, Row>(LIST)];

    const [mapOfA, listOfA] = [a.getMap<string, Row>(MAP), a.getORMap<string, Row>(LIST)];
    for (const [key, n] of Object.entries(HOURS)) mapOfA.set(key, { at: hour(n), n });
    listOfA.add('k', { at: hour(4), n: 4 });
    // An op is counted only once its commit has ended.
    await sleep(0);
    await until(() => a.getPendingOpsCount() === 0);
    expect(a.getPendingOpsCount()).toBe(0);

    const rows = [
      { _key: 'c', ...stored.c },
      { _key: 'a', ...stored.a },
    ];
    await until(() => live.getSnapshot().length === 2);
    expect(live.getSnapshot()).toEqual(rows);
    expect(await b.queryOnce<Row>(MAP, filter)).toEqual(rows);

    // C comes when all is written, so its maps are filled by the walk alone.
    const c = await connect((client) => {
      client.getMap(MAP);
      client.getORMap(LIST);
    });
    const [mapOfC, listOfC] = [c.getMap<string, Row>(MAP), c.getORMap<string, Row>(LIST)];
    for (const [map, list] of [
      [mapOfA, listOfA],
      [mapOfB, listOfB],
      [mapOfC, listOfC],
    ] as const) {
      await until(() => map.size === 3 && list.get('k').length === 1);
      expect(Object.fromEntries(map.entries())).toEqual(stored);
      expect(list.get('k')).toEqual([{ at: hour(4).toISOString(), n: 4 }]);
    }
  });
});
