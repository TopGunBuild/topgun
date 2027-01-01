/**
 * Integration: a map a client has open holds what the server has, with no query on it
 * and whenever it was opened (TG-SYNC-006), against the release binary, over the
 * in-memory store and over RocksDB.
 *
 * Runs the binary named by RUST_SERVER_BINARY. Waits poll with a ceiling.
 */

import * as fs from 'fs';
import * as net from 'net';
import * as os from 'os';
import * as path from 'path';
import { isDeepStrictEqual } from 'util';

import { TopGunClient, SyncState } from '@topgunbuild/client';

import { spawnRustServer, createTestToken, SpawnedServer } from './helpers';
import { MemoryStorageAdapter } from './helpers/memory-storage';

const WAIT_MS = 15_000;

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

/** Polls until `probe` holds, or goes on at the ceiling: the assertion after it says more. */
async function until(probe: () => boolean): Promise<void> {
  const deadline = Date.now() + WAIT_MS;
  while (!probe() && Date.now() < deadline) await sleep(10);
}

type Rows = Record<string, string>;
interface Kind {
  open: (client: TopGunClient, name: string) => unknown;
  put: (client: TopGunClient, name: string, key: string, value: string) => void;
  remove: (client: TopGunClient, name: string, key: string) => void;
  /** Every key of the map and its value; an OR-Map's values of a key joined. */
  rows: (client: TopGunClient, name: string) => Rows;
}

const kinds: Record<'LWW' | 'OR', Kind> = {
  LWW: {
    open: (client, name) => client.getMap(name),
    put: (client, name, key, value) => client.getMap(name).set(key, value),
    remove: (client, name, key) => client.getMap(name).remove(key),
    rows: (client, name) => Object.fromEntries(client.getMap<string, string>(name).entries()),
  },
  OR: {
    open: (client, name) => client.getORMap(name),
    put: (client, name, key, value) => client.getORMap(name).add(key, value),
    remove: (client, name, key) => {
      const map = client.getORMap(name);
      for (const value of map.get(key)) map.remove(key, value);
    },
    rows: (client, name) => {
      const map = client.getORMap<string, string>(name);
      const held = map.allKeys().filter((key) => map.get(key).length > 0);
      return Object.fromEntries(held.map((key) => [key, map.get(key).sort().join('+')]));
    },
  },
};

/** A TCP relay in front of the server, so a test can end a connection and hold the next one closed. */
class Link {
  port = 0;
  up = true;
  /** The connections it let through. */
  accepted = 0;
  readonly sockets = new Set<net.Socket>();
  private readonly relay: net.Server;

  constructor(target: number) {
    this.relay = net.createServer((inbound) => {
      if (!this.up) return void inbound.destroy();
      this.accepted++;
      const outbound = net.connect(target, 'localhost');
      for (const socket of [inbound, outbound]) {
        this.sockets.add(socket);
        socket.on('error', () => undefined);
        socket.on('close', () => {
          inbound.destroy();
          outbound.destroy();
          this.sockets.delete(socket);
        });
      }
      inbound.pipe(outbound).pipe(inbound);
    });
  }

  async listen(): Promise<void> {
    await new Promise<void>((resolve) => this.relay.listen(0, 'localhost', resolve));
    this.port = (this.relay.address() as net.AddressInfo).port;
  }

  cut(): void {
    this.up = false;
    for (const socket of this.sockets) socket.destroy();
  }

  close(): void {
    this.cut();
    this.relay.close();
  }
}

