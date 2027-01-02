import { SyncState, TopGunClient } from '@topgunbuild/client';
import type { JournalEvent } from '@topgunbuild/core';

import {
  createRustTestClient,
  createRustTestContext,
  createLWWRecord,
  createTestToken,
  MemoryStorageAdapter,
  spawnRustServer,
  SpawnedServer,
  waitForSync,
  waitUntil,
  RustTestContext,
  TestClient,
} from './helpers';
import { CutProxy } from './helpers/cut-proxy';

async function write(client: TestClient, mapName: string, key: string): Promise<void> {
  client.messages.length = 0;
  client.send({
    type: 'CLIENT_OP',
    payload: {
      id: `jp-${mapName}-${key}`,
      mapName,
      opType: 'PUT',
      key,
      record: createLWWRecord({ key }),
    },
  });
  await client.waitForMessage('OP_ACK');
}

/**
 * Event Journal end-to-end (TS wire protocol → Rust server).
 *
 * Proves the write-path wiring that getEventJournal / useEventJournal depend on:
 * a CLIENT_OP applied on the server is appended to the journal and pushed to
 * matching JOURNAL_SUBSCRIBE connections as a single-nested JOURNAL_EVENT, and
 * is retrievable via JOURNAL_READ. Before this wiring the server never called
 * append(), so subscribers received nothing and reads were always empty — the
 * silent dark-feature this closes (TODO-459; the journal slice of TODO-464).
 */
describe('Integration: Event Journal (Rust Server)', () => {
  let ctx: RustTestContext;

  beforeAll(async () => {
    ctx = await createRustTestContext(2);
  });

  afterAll(async () => {
    await ctx.cleanup();
  });

  test('JOURNAL_SUBSCRIBE receives a JOURNAL_EVENT push after a server write', async () => {
    const [writer, watcher] = ctx.clients;

    watcher.messages.length = 0;
    watcher.send({
      type: 'JOURNAL_SUBSCRIBE',
      requestId: 'sub-1',
      mapName: 'todos',
    });
    // JOURNAL_SUBSCRIBE has no ack; give the persistence service time to register
    // the subscription before the write triggers the push.
    await waitForSync(200);

    writer.send({
      type: 'CLIENT_OP',
      payload: {
        id: 'jop-1',
        mapName: 'todos',
        opType: 'PUT',
        key: 'todo-1',
        record: createLWWRecord({ title: 'Write the journal test', done: false }),
      },
    });

    const evt = await watcher.waitForMessage('JOURNAL_EVENT');
    expect(evt).toBeDefined();
    // Single-nested wire shape: `event` IS the JournalEventData (not event.event).
    expect(evt.event).toBeDefined();
    expect(evt.event.event).toBeUndefined();
    expect(evt.event.type).toBe('PUT');
    expect(evt.event.mapName).toBe('todos');
    expect(evt.event.key).toBe('todo-1');
    // Sequence is a monotonic string assigned by the store.
    expect(typeof evt.event.sequence).toBe('string');
    expect(Number(evt.event.sequence)).toBeGreaterThan(0);
  });

  test('JOURNAL_READ returns appended events', async () => {
    const [writer] = ctx.clients;

    writer.send({
      type: 'CLIENT_OP',
      payload: {
        id: 'jop-read-1',
        mapName: 'orders',
        opType: 'PUT',
        key: 'order-1',
        record: createLWWRecord({ total: 42 }),
      },
    });
    await writer.waitForMessage('OP_ACK');
    await waitForSync(150);

    writer.messages.length = 0;
    writer.send({
      type: 'JOURNAL_READ',
      requestId: 'read-1',
      fromSequence: '0',
      limit: 100,
      mapName: 'orders',
    });

    const resp = await writer.waitForMessage('JOURNAL_READ_RESPONSE');
    expect(resp.requestId).toBe('read-1');
    expect(Array.isArray(resp.events)).toBe(true);
    const orderEvents = resp.events.filter((e: { mapName: string }) => e.mapName === 'orders');
    expect(orderEvents.length).toBeGreaterThanOrEqual(1);
    expect(orderEvents.some((e: { key: string }) => e.key === 'order-1')).toBe(true);
  });

  test('a REMOVE is journaled as a DELETE event', async () => {
    const [writer, watcher] = ctx.clients;

    watcher.messages.length = 0;
    watcher.send({
      type: 'JOURNAL_SUBSCRIBE',
      requestId: 'sub-del',
      mapName: 'inbox',
      types: ['DELETE'],
    });
    await waitForSync(200);

    // A PUT then a REMOVE on the same key; the type filter must drop the PUT and
    // deliver only the DELETE.
    writer.send({
      type: 'CLIENT_OP',
      payload: {
        id: 'jop-del-put',
        mapName: 'inbox',
        opType: 'PUT',
        key: 'msg-1',
        record: createLWWRecord({ body: 'hi' }),
      },
    });
    await writer.waitForMessage('OP_ACK');

    writer.send({
      type: 'CLIENT_OP',
      payload: {
        id: 'jop-del-rm',
        mapName: 'inbox',
        opType: 'REMOVE',
        key: 'msg-1',
        record: null,
      },
    });

    const evt = await watcher.waitForMessage('JOURNAL_EVENT');
    expect(evt.event.type).toBe('DELETE');
    expect(evt.event.mapName).toBe('inbox');
    expect(evt.event.key).toBe('msg-1');
  });
});

