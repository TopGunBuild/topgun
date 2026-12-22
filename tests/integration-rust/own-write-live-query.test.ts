/**
 * Integration: a client's live query shows the client's own LWW writes at once,
 * never falls back to an older value while one is in flight, and ends on the
 * server's rows (TG-LIVE-008), against the release binary.
 *
 * What a query shows is taken from every emission and every change event, not
 * from the last one: an older value shown for one turn is the failure.
 *
 * Runs the binary named by RUST_SERVER_BINARY. Waits poll with a ceiling.
 */

import { TopGunClient, SyncState } from '@topgunbuild/client';
import type { QueryFilter, QueryHandle, QueryResultItem } from '@topgunbuild/client';

import { spawnRustServer, createTestToken, SpawnedServer } from './helpers';
import { MemoryStorageAdapter } from './helpers/memory-storage';

const WAIT_MS = 15_000;
const READ_ONLY = 'own-live-read-only';
const adminToken = createTestToken('admin-1', ['admin']);
const userToken = createTestToken('user-1', ['USER']);

type Row = { v?: string; n?: number };
type Shown = [string, Row][];

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function until(what: string, probe: () => boolean): Promise<void> {
  const deadline = Date.now() + WAIT_MS;
  while (!probe()) {
    if (Date.now() >= deadline) throw new Error(`${what}: not within ${WAIT_MS} ms`);
    await sleep(10);
  }
}

const listed = (rows: QueryResultItem<Row>[]): Shown =>
  rows.map(({ _key, ...row }) => [_key, row as Row]);

/** The provider of a client's connection, to cut it and to keep it down. */
function providerOf(client: TopGunClient) {
  return (
    client as unknown as {
      syncEngine: {
        webSocketManager: {
          connectionProvider: { url: string; forceReconnect(): void; send(data: unknown): void };
        };
      };
    }
  ).syncEngine.webSocketManager.connectionProvider;
}

/** A live query and everything it shows. */
class View {
  readonly lists: Shown[] = [];
  readonly changes: [string, Row | undefined][] = [];

  private constructor(readonly handle: QueryHandle<Row>) {}

  static async open(client: TopGunClient, mapName: string, filter: QueryFilter): Promise<View> {
    const view = new View(client.query<Row>(mapName, filter));
    view.handle.onDelta((changes) => {
      for (const { type, key, value } of changes) {
        view.changes.push([key, type === 'remove' ? undefined : value]);
      }
    });
    view.handle.subscribe((rows) => view.lists.push(listed(rows)));
    await view.handle.whenSettled();
    return view;
  }

  rows(): Shown {
    return listed(this.handle.getSnapshot());
  }

  /** The different rows `key` is shown as from now on, in the order they first came. */
  watch(key: string): () => (Row | undefined)[] {
    const from = [this.lists.length, this.changes.length];
    const now = Object.fromEntries(this.rows())[key];
    return () => {
      const shown = [
        now,
        ...this.changes.slice(from[1]).flatMap(([k, row]) => (k === key ? [row] : [])),
        ...this.lists.slice(from[0]).map((rows) => Object.fromEntries(rows)[key]),
      ];
      return [...new Map(shown.map((row) => [JSON.stringify(row), row])).values()];
    };
  }

  /** Every own write was passed, refused or resolved, and what it changed was emitted. */
  async resolved(): Promise<void> {
    const { overlays } = this.handle as unknown as { overlays: Map<string, unknown> };
    await until('every own write is resolved', () => overlays.size === 0);
    await sleep(5);
  }
}

