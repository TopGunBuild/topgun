/**
 * PN counters between real clients against the real server (TG-CNT-001).
 *
 * The client once named the fields of a counter differently from the server, which
 * dropped the frame without an answer: no increment ever left a device.
 */

import { SyncState, TopGunClient } from '@topgunbuild/client';

import { createTestToken, MemoryStorageAdapter, spawnRustServer, SpawnedServer } from './helpers';

const NAME = 'votes';

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

async function until(what: string, holds: () => boolean | Promise<boolean>): Promise<void> {
  const deadline = Date.now() + 15_000;
  while (!(await holds())) {
    if (Date.now() > deadline) throw new Error(`Timed out waiting until ${what}`);
    await sleep(20);
  }
}

describe('Integration: PN counters', () => {
  let server: SpawnedServer;
  const clients: TopGunClient[] = [];

  const connected = (client: TopGunClient) =>
    until('connected', () => client.getConnectionState() === SyncState.CONNECTED);

  /** A client that does not wait for its connection. */
  function open(user: string, roles = ['ADMIN']): TopGunClient {
    const client = new TopGunClient({
      serverUrl: `ws://localhost:${server.port}/ws`,
      storage: new MemoryStorageAdapter(),
    });
    clients.push(client);
    client.setAuthToken(createTestToken(user, roles));
    return client;
  }

  async function connect(user: string, roles?: string[]): Promise<TopGunClient> {
    const client = open(user, roles);
    await connected(client);
    return client;
  }

  async function shows(client: TopGunClient, value: number): Promise<void> {
    const counter = client.getPNCounter(NAME);
    try {
      await until(`the counter is ${value}`, () => counter.get() === value);
    } catch {
      expect(counter.get()).toBe(value);
    }
  }

  async function stopServer(watching: TopGunClient[]): Promise<void> {
    await server.cleanup();
    await until('the clients have noticed', () =>
      watching.every((client) => client.getConnectionState() !== SyncState.CONNECTED),
    );
  }

  beforeEach(async () => {
    server = await spawnRustServer();
  });

  afterEach(async () => {
    await Promise.all(clients.splice(0).map((client) => client.close()));
    await server.cleanup();
  });

  test('a change reaches who has the counter open, and who opens it later', async () => {
    const [a, b] = [await connect('a'), await connect('b')];
    await shows(b, 0);

    a.getPNCounter(NAME).increment();
    await shows(b, 1);
    a.getPNCounter(NAME).addAndGet(-2);
    await shows(b, -1);

    await shows(await connect('c'), -1);
  });

  test('changes made without a connection arrive with the next one', async () => {
    const { port } = server;
    await server.cleanup();
    const a = open('a');
    const counter = a.getPNCounter(NAME);
    counter.addAndGet(3);
    // The change must not be waiting for its own frame any more when the connection comes.
    await sleep(200);

    server = await spawnRustServer({ port });
    const b = await connect('b');
    await shows(b, 3);

    await stopServer([a, b]);
    counter.addAndGet(2);
    await sleep(200);
    server = await spawnRustServer({ port });
    await shows(b, 5);

    a.resetConnection();
    counter.addAndGet(2);
    await sleep(200);
    await shows(b, 7);
    b.getPNCounter(NAME).increment();
    await shows(a, 8);

    for (let i = 0; i < 3; i++) {
      a.resetConnection();
      await connected(a);
    }
    await sleep(300);
    expect(counter.get()).toBe(8);
    await shows(await connect('c'), 8);
  });

  test('after a restart of the server a client brings back all it knew', async () => {
    const [a, e] = [await connect('a'), await connect('e')];
    a.getPNCounter(NAME).addAndGet(2);
    e.getPNCounter(NAME).addAndGet(5);
    await shows(a, 7);
    await e.close();

    const { port } = server;
    await stopServer([a]);
    server = await spawnRustServer({ port });
    await connected(a);
    await shows(await connect('c'), 7);
  });

  test('what one tab counted offline is sent by another that shares its storage', async () => {
    const storage = new MemoryStorageAdapter();
    const tab1 = new TopGunClient({ storage });
    clients.push(tab1);
    const tab2 = new TopGunClient({ serverUrl: `ws://localhost:${server.port}/ws`, storage });
    clients.push(tab2);
    tab2.setAuthToken(createTestToken('tab2', ['ADMIN']));
    await connected(tab2);
    // Both have opened the counter, and read the empty storage, before anything is counted.
    const [count1, count2] = [tab1.getPNCounter(NAME), tab2.getPNCounter(NAME)];
    const other = await connect('b');
    await shows(other, 0);

    count1.addAndGet(3);
    await until('tab 1 has stored', async () => {
      const metas = await Promise.all(
        (await storage.getAllMetaKeys()).map((k) => storage.getMeta(k)),
      );
      return metas.some((m) => m?.p && Object.values(m.p).includes(3));
    });
    count2.addAndGet(2);
    await shows(tab2, 5);
    await shows(other, 5);
  });

  test('a user who may only read goes on getting updates after a reconnect', async () => {
    const adminToken = createTestToken('admin-setup', ['admin']);
    const allow = async (action: string, conditionExpr?: string) => {
      const response = await fetch(`http://localhost:${server.port}/api/admin/policies`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${adminToken}` },
        body: JSON.stringify({
          id: action,
          mapPattern: NAME,
          action,
          effect: 'allow',
          conditionExpr,
        }),
      });
      expect(response.status).toBe(201);
    };
    await allow('read');
    await allow('write', "auth.id == 'writer'");

    const [writer, reader] = [await connect('writer', ['USER']), await connect('reader', ['USER'])];
    await shows(reader, 0);
    writer.getPNCounter(NAME).increment();
    await shows(reader, 1);

    // What the reader counts is refused, so it must not be what subscribes it again.
    reader.getPNCounter(NAME).addAndGet(10);
    await sleep(200);
    await shows(writer, 1);

    reader.resetConnection();
    await connected(reader);
    writer.getPNCounter(NAME).increment();
    await shows(reader, 12);
    expect(writer.getPNCounter(NAME).get()).toBe(2);
  });
});