/**
 * A journal read or subscription that names no map spans every map, so the
 * server keeps from it the events of maps the reader may not read. Policy:
 * allow read and write on every map, deny read on `secret`.
 */
describe('Integration: Event Journal under a read policy (Rust Server)', () => {
  let ctx: RustTestContext;

  async function createPolicy(policy: object): Promise<void> {
    const resp = await fetch(`http://localhost:${ctx.port}/api/admin/policies`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Authorization: `Bearer ${createTestToken('admin-setup', ['admin'])}`,
      },
      body: JSON.stringify(policy),
    });
    if (!resp.ok) {
      throw new Error(`policy ${JSON.stringify(policy)}: HTTP ${resp.status} ${await resp.text()}`);
    }
  }

  beforeAll(async () => {
    ctx = await createRustTestContext(2);
    await createPolicy({ id: 'read-all', mapPattern: '*', action: 'read', effect: 'allow' });
    await createPolicy({ id: 'write-all', mapPattern: '*', action: 'write', effect: 'allow' });
    await createPolicy({ id: 'deny-secret', mapPattern: 'secret', action: 'read', effect: 'deny' });
  });

  afterAll(async () => {
    await ctx.cleanup();
  });

  test('JOURNAL_SUBSCRIBE without a map is not pushed events of a map it may not read', async () => {
    const [writer, watcher] = ctx.clients;

    watcher.messages.length = 0;
    watcher.send({ type: 'JOURNAL_SUBSCRIBE', requestId: 'sub-all' });
    await waitForSync(200);

    await write(writer, 'secret', 'live-s');
    await write(writer, 'public', 'live-p');

    const evt = await watcher.waitForMessage('JOURNAL_EVENT');
    expect(evt.event.mapName).toBe('public');
    // The secret write was applied first; give a stray push time to arrive.
    await waitForSync(200);
    const pushed = watcher.messages
      .filter((m) => m.type === 'JOURNAL_EVENT')
      .map((m) => m.event.mapName);
    expect(pushed).toEqual(['public']);
  });

  test('JOURNAL_READ without a map returns only events of maps it may read', async () => {
    const [writer] = ctx.clients;

    await write(writer, 'secret', 'read-s');
    await write(writer, 'public', 'read-p');

    writer.messages.length = 0;
    writer.send({ type: 'JOURNAL_READ', requestId: 'read-all', fromSequence: '0', limit: 100 });
    const resp = await writer.waitForMessage('JOURNAL_READ_RESPONSE');
    const maps = resp.events.map((e: { mapName: string }) => e.mapName);
    expect(maps).toContain('public');
    expect(maps).not.toContain('secret');
  });
});

/**
 * The client API across connections. The client reaches the server through a proxy, so that its
 * connection can be lost while the server and its journal go on.
 */
