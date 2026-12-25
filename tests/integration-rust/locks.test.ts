/**
 * Named locks between real clients against the real server (TG-LOCK-001).
 *
 * The client once took the server's refusal for a grant, and every test then used
 * a mocked engine, so nothing noticed that locks excluded nobody.
 */

import { SyncState, TopGunClient } from '@topgunbuild/client';

import { createTestToken, MemoryStorageAdapter, spawnRustServer, SpawnedServer } from './helpers';

const NAME = 'job';

async function until(what: string, holds: () => boolean | Promise<boolean>): Promise<void> {
  const deadline = Date.now() + 20_000;
  while (!(await holds())) {
    if (Date.now() > deadline) throw new Error(`Timed out waiting until ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

describe('Integration: locks', () => {
  let server: SpawnedServer;
  const clients: TopGunClient[] = [];

  const connected = (client: TopGunClient) =>
    until('connected', () => client.getConnectionState() === SyncState.CONNECTED);

  async function connect(user: string): Promise<TopGunClient> {
    const client = new TopGunClient({
      serverUrl: `ws://localhost:${server.port}/ws`,
      storage: new MemoryStorageAdapter(),
    });
    clients.push(client);
    client.setAuthToken(createTestToken(user, ['ADMIN']));
    await client.start();
    await connected(client);
    return client;
  }

  beforeEach(async () => {
    server = await spawnRustServer();
  });

  afterEach(async () => {
    await Promise.all(clients.splice(0).map((client) => client.close()));
    await server.cleanup();
  });

  test('a name held by one client is refused to another until it is released', async () => {
    const [a, b] = [await connect('a'), await connect('b')];
    const [lockA, lockB] = [a.getLock(NAME), b.getLock(NAME)];

    expect(await lockA.lock(60_000)).toBe(true);
    expect(await lockB.lock(60_000)).toBe(false);
    expect(lockB.isLocked()).toBe(false);
    expect(lockA.isLocked()).toBe(true);

    await lockA.unlock();
    expect(lockA.isLocked()).toBe(false);
    expect(await lockB.lock(60_000)).toBe(true);
    expect(lockB.isLocked()).toBe(true);
  });

  test('a name is free again once its time is over, and the holder knows', async () => {
    const [a, b] = [await connect('a'), await connect('b')];
    const [lockA, lockB] = [a.getLock(NAME), b.getLock(NAME)];

    expect(await lockA.lock(1500)).toBe(true);
    expect(await lockB.lock(60_000)).toBe(false);
    await until('B holds the lock', () => lockB.lock(60_000));
    expect(lockA.isLocked()).toBe(false);
  });

  test('a name is free again once its holder has closed', async () => {
    const [a, b] = [await connect('a'), await connect('b')];
    const [lockA, lockB] = [a.getLock(NAME), b.getLock(NAME)];

    expect(await lockA.lock(60_000)).toBe(true);
    expect(await lockB.lock(60_000)).toBe(false);
    await a.close();
    expect(lockA.isLocked()).toBe(false);
    await until('B holds the lock', () => lockB.lock(60_000));
  });

  test('a lock does not outlive a restart of the server', async () => {
    const [a, b] = [await connect('a'), await connect('b')];
    const [lockA, lockB] = [a.getLock(NAME), b.getLock(NAME)];
    expect(await lockA.lock(60_000)).toBe(true);
    const end = Date.now() + 60_000;

    const { port } = server;
    await server.cleanup();
    await until('both have noticed', () =>
      [a, b].every((client) => client.getConnectionState() !== SyncState.CONNECTED),
    );
    server = await spawnRustServer({ port });
    await Promise.all([a, b].map(connected));

    expect(lockA.isLocked()).toBe(false);
    expect(await lockB.lock(60_000)).toBe(true);
    // The lease must have ended with the connection, not by its time.
    expect(Date.now()).toBeLessThan(end);

    // No proof of the client: the server checks the holder too.
    await lockA.unlock();
    expect(await lockA.lock(60_000)).toBe(false);
    expect(lockB.isLocked()).toBe(true);
  });
});