describe.each(['null', 'rocksdb'])('Integration: an open map, store %s', (store) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'topgun-open-map-'));
  const opened: TopGunClient[] = [];
  let server: SpawnedServer;
  let writer: TopGunClient;

  beforeAll(async () => {
    server = await spawnRustServer({
      env: {
        STORAGE_BACKEND: store,
        TOPGUN_DATA_DIR: path.join(dir, 'data'),
        TOPGUN_REDB_PATH: path.join(dir, 'old.redb'),
        TOPGUN_WAL_DIR: path.join(dir, 'wal'),
      },
    });
    writer = await connect();
  });

  afterAll(async () => {
    await Promise.all(opened.map((client) => client.close()));
    await server?.cleanup();
    fs.rmSync(dir, { recursive: true, force: true });
  });

  /** `open` runs before the connection. */
  async function connect(
    open?: (client: TopGunClient) => void,
    port = server.port,
  ): Promise<TopGunClient> {
    const client = new TopGunClient({
      serverUrl: `ws://localhost:${port}/ws`,
      backoff: { initialDelayMs: 50, maxDelayMs: 100, jitter: false },
      storage: new MemoryStorageAdapter(),
      auth: { getToken: async () => createTestToken(`user-${opened.length}`, ['admin']) },
    });
    opened.push(client);
    open?.(client);
    await client.start();
    await until(() => client.getConnectionState() === SyncState.CONNECTED);
    expect(client.getConnectionState()).toBe(SyncState.CONNECTED);
    return client;
  }

  /** Runs `write` on the writer and waits until the server has acknowledged all of it. */
  async function write(change: (client: TopGunClient) => void): Promise<void> {
    change(writer);
    // An op is counted only once its commit has ended.
    await sleep(0);
    await until(() => writer.getPendingOpsCount() === 0);
    expect(writer.getPendingOpsCount()).toBe(0);
  }

  describe.each(['LWW', 'OR'] as const)('%s', (name) => {
    const { open, put, remove, rows } = kinds[name];

    async function expectRows(client: TopGunClient, map: string, wanted: Rows): Promise<void> {
      await until(() => isDeepStrictEqual(rows(client, map), wanted));
      expect(rows(client, map)).toEqual(wanted);
    }

    it('with no query, opened before the connection: it gets a write of another client', async () => {
      const map = `${name}-before`;
      await write((client) => put(client, map, 'a', 'old'));
      const reader = await connect((client) => open(client, map));
      await expectRows(reader, map, { a: 'old' });

      await write((client) => put(client, map, 'b', 'live'));
      await expectRows(reader, map, { a: 'old', b: 'live' });
      await write((client) => remove(client, map, 'a'));
      await expectRows(reader, map, { b: 'live' });
    });

    it('with no query, opened on an open connection: it gets its content and what follows', async () => {
      const map = `${name}-after`;
      await write((client) => put(client, map, 'a', 'old'));
      const reader = await connect();
      open(reader, map);
      await expectRows(reader, map, { a: 'old' });
      await write((client) => put(client, map, 'b', 'live'));
      await expectRows(reader, map, { a: 'old', b: 'live' });
    });

    it('a query that begins later finds nothing missing', async () => {
      const map = `${name}-late-query`;
      await write((client) => {
        put(client, map, 'changed', 'v1');
        put(client, map, 'removed', 'x');
      });
      const reader = await connect((client) => open(client, map));
      await expectRows(reader, map, { changed: 'v1', removed: 'x' });
      await write((client) => {
        if (name === 'OR') remove(client, map, 'changed');
        put(client, map, 'changed', 'v2');
        put(client, map, 'new', 'n');
        remove(client, map, 'removed');
      });
      const query = reader.query(map, {});
      query.subscribe(() => undefined);
      await query.whenSettled();
      await expectRows(reader, map, { changed: 'v2', new: 'n' });
    });

    it('a write between two queries is not missing', async () => {
      const map = `${name}-reopened-query`;
      const reader = await connect((client) => open(client, map));
      const first = reader.query(map, {});
      const close = first.subscribe(() => undefined);
      await first.whenSettled();
      await write((client) => put(client, map, 'a', 'seen'));
      await expectRows(reader, map, { a: 'seen' });

      close();
      await write((client) => put(client, map, 'b', 'between'));
      const second = reader.query(map, {});
      second.subscribe(() => undefined);
      await second.whenSettled();
      await expectRows(reader, map, { a: 'seen', b: 'between' });
    });

    it('opened under a writer that does not pause: no record is missing', async () => {
      const map = `${name}-rate`;
      // Few enough that their requests, at most 32 at once each, fit into the server's
      // inbox of 256: a refused one is not sent again.
      const readers = await Promise.all(Array.from({ length: 5 }, () => connect()));
      const wanted: Rows = {};
      let n = 0;
      const timer = setInterval(() => {
        const key = `k${n++}`;
        wanted[key] = key;
        put(writer, map, key, key);
      }, 2);
      try {
        for (const reader of readers) {
          await sleep(15);
          open(reader, map);
        }
        await sleep(100);
      } finally {
        clearInterval(timer);
      }
      await write(() => undefined);
      const keysOf = (reader: TopGunClient) => Object.keys(rows(reader, map)).length;
      await until(() => readers.every((reader) => keysOf(reader) === n));
      for (const reader of readers) expect(rows(reader, map)).toEqual(wanted);
    });

    it('after a reconnect it has what was written meanwhile and goes on', async () => {
      const map = `${name}-reconnect`;
      const link = new Link(server.port);
      await link.listen();
      try {
        const reader = await connect(undefined, link.port);
        // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine is private to the client
        const { webSocketManager } = (reader as any).syncEngine;
        const sent = jest.spyOn(webSocketManager, 'sendMessage');
        const inits = () =>
          sent.mock.calls.filter(([frame]) => {
            const { type, mapName } = frame as { type: string; mapName?: string };
            return /^(ORMAP_)?SYNC_INIT$/.test(type) && mapName === map;
          }).length;
        open(reader, map);
        await write((client) => put(client, map, 'a', 'first'));
        await expectRows(reader, map, { a: 'first' });
        expect(inits()).toBe(1);

        link.cut();
        await until(
          () => link.sockets.size === 0 && reader.getConnectionState() !== SyncState.CONNECTED,
        );
        expect(link.sockets.size).toBe(0);
        expect(reader.getConnectionState()).not.toBe(SyncState.CONNECTED);
        // `write` returns once the server has acknowledged it.
        await write((client) => put(client, map, 'b', 'meanwhile'));
        await sleep(100);
        expect(rows(reader, map)).toEqual({ a: 'first' });
        expect(inits()).toBe(1);

        link.up = true;
        await expectRows(reader, map, { a: 'first', b: 'meanwhile' });
        expect(inits()).toBe(2);
        await write((client) => put(client, map, 'c', 'live'));
        await expectRows(reader, map, { a: 'first', b: 'meanwhile', c: 'live' });
        // `c` came as an event, not by the sync of a third connection.
        expect(inits()).toBe(2);
        expect(link.accepted).toBe(2);
      } finally {
        link.close();
      }
    });
  });
});