describe('Integration: own writes in live queries (TG-LIVE-008)', () => {
  let server: SpawnedServer;
  /** Writes the foreign rows and reads what the server holds. */
  let other: TopGunClient;
  const opened: TopGunClient[] = [];

  const online = (client: TopGunClient) =>
    until('the client connects', () => client.getConnectionState() === SyncState.CONNECTED);

  async function connect(token = adminToken): Promise<TopGunClient> {
    const client = new TopGunClient({
      serverUrl: `ws://localhost:${server.port}/ws`,
      storage: new MemoryStorageAdapter(),
      auth: { getToken: async () => token },
      backoff: { initialDelayMs: 200, maxDelayMs: 400 },
    });
    opened.push(client);
    await client.start();
    await online(client);
    return client;
  }

  /** Writes from the other client, and waits until the server acknowledged them. */
  async function seed(mapName: string, rows: Record<string, Row>): Promise<void> {
    for (const [key, row] of Object.entries(rows)) other.getMap<string, Row>(mapName).set(key, row);
    // A write counts as pending only once its commit resolved, after the current turn.
    await sleep(0);
    await until('the seed is acknowledged', () => other.getPendingOpsCount() === 0);
    await sleep(0);
  }

  const onServer = async (mapName: string, filter: QueryFilter = {}): Promise<Shown> =>
    listed(await other.queryOnce<Row>(mapName, filter));

  beforeAll(async () => {
    server = await spawnRustServer({ env: { TOPGUN_ADMIN_SUBJECTS: 'admin-1' } });
    const resp = await fetch(`http://localhost:${server.port}/api/admin/policies`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${adminToken}` },
      body: JSON.stringify({
        id: 'read-only',
        mapPattern: READ_ONLY,
        action: 'read',
        effect: 'allow',
      }),
    });
    if (!resp.ok) throw new Error(`policy failed: ${resp.status} ${await resp.text()}`);
    other = await connect();
  });

  afterAll(async () => {
    for (const client of opened) await client.close();
    await server?.cleanup();
  });

  test('a write enters and leaves a limited window at once, and the server fills it', async () => {
    const mapName = 'own-live-window';
    const filter: QueryFilter = { sort: { n: 'asc' }, limit: 3 };
    await seed(mapName, { a: { n: 10 }, b: { n: 20 }, c: { n: 30 }, d: { n: 40 } });
    const client = await connect();
    const view = await View.open(client, mapName, filter);
    const keys = () => view.rows().map(([key]) => key);
    expect(keys()).toEqual(['a', 'b', 'c']);
    const map = client.getMap<string, Row>(mapName);

    map.set('k', { n: 5 });
    // In the step of the write: nothing was sent yet, so nothing can be acknowledged.
    expect(keys()).toEqual(['k', 'a', 'b']);
    const entered = view.watch('k');
    await view.resolved();
    expect(entered()).toEqual([{ n: 5 }]);
    expect(view.rows()).toEqual(await onServer(mapName, filter));

    // It sorts last of the rows held, so it is shown until the server, which holds
    // the row after it, says that it left.
    map.set('k', { n: 99 });
    const resorted = view.watch('k');
    await view.resolved();
    await until('the promoted row', () => keys().includes('c'));
    expect(resorted()).toEqual([{ n: 99 }, undefined]);
    expect(view.rows()).toEqual(await onServer(mapName, filter));

    map.set('k', { n: 5 });
    await view.resolved();
    expect(keys()).toEqual(['k', 'a', 'b']);
    map.remove('k');
    expect(keys()).toEqual(['a', 'b']);
    const removed = view.watch('k');
    await view.resolved();
    await until('the promoted row', () => keys().includes('c'));
    expect(removed()).toEqual([undefined]);
    expect(view.rows()).toEqual(await onServer(mapName, filter));
  });

  test('a write a policy denies leaves the view, and the map keeps it', async () => {
    await seed(READ_ONLY, { k: { v: 'before' } });
    const client = await connect(userToken);
    const view = await View.open(client, READ_ONLY, {});
    const shown = view.watch('k');

    client.getMap<string, Row>(READ_ONLY).set('k', { v: 'denied' });
    expect(view.rows()).toEqual([['k', { v: 'denied' }]]);
    await view.resolved();
    expect(view.lists.at(-1)).toEqual([['k', { v: 'before' }]]);
    expect(shown()).toEqual([{ v: 'before' }, { v: 'denied' }]);
    expect(view.rows()).toEqual(await onServer(READ_ONLY));
    expect(client.getMap<string, Row>(READ_ONLY).get('k')).toEqual({ v: 'denied' });
  });

  test('writes made offline show at once and stay through the reconnect', async () => {
    const mapName = 'own-live-offline';
    const before = { v: 'before' };
    await seed(mapName, { changed: before, removed: before, theirs: before });
    const client = await connect();
    const view = await View.open(client, mapName, {});
    const provider = providerOf(client);
    const { url } = provider;
    provider.url = 'ws://localhost:1/ws';
    provider.forceReconnect();
    expect(client.getConnectionState()).not.toBe(SyncState.CONNECTED);

    const map = client.getMap<string, Row>(mapName);
    for (const v of ['first', 'second', 'offline']) map.set('changed', { v });
    map.set('added', { v: 'offline' });
    map.remove('removed');
    expect(view.rows()).toEqual([
      ['added', { v: 'offline' }],
      ['changed', { v: 'offline' }],
      ['theirs', before],
    ]);
    // After the turn's one emission, whose change events name the older values too.
    await sleep(0);
    const shown = ['changed', 'added', 'removed'].map((key) => view.watch(key));
    await seed(mapName, { changed: { v: 'online' }, theirs: { v: 'online' } });

    provider.url = url;
    provider.forceReconnect();
    await online(client);
    await view.resolved();
    expect(shown.map((rows) => rows())).toEqual([
      [{ v: 'offline' }],
      [{ v: 'offline' }],
      [undefined],
    ]);
    expect(view.rows()).toEqual([
      ['added', { v: 'offline' }],
      ['changed', { v: 'offline' }],
      ['theirs', { v: 'online' }],
    ]);
    expect(view.rows()).toEqual((await onServer(mapName)).sort(([a], [b]) => (a < b ? -1 : 1)));
  });

  test('of several writes of one key, no older one shows after the newest', async () => {
    const mapName = 'own-live-burst';
    const client = await connect();
    const view = await View.open(client, mapName, {});
    const map = client.getMap<string, Row>(mapName);

    // Each write is made in the step of the ack of the one before: the server may apply
    // two frames of one connection in either order, and then an older write shown last
    // is its result. The older write's frame mostly comes after its ack, so it finds the
    // next write unresolved.
    let round = 0;
    let made = 0;
    const next = () => map.set('k', { v: `${round}-${++made}` });
    const stop = view.handle.onSyncStateChange((states) => {
      if (made > 0 && made < 5 && states.get('k') === 'synced') next();
    });
    for (; round < 20; round++) {
      made = 0;
      next();
      await until('the fifth write', () => made === 5);
      await view.resolved();
      const newest = `${round}-5`;
      const changes = view.changes.map(([, row]) => row?.v);
      const lists = view.lists.map((rows) => rows[0]?.[1].v);
      for (const shown of [changes, lists]) {
        expect(shown).toContain(newest);
        expect(new Set(shown.slice(shown.indexOf(newest)))).toEqual(new Set([newest]));
      }
    }
    stop();

    // Written in one turn, in whatever order the server applies them, the query ends
    // on the server's row.
    for (let turn = 0; turn < 10; turn++) {
      for (let i = 1; i <= 5; i++) map.set('k', { v: `turn-${turn}-${i}` });
      await sleep(0);
      await until('the writes are acknowledged', () => client.getPendingOpsCount() === 0);
      const rows = JSON.stringify(await onServer(mapName));
      await until("the server's row", () => JSON.stringify(view.rows()) === rows);
    }
    await view.resolved();
    expect(view.rows()).toEqual(await onServer(mapName));
  });

  test('a connection cut right after a write was sent brings no older value back', async () => {
    const mapName = 'own-live-cut';
    await seed(mapName, { k: { v: 'before' } });
    const client = await connect();
    const view = await View.open(client, mapName, {});
    const map = client.getMap<string, Row>(mapName);
    const provider = providerOf(client);
    const send = provider.send.bind(provider);
    let sent = 0;
    provider.send = (data) => {
      sent += 1;
      send(data);
    };

    // The cut falls before, among and after the write's ack and frame.
    for (const [cut, delay] of [0, 0, 1, 2, 5].entries()) {
      const already = sent;
      map.set('k', { v: `cut-${cut}` });
      const shown = view.watch('k');
      while (sent === already) await Promise.resolve();
      if (delay > 0) await sleep(delay);
      provider.forceReconnect();
      await online(client);
      await until('the write is acknowledged', () => client.getPendingOpsCount() === 0);
      await view.resolved();
      expect(shown()).toEqual([{ v: `cut-${cut}` }]);
      expect(view.rows()).toEqual(await onServer(mapName));
    }
  });
});
