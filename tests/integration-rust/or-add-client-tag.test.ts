/**
 * Integration: an OR-Map add made by a client is one entry on the server, under
 * the tag the client holds, however many times it arrives; a remove the client
 * issues by that tag removes it on the server (TG-OR-009).
 *
 * Server state is read over a connection of its own: a full Merkle walk from an
 * empty local tree, which makes the server hand over every key's live tags and
 * tombstones.
 */

import * as fs from 'fs';
import * as net from 'net';
import * as os from 'os';
import * as path from 'path';

import { HLC, ORMap } from '@topgunbuild/core';
import { HttpSyncProvider, SyncEngine, SyncState, TopGunClient } from '@topgunbuild/client';

import { ORMapSyncHandler } from '../../packages/client/src/sync/ORMapSyncHandler';
import { WebSocketManager } from '../../packages/client/src/sync/WebSocketManager';
import {
  createRustTestClient,
  createTestToken,
  MemoryStorageAdapter,
  spawnRustServer,
  SpawnedServer,
  TestClient,
  waitUntil,
} from './helpers';

/** Upper bound on any single wait. It only ever turns a hang into a failure. */
const SIGNAL_TIMEOUT_MS = 20_000;

/** What the server holds for one key: its live records and its tombstone tags. */
interface ServerKeyState {
  values: unknown[];
  tags: string[];
  tombstones: string[];
}

interface RootCapture {
  handler: unknown;
  mapName: string;
  rootHash: number;
  localRoot: number | null;
  done: Promise<void>;
}

interface LeafCapture {
  handler: unknown;
  mapName: string;
  keys: string[];
  done: Promise<void>;
}

const sorted = (items: Iterable<string>): string[] => Array.from(items).sort();

function engineOf(client: TopGunClient): Record<string, unknown> {
  return (client as unknown as { syncEngine: Record<string, unknown> }).syncEngine;
}

/** A port nothing listens on at the moment of the call. */
function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const probe = net.createServer();
    probe.once('error', reject);
    probe.listen(0, '127.0.0.1', () => {
      const { port } = probe.address() as net.AddressInfo;
      probe.close(() => resolve(port));
    });
  });
}

let observerCount = 0;

/**
 * Reads what the server holds for `mapName`, over a connection of its own: a
 * full Merkle walk from an empty local tree.
 */
async function readServer(port: number, mapName: string): Promise<Map<string, ServerKeyState>> {
  const observer = await createRustTestClient(port, {
    nodeId: `client-tag-observer-${observerCount++}`,
    userId: 'client-tag-observer',
    roles: ['ADMIN'],
  });
  try {
    await observer.waitForMessage('AUTH_ACK', SIGNAL_TIMEOUT_MS);
    observer.send({
      type: 'ORMAP_SYNC_INIT',
      mapName,
      rootHash: 0,
      bucketHashes: {},
      lastSyncTimestamp: 0,
    });
    const root = await observer.waitForMessage('ORMAP_SYNC_RESP_ROOT', SIGNAL_TIMEOUT_MS);

    const state = new Map<string, ServerKeyState>();
    if (Number(root.payload.rootHash) === 0) return state;

    // A request for a path the server holds nothing under gets no answer, so
    // only children reported with a non-zero hash are followed.
    const pendingPaths = [''];
    let consumed = 0;
    while (pendingPaths.length > 0) {
      const requested = pendingPaths.shift() as string;
      observer.send({ type: 'ORMAP_MERKLE_REQ_BUCKET', payload: { mapName, path: requested } });

      let answer: { type: string; payload: Record<string, unknown> } | undefined;
      await waitUntil(
        () => {
          for (; consumed < observer.messages.length; consumed++) {
            const msg = observer.messages[consumed];
            const isAnswer =
              (msg.type === 'ORMAP_SYNC_RESP_BUCKETS' || msg.type === 'ORMAP_SYNC_RESP_LEAF') &&
              msg.payload?.mapName === mapName &&
              msg.payload?.path === requested;
            if (isAnswer) {
              answer = msg;
              consumed++;
              return true;
            }
          }
          return false;
        },
        SIGNAL_TIMEOUT_MS,
        20,
      );
      if (!answer) throw new Error(`no answer for Merkle path "${requested}"`);

      if (answer.type === 'ORMAP_SYNC_RESP_BUCKETS') {
        const buckets = answer.payload.buckets as Record<string, number>;
        for (const [child, hash] of Object.entries(buckets)) {
          if (Number(hash) !== 0) pendingPaths.push(requested + child);
        }
      } else {
        const entries = answer.payload.entries as Array<{
          key: string;
          records: Array<{ value: unknown; tag: string }>;
          tombstones: string[];
        }>;
        for (const entry of entries) {
          state.set(entry.key, {
            values: entry.records.map((r) => r.value),
            tags: sorted(entry.records.map((r) => r.tag)),
            tombstones: sorted(entry.tombstones),
          });
        }
      }
    }
    return state;
  } finally {
    observer.close();
  }
}