describe('Integration: a journal subscription outlives its connection (Rust Server)', () => {
  const MAP = 'journal-orders';
  const OTHER_MAP = 'journal-noise';
  const WAIT_MS = 20_000;
  let server: SpawnedServer | undefined;
  let proxy: CutProxy | undefined;
  let client: TopGunClient | undefined;
  let writer: TestClient | undefined;

  afterEach(async () => {
    await client?.close();
    writer?.close();
    await proxy?.close();
    await server?.cleanup();
  });

  async function connectWriter(port: number): Promise<TestClient> {
    const raw = await createRustTestClient(port, { userId: 'writer', roles: ['ADMIN'] });
    await raw.waitForMessage('AUTH_ACK', 10_000);
    return raw;
  }

  const isConnected = () => client!.getConnectionState() === SyncState.CONNECTED;

  test('made before the connect; after a cut it brings new events, and reads bring the missed ones', async () => {
    server = await spawnRustServer();
    const { port } = server;
    proxy = new CutProxy(port);
    await proxy.start();
    writer = await connectWriter(port);

    const token = createTestToken('journal-reader', ['ADMIN']);
    client = new TopGunClient({
      serverUrl: `ws://127.0.0.1:${proxy.port}/ws`,
      storage: new MemoryStorageAdapter(),
      auth: { getToken: async () => token },
      backoff: { initialDelayMs: 200, maxDelayMs: 400, jitter: true },
    });
    const journal = client.getEventJournal();
    const seen: JournalEvent[] = [];
    const keys = () => seen.map((event) => event.key);
    journal.subscribe((event) => void seen.push(event), { mapName: MAP });

    /**
     * The server does not acknowledge a subscription, so a write can come before it: writes new
     * keys until the listener gets the one just written.
     */
    async function writeUntilSeen(prefix: string): Promise<JournalEvent> {
      const deadline = Date.now() + 10_000;
      for (let n = 0; Date.now() < deadline; n++) {
        const key = `${prefix}-${n}`;
        await write(writer!, MAP, key);
        await waitUntil(() => keys().includes(key), 500, 10).catch(() => undefined);
        const event = seen.find((each) => each.key === key);
        if (event) return event;
      }
      throw new Error(`the listener got no event of ${prefix} within 10 s`);
    }

    await client.start();
    await waitUntil(isConnected, WAIT_MS);
    const k1 = await writeUntilSeen('k1');

    /**
     * As the client reference has it, under "After a reconnect": what the server still holds after
     * `last`, or `null` if the gap cannot be closed.
     */
    async function readMissed(last: JournalEvent, mapName?: string, limit = 1000) {
      const missed: JournalEvent[] = [];
      for (;;) {
        const [first, ...rest] = await (mapName
          ? journal.readMapEvents(mapName, last.sequence, limit)
          : journal.readFrom(last.sequence, limit));
        const [a, b] = [first?.timestamp, last.timestamp];
        // Another event, or none: the server was restarted or no longer holds `last`.
        if (a?.millis !== b.millis || a.counter !== b.counter || a.nodeId !== b.nodeId) return null;
        missed.push(...rest);
        if (rest.length < limit - 1) return missed;
        // The answer was full: go on from its last event.
        last = rest[rest.length - 1];
      }
    }

    // On CONNECTED, in answers smaller than the gap.
    let answers: Promise<(JournalEvent[] | null)[]> | undefined;
    const stopReading = client.onConnectionStateChange(({ to }) => {
      if (to !== SyncState.CONNECTED) return;
      answers = Promise.all([readMissed(k1, MAP, 5), readMissed(k1, undefined, 5)]);
    });
    proxy.cut();
    await waitUntil(() => !isConnected(), WAIT_MS, 10);
    const missed = Array.from({ length: 12 }, (_, n) => `k2-${n}`);
    for (const key of missed) {
      await write(writer, MAP, key);
      await write(writer, OTHER_MAP, key);
    }
    proxy.heal();
    await waitUntil(isConnected, WAIT_MS);
    const k3 = await writeUntilSeen('k3');

    // An event written meanwhile may be in the answer too.
    const [ofMap, ofAll] = (await answers!).map((events) =>
      events!.filter(({ key }) => key.startsWith('k2')).map(({ mapName, key }) => [mapName, key]),
    );
    expect(ofMap).toEqual(missed.map((key) => [MAP, key]));
    expect(ofAll).toEqual(
      missed.flatMap((key) => [
        [MAP, key],
        [OTHER_MAP, key],
      ]),
    );
    // A second push of an event would come right behind the first.
    await waitForSync(300);
    expect(new Set(keys()).size).toBe(seen.length);
    expect(keys()).toEqual(expect.arrayContaining([k1.key, k3.key]));
    expect(keys().filter((key) => key.startsWith('k2'))).toEqual([]);
    stopReading();

    // A new server counts from 1 again: the number of k1 then belongs to another event.
    writer.close();
    await server.cleanup();
    await waitUntil(() => !isConnected(), WAIT_MS, 10);
    server = await spawnRustServer({ port });
    writer = await connectWriter(port);
    for (let n = 0n; n < k1.sequence; n++) await write(writer, MAP, `after-restart-${n}`);
    await waitUntil(isConnected, WAIT_MS);
    const [other] = await journal.readFrom(k1.sequence, 1000);
    expect(other.sequence).toBe(k1.sequence);
    expect(other.timestamp).not.toEqual(k1.timestamp);
    expect(await readMissed(k1, MAP)).toBeNull();
    await writeUntilSeen('k4');
  }, 120_000);
});