/** An engine over HTTP sync, with an OR map whose ops it records the way `TopGunClient` does. */
function httpWriter(port: number, mapName: string) {
  const hlc = new HLC('http-writer');
  const engine = new SyncEngine({
    nodeId: 'http-writer',
    connectionProvider: new HttpSyncProvider({
      url: `http://127.0.0.1:${port}`,
      clientId: 'http-writer',
      hlc,
      authToken: createTestToken('http-writer', ['ADMIN']),
      pollIntervalMs: 100,
    }),
    storageAdapter: new MemoryStorageAdapter(),
  });
  const map = new ORMap<string, string>(hlc);
  const opIds: Array<Promise<string>> = [];
  const add = (key: string, value: string): string => {
    const record = map.add(key, value);
    opIds.push(
      engine.recordOperation(mapName, 'OR_ADD', key, {
        orRecord: record,
        timestamp: record.timestamp,
      }),
    );
    return record.tag;
  };
  const remove = (key: string, value: string): string[] => {
    const tags = map.remove(key, value);
    for (const tag of tags) {
      opIds.push(
        engine.recordOperation(mapName, 'OR_REMOVE', key, {
          orTag: tag,
          timestamp: hlc.now(),
        }),
      );
    }
    return tags;
  };
  /** Waits until every op recorded so far has been acknowledged. */
  const drained = async (): Promise<void> => {
    for (const opId of await Promise.all(opIds)) {
      expect(await engine.waitForOpSynced(opId, SIGNAL_TIMEOUT_MS)).toBe('synced');
    }
  };
  return { engine, add, remove, drained };
}

describe('Integration: a client OR add keeps its tag', () => {
  let server: SpawnedServer | null = null;
  let dataDir: string | null = null;
  const opened: TopGunClient[] = [];
  const raws: TestClient[] = [];

  const roots: RootCapture[] = [];
  const leaves: LeafCapture[] = [];
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- outbound frames have no single static shape
  const sent: Array<{ manager: unknown; msg: any }> = [];
  let recordedOps: jest.SpyInstance;

  beforeAll(async () => {
    dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'topgun-or-client-tag-'));
    // No staged write is flushed while the suite runs, so the durability
    // watermark stays 0, tombstone protection stays dark and no reconnect is
    // routed to a full resync, which would replace a client's state wholesale.
    server = await spawnRustServer({
      env: {
        STORAGE_BACKEND: 'redb',
        TOPGUN_REDB_PATH: path.join(dataDir, 'topgun.redb'),
        TOPGUN_WAL_DIR: path.join(dataDir, 'wal'),
        TOPGUN_WRITEBEHIND_FLUSH_INTERVAL_MS: '600000',
        TOPGUN_WAL_WATERMARK_STALL_BOUND_MS: '600000',
      },
    });

    const originalRoot = ORMapSyncHandler.prototype.handleORMapSyncRespRoot;
    jest.spyOn(ORMapSyncHandler.prototype, 'handleORMapSyncRespRoot').mockImplementation(function (
      this: ORMapSyncHandler,
      payload,
    ) {
      const local = (
        this as unknown as {
          config: { getMap(name: string): { getMerkleTree(): { getRootHash(): number } } };
        }
      ).config.getMap(payload.mapName);
      const capture = {
        handler: this,
        mapName: payload.mapName,
        rootHash: Number(payload.rootHash),
        localRoot: local ? local.getMerkleTree().getRootHash() : null,
      };
      const done = originalRoot.call(this, payload);
      roots.push({ ...capture, done });
      return done;
    });

    const originalLeaf = ORMapSyncHandler.prototype.handleORMapSyncRespLeaf;
    jest.spyOn(ORMapSyncHandler.prototype, 'handleORMapSyncRespLeaf').mockImplementation(function (
      this: ORMapSyncHandler,
      payload,
    ) {
      const done = originalLeaf.call(this, payload);
      leaves.push({
        handler: this,
        mapName: payload.mapName,
        keys: payload.entries.map((entry) => entry.key),
        done,
      });
      return done;
    });

    const originalSend = WebSocketManager.prototype.sendMessage;
    jest.spyOn(WebSocketManager.prototype, 'sendMessage').mockImplementation(function (
      this: WebSocketManager,
      message,
      key,
    ) {
      sent.push({ manager: this, msg: message });
      return originalSend.call(this, message, key);
    });

    recordedOps = jest.spyOn(SyncEngine.prototype, 'recordOperation');
  }, 60_000);

  afterAll(async () => {
    jest.restoreAllMocks();
    for (const client of opened) await client.close().catch(() => {});
    for (const raw of raws) raw.close();
    if (server) await server.cleanup().catch(() => {});
    // Removed only after the server has stopped: it holds the store and the WAL open.
    if (dataDir) fs.rmSync(dataDir, { recursive: true, force: true });
  });

  /** A client whose connection authenticates once `token` resolves. */
  function makeClient(storage: MemoryStorageAdapter, token: Promise<string>): TopGunClient {
    if (!server) throw new Error('server is not running');
    const client = new TopGunClient({
      serverUrl: `ws://localhost:${server.port}/ws`,
      storage,
      auth: { getToken: () => token },
      backoff: { initialDelayMs: 200, maxDelayMs: 400, jitter: true },
    });
    opened.push(client);
    return client;
  }

  const userToken = (): Promise<string> =>
    Promise.resolve(createTestToken('client-tag-user', ['ADMIN']));

  function deferredToken(): { promise: Promise<string>; release: () => void } {
    let release: () => void = () => {};
    const promise = new Promise<string>((resolve) => {
      release = () => resolve(createTestToken('client-tag-user', ['ADMIN']));
    });
    return { promise, release };
  }

  async function connected(client: TopGunClient): Promise<void> {
    await waitUntil(() => client.getConnectionState() === SyncState.CONNECTED, SIGNAL_TIMEOUT_MS);
  }

  /** Waits until every write recorded so far has been acknowledged. */
  async function expectAllWritesAcked(client: TopGunClient): Promise<void> {
    const opIds: string[] = await Promise.all(recordedOps.mock.results.map((r) => r.value));
    const engine = engineOf(client) as unknown as SyncEngine;
    for (const opId of opIds) {
      expect(await engine.waitForOpSynced(opId, SIGNAL_TIMEOUT_MS)).toBe('synced');
    }
  }

  /**
   * Waits for `client`'s OR root of `mapName` and for every leaf its walk handles
   * for `key`; returns the root.
   */
  async function walkSettled(
    client: TopGunClient,
    mapName: string,
    key: string,
  ): Promise<RootCapture> {
    const handler = engineOf(client).orMapSyncHandler;
    let root: RootCapture | undefined;
    await waitUntil(() => {
      root = roots.find((r) => r.handler === handler && r.mapName === mapName);
      return root !== undefined;
    }, SIGNAL_TIMEOUT_MS);
    await root!.done;
    if (root!.rootHash !== root!.localRoot) {
      let leaf: LeafCapture | undefined;
      await waitUntil(() => {
        leaf = leaves.find(
          (l) => l.handler === handler && l.mapName === mapName && l.keys.includes(key),
        );
        return leaf !== undefined;
      }, SIGNAL_TIMEOUT_MS);
      await leaf!.done;
    }
    return root!;
  }

  test("N adds in one tick are N server entries under the client's tags", async () => {
    const mapName = 'client_tag_burst';
    const key = 'burst';
    const values = Array.from({ length: 8 }, (_, i) => `v${i}`);

    recordedOps.mockClear();
    const client = makeClient(new MemoryStorageAdapter(), userToken());
    await client.start();
    await connected(client);
    const map = client.getORMap<string, string>(mapName);
    // One tick: no write is acknowledged before the next is made, so the
    // pending ones are sent again with the later ones.
    const tags = values.map((value) => map.add(key, value).tag);
    await expectAllWritesAcked(client);

    const held = (await readServer(server!.port, mapName)).get(key);
    expect(held?.tags).toEqual(sorted(tags));
    expect(held?.tombstones).toEqual([]);
    const local = map.get(key);
    expect(sorted(local)).toEqual(sorted(values));
    expect(new Set(local).size).toBe(local.length);
  });

  test("N adds in one tick are N server entries under the client's tags (HTTP sync)", async () => {
    const mapName = 'client_tag_burst_http';
    const key = 'burst';
    const writer = httpWriter(server!.port, mapName);
    try {
      const tags = Array.from({ length: 8 }, (_, i) => writer.add(key, `v${i}`));
      await writer.drained();

      const held = (await readServer(server!.port, mapName)).get(key);
      expect(held?.tags).toEqual(sorted(tags));
      expect(held?.tombstones).toEqual([]);
    } finally {
      writer.engine.close();
    }
  });

  test('an add, an ack and a reconnect leave one entry and equal OR roots', async () => {
    const mapName = 'client_tag_reconnect';
    const key = 'once';
    const storage = new MemoryStorageAdapter();

    recordedOps.mockClear();
    const first = makeClient(storage, userToken());
    await first.start();
    await connected(first);
    const tag = first.getORMap<string, string>(mapName).add(key, 'x').tag;
    await expectAllWritesAcked(first);
    await first.close();

    // The map is restored from storage before the connection authenticates, so
    // the root is compared against the whole local map.
    const gate = deferredToken();
    const reloaded = makeClient(storage, gate.promise);
    await reloaded.start();
    const map = reloaded.getORMap<string, string>(mapName);
    await waitUntil(() => map.get(key).includes('x'), SIGNAL_TIMEOUT_MS);
    gate.release();

    const root = await walkSettled(reloaded, mapName, key);
    expect(root.rootHash).not.toBe(0);
    expect(root.rootHash).toBe(root.localRoot);
    const manager = engineOf(reloaded).webSocketManager;
    const bucketRequests = sent.filter(
      (frame) =>
        frame.manager === manager &&
        frame.msg?.type === 'ORMAP_MERKLE_REQ_BUCKET' &&
        frame.msg?.payload?.mapName === mapName,
    );
    expect(bucketRequests).toEqual([]);

    const held = (await readServer(server!.port, mapName)).get(key);
    expect(held?.tags).toEqual([tag]);
  });

  test('an offline add and remove leave nothing on the server', async () => {
    const mapName = 'client_tag_offline';
    const key = 'gone';
    const storage = new MemoryStorageAdapter();

    // Offline: the add and the remove are made before the connection
    // authenticates, so both reach the server only once it does.
    recordedOps.mockClear();
    const gate = deferredToken();
    const first = makeClient(storage, gate.promise);
    await first.start();
    const map = first.getORMap<string, string>(mapName);
    const tag = map.add(key, 'v').tag;
    expect(map.remove(key, 'v')).toEqual([tag]);
    gate.release();
    await connected(first);
    await expectAllWritesAcked(first);
    await first.close();

    const held = (await readServer(server!.port, mapName)).get(key);
    expect(held?.tags ?? []).toEqual([]);
    expect(held?.tombstones).toEqual([tag]);

    // A second client pulls the key and never shows the value.
    const rendered: string[] = [];
    const second = makeClient(new MemoryStorageAdapter(), userToken());
    const secondMap = second.getORMap<string, string>(mapName);
    secondMap.subscribe((entries) => {
      for (const [, values] of entries) rendered.push(...values);
    });
    await second.start();
    await waitUntil(
      () =>
        (secondMap as unknown as { getKeyTombstones(k: string): Set<string> })
          .getKeyTombstones(key)
          .has(tag),
      SIGNAL_TIMEOUT_MS,
    );
    expect(secondMap.get(key)).toEqual([]);
    expect(rendered).not.toContain('v');
    await second.close();

    // The first client's next walk does not bring the value back.
    const reloadGate = deferredToken();
    const reloaded = makeClient(storage, reloadGate.promise);
    await reloaded.start();
    const reloadedMap = reloaded.getORMap<string, string>(mapName);
    await waitUntil(
      () => (reloadedMap as unknown as { getTombstones(): string[] }).getTombstones().includes(tag),
      SIGNAL_TIMEOUT_MS,
    );
    reloadGate.release();
    await walkSettled(reloaded, mapName, key);
    expect(reloadedMap.get(key)).toEqual([]);
  });

  test('an offline add and remove leave nothing on the server (HTTP sync)', async () => {
    const mapName = 'client_tag_offline_http';
    const key = 'gone';
    const port = await freePort();
    const writer = httpWriter(port, mapName);
    let late: SpawnedServer | null = null;
    try {
      const tag = writer.add(key, 'v');
      expect(writer.remove(key, 'v')).toEqual([tag]);

      late = await spawnRustServer({ port });
      await waitUntil(
        () => writer.engine.getConnectionState() === SyncState.CONNECTED,
        SIGNAL_TIMEOUT_MS,
      );
      await writer.drained();

      const held = (await readServer(late.port, mapName)).get(key);
      expect(held?.tags ?? []).toEqual([]);
      expect(held?.tombstones).toEqual([tag]);
    } finally {
      writer.engine.close();
      if (late) await late.cleanup().catch(() => {});
    }
  });

  test('a resent OR_ADD is one entry and one event', async () => {
    const mapName = 'client_tag_resent';
    const key = 'twice';
    const port = server!.port;

    const observer = await createRustTestClient(port, {
      nodeId: 'client-tag-subscriber',
      userId: 'client-tag-subscriber',
      roles: ['ADMIN'],
    });
    raws.push(observer);
    await observer.waitForMessage('AUTH_ACK', SIGNAL_TIMEOUT_MS);
    observer.send({
      type: 'QUERY_SUB',
      payload: { queryId: 'client-tag-resent', mapName, query: {} },
    });
    await observer.waitForMessage('QUERY_RESP', SIGNAL_TIMEOUT_MS);

    const writer = await createRustTestClient(port, {
      nodeId: 'client-tag-raw-writer',
      userId: 'client-tag-raw-writer',
      roles: ['ADMIN'],
    });
    raws.push(writer);
    await writer.waitForMessage('AUTH_ACK', SIGNAL_TIMEOUT_MS);

    const orAdd = (id: string, value: string, tag: string) => ({
      id,
      mapName,
      opType: 'OR_ADD',
      key,
      orRecord: {
        value,
        timestamp: { millis: Date.now(), counter: 0, nodeId: 'client-tag-raw-writer' },
        tag,
      },
    });
    const tag = `${Date.now()}:0:client-tag-raw-writer`;
    const frame = { type: 'OP_BATCH', payload: { ops: [orAdd('resent', 'v', tag)] } };
    const acks = (): number => writer.messages.filter((m) => m.type === 'OP_ACK').length;

    writer.messages.length = 0;
    writer.send(frame);
    writer.send(frame);
    await waitUntil(() => acks() === 2, SIGNAL_TIMEOUT_MS);

    // A later add of the same key is fanned out after anything the two
    // deliveries were owed, so its event closes the count.
    const closingTag = `${Date.now()}:1:client-tag-raw-writer`;
    writer.send({ type: 'OP_BATCH', payload: { ops: [orAdd('closing', 'w', closingTag)] } });
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- inbound frames have no single static shape
    const addEvents = (): any[] =>
      observer.messages
        .filter((m) => m.type === 'SERVER_EVENT' || m.type === 'SERVER_BATCH_EVENT')
        .flatMap((m) => (Array.isArray(m.payload?.events) ? m.payload.events : [m.payload]))
        .filter((e) => e?.mapName === mapName && e?.key === key && e?.eventType === 'OR_ADD');
    await waitUntil(() => addEvents().some((e) => e.orRecord?.value === 'w'), SIGNAL_TIMEOUT_MS);

    expect(addEvents().filter((e) => e.orRecord?.value === 'v')).toHaveLength(1);
    const held = (await readServer(port, mapName)).get(key);
    expect(held?.tags).toEqual(sorted([tag, closingTag]));
  });
});
