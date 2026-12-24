/**
 * Integration: a removed OR-Map value stays removed when the ack of its add
 * was lost.
 *
 * Carol's add reaches the server and its ack does not reach her. Another
 * device removes the value and the tombstone is pruned. When Carol returns, the
 * server recognises her resend and does not apply it; it has to tell her that
 * the value is gone, or she keeps it over the full resync, because her op was
 * pending, and pushes it back for everyone. An add the server never saw must
 * arrive all the same. A server that was killed in between knows the op from
 * its log and says the same.
 */

import * as fs from 'fs';
import * as net from 'net';
import * as os from 'os';
import * as path from 'path';

import { TopGunClient, SyncState } from '@topgunbuild/client';
import type { ORMap } from '@topgunbuild/core';

import { ORMapSyncHandler } from '../../packages/client/src/sync/ORMapSyncHandler';
import { createTestToken, MemoryStorageAdapter, spawnRustServer, SpawnedServer } from './helpers';
import { merkleLeaves, sleep } from './helpers/two-binary';

const WAIT_MS = 20_000;
const MAP = 'lost_ack_or';
const KEY = 'removed-and-kept';
const FILLER = 'filler';

/** A TCP relay in front of the server, so one device can be taken off the network. */
class Link {
  target = 0;
  port = 0;
  private up = true;
  /** Drops what the server sends, so an ack gets lost. */
  muted = false;
  private readonly sockets = new Set<net.Socket>();
  private readonly server = net.createServer((inbound) => {
    if (!this.up) {
      inbound.destroy();
      return;
    }
    const outbound = net.connect(this.target, '127.0.0.1');
    for (const socket of [inbound, outbound]) {
      this.sockets.add(socket);
      socket.on('error', () => {});
      socket.on('close', () => {
        inbound.destroy();
        outbound.destroy();
        this.sockets.delete(socket);
      });
    }
    inbound.pipe(outbound);
    outbound.on('data', (bytes) => {
      if (!this.muted) inbound.write(bytes);
    });
  });

  async listen(): Promise<void> {
    await new Promise<void>((resolve) => this.server.listen(0, '127.0.0.1', resolve));
    this.port = (this.server.address() as net.AddressInfo).port;
  }

  connect(): void {
    this.up = true;
  }

  cut(): void {
    this.up = false;
    for (const socket of this.sockets) socket.destroy();
  }

  close(): void {
    this.cut();
    this.server.close();
  }
}

interface Device {
  client: TopGunClient;
  link: Link;
  map: ORMap<string, string>;
  storage: MemoryStorageAdapter;
}

interface Root {
  handler: unknown;
  mapName: string;
  fullResync?: boolean;
}

const roots: Root[] = [];
let server: SpawnedServer | null = null;
let devices: Device[] = [];
let dir = '';

async function until(
  what: string,
  holds: () => boolean | Promise<boolean>,
  waitMs = WAIT_MS,
): Promise<void> {
  const deadline = Date.now() + waitMs;
  while (!(await holds())) {
    if (Date.now() > deadline) throw new Error(`timed out: ${what}`);
    await sleep(50);
  }
}

async function startServer(env: Record<string, string> = {}): Promise<void> {
  server = await spawnRustServer({
    env: {
      STORAGE_BACKEND: 'rocksdb',
      TOPGUN_DATA_DIR: path.join(dir, 'data'),
      TOPGUN_REDB_PATH: path.join(dir, 'legacy.redb'),
      TOPGUN_WAL_DIR: path.join(dir, 'wal'),
      TOPGUN_WAL_FSYNC_POLICY: 'per_op',
      RUST_LOG: 'error',
      // Every remove closes an epoch, so a device can be taken past the lag limit.
      TOPGUN_EPOCH_WIDTH: '1',
      ...env,
    },
  });
  for (const device of devices) device.link.target = server.port;
}

async function stopServer(how: 'clean' | 'kill' = 'clean'): Promise<void> {
  const { process: child, cleanup } = server!;
  server = null;
  if (how === 'kill') child.kill('SIGKILL');
  await cleanup();
  await until('the server has exited', () => child.exitCode !== null || child.signalCode !== null);
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- private client state read by the test
const engineOf = (device: Device): any => (device.client as any).syncEngine;

const connected = (client: TopGunClient) => client.getConnectionState() === SyncState.CONNECTED;

/** A client of `user` over `storage`, started and, unless the link is down, connected. */
async function newClient(user: string, link: Link, storage: MemoryStorageAdapter) {
  const token = createTestToken(user, ['ADMIN']);
  const client = new TopGunClient({
    serverUrl: `ws://127.0.0.1:${link.port}/ws`,
    storage,
    auth: { getToken: async () => token },
    backoff: { initialDelayMs: 50, maxDelayMs: 100, jitter: false, maxRetries: 100_000 },
  });
  const map = client.getORMap<string, string>(MAP);
  await client.start();
  return { client, map };
}

async function newDevice(user: string): Promise<Device> {
  const link = new Link();
  await link.listen();
  link.target = server!.port;
  const storage = new MemoryStorageAdapter();
  const device: Device = { ...(await newClient(user, link, storage)), link, storage };
  devices.push(device);
  await until(`${user} connects`, () => connected(device.client));
  return device;
}

/** A new connection of the device; resolves with the root the server answered its sync with. */
async function reconnect(device: Device): Promise<Root> {
  device.link.cut();
  await until('the device is offline', () => !connected(device.client));
  const seen = roots.length;
  device.link.connect();
  const handler = engineOf(device).orMapSyncHandler;
  const answer = () => roots.slice(seen).find((r) => r.handler === handler && r.mapName === MAP);
  await until('the sync is answered', () => answer() !== undefined);
  return answer()!;
}

const values = (device: Device, key: string): unknown[] => [...device.map.get(key)].sort();

/** What the server stores for a key, read through its Merkle leaves. */
const slot = async (key: string) => (await merkleLeaves(server!.port, MAP, true)).get(key);

const stored = async (key: string): Promise<unknown[]> =>
  ((await slot(key))?.records ?? []).map((r: { value: unknown }) => r.value).sort();

const acknowledged = async (device: Device) => {
  // A write counts as pending only once its commit resolved, after the current turn.
  await sleep(0);
  await until('every write is acknowledged', () =>
    engineOf(device).opLog.every((op: { synced?: boolean | number }) => op.synced),
  );
};

beforeAll(() => {
  const original = ORMapSyncHandler.prototype.handleORMapSyncRespRoot;
  jest.spyOn(ORMapSyncHandler.prototype, 'handleORMapSyncRespRoot').mockImplementation(function (
    this: ORMapSyncHandler,
    payload,
  ) {
    roots.push({
      handler: this,
      mapName: payload.mapName,
      fullResync: payload.fullResync,
    });
    return original.call(this, payload);
  });
});

afterAll(() => jest.restoreAllMocks());

beforeEach(() => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), 'topgun-lost-ack-'));
});

afterEach(async () => {
  for (const { client, link } of devices) {
    await client.close();
    link.close();
  }
  devices = [];
  if (server) await stopServer();
  fs.rmSync(dir, { recursive: true, force: true });
});

/** More removes than the server lets a device lag behind before it forgets it. */
const PAST_THE_LAG_LIMIT = 1_100;
const REMOVES_PER_ROUND = 250;
/**
 * That takes five rounds of three to six seconds each. The pass that forgets the device starts in the
 * last of them and drops a thousand tombstones in no fixed order, so X's may need one round more.
 */
const PRUNE_WAIT_MS = 90_000;

/** How often the server skipped an op because its mark shows it applied. */
async function skippedByMark(): Promise<number> {
  const text = await (await fetch(`http://127.0.0.1:${server!.port}/metrics`)).text();
  const line = /^topgun_op_replay_skipped_total\{evidence="mark"\} (\d+)$/m.exec(text);
  if (!line) throw new Error('the replay counter is missing');
  return Number(line[1]);
}

/** The values each `ORMAP_PUSH_DIFF` of the device carries for a key, from now on. */
function pushedValues(device: Device): string[] {
  const pushed: string[] = [];
  const { config } = engineOf(device).orMapSyncHandler;
  const send = config.sendMessage;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- any client message
  config.sendMessage = (message: any) => {
    if (message.type === 'ORMAP_PUSH_DIFF') {
      for (const entry of message.payload.entries) {
        for (const record of entry.records) pushed.push(`${entry.key}: ${record.value}`);
      }
    }
    return send(message);
  };
  return pushed;
}

test.each([{ restarted: false }, { restarted: true }])(
  'a removed value stays removed when the ack of its add was lost (client restarted: $restarted)',
  async ({ restarted }) => {
    await startServer();
    const alice = await newDevice('alice');
    alice.map.add(KEY, 'Y');
    await acknowledged(alice);

    const carol = await newDevice('carol');
    await until('Carol holds Y', () => values(carol, KEY).includes('Y'));
    await acknowledged(carol);
    carol.link.muted = true;
    carol.map.add(KEY, 'X');
    await until('the server has X', async () => (await stored(KEY)).includes('X'));
    carol.link.cut();
    carol.link.muted = false;
    expect(engineOf(carol).opLog.some((op: { synced?: unknown }) => !op.synced)).toBe(true);

    await until('Alice sees X', async () => {
      await reconnect(alice);
      await sleep(100);
      return values(alice, KEY).includes('X');
    });
    alice.map.remove(KEY, 'X');
    await acknowledged(alice);
    // Alice confirms after every round: past the lag limit she would be forgotten
    // too, and with nobody left to confirm nothing is pruned.
    let removes = 0;
    await until(
      "Carol is past the lag limit and X's tombstone is pruned",
      async () => {
        for (let i = 0; i < REMOVES_PER_ROUND; i++) {
          removes += 1;
          alice.map.add(FILLER, `f${removes}`);
          alice.map.remove(FILLER, `f${removes}`);
        }
        await acknowledged(alice);
        await reconnect(alice);
        return removes >= PAST_THE_LAG_LIMIT && (await slot(KEY)).tombstones.length === 0;
      },
      PRUNE_WAIT_MS,
    );
    expect(await stored(KEY)).toEqual(['Y']);
    // From here on nobody but the server can tell Carol that X was removed.
    alice.link.cut();

    carol.map.add('offline', 'O');
    await sleep(0);
    if (restarted) {
      await carol.client.close();
      Object.assign(carol, await newClient('carol', carol.link, carol.storage));
    }
    const skipped = await skippedByMark();
    const pushed = pushedValues(carol);

    const first = await reconnect(carol);
    expect(first.fullResync).toBe(true);
    await acknowledged(carol);
    expect(await skippedByMark()).toBeGreaterThan(skipped);
    // Time for a walk and its push, which would carry X.
    await sleep(1_000);
    await reconnect(carol);
    await acknowledged(carol);
    await sleep(1_000);

    const fresh = await newDevice('fresh');
    await until('a new device has the offline add', () => values(fresh, 'offline').includes('O'));
    await until('a new device has Y', () => values(fresh, KEY).includes('Y'));
    expect({
      server: await stored(KEY),
      carol: values(carol, KEY),
      fresh: values(fresh, KEY),
      offline: await stored('offline'),
      pushesOfX: pushed.filter((push) => push === `${KEY}: X`),
    }).toEqual({ server: ['Y'], carol: ['Y'], fresh: ['Y'], offline: ['O'], pushesOfX: [] });
  },
  180_000,
);

test('a server killed between the two copies names the removed value from its log', async () => {
  // Nothing reaches the store before the kill, so the log alone knows the ops.
  await startServer({ TOPGUN_WRITEBEHIND_FLUSH_INTERVAL_MS: '60000' });
  const alice = await newDevice('alice');
  const carol = await newDevice('carol');
  carol.link.muted = true;
  carol.map.add(KEY, 'X');
  carol.map.add('live', 'L');
  await until('the server has both', async () => {
    return (await stored(KEY)).length + (await stored('live')).length === 2;
  });
  carol.link.cut();
  carol.link.muted = false;
  await until('Alice sees X', async () => {
    await reconnect(alice);
    await sleep(100);
    return values(alice, KEY).includes('X');
  });
  const [tag] = alice.map.remove(KEY, 'X');
  await acknowledged(alice);
  alice.link.cut();

  await stopServer('kill');
  await startServer();
  const skipped = await skippedByMark();
  const engine = engineOf(carol);
  const events: string[] = [];
  const handle = engine.handleServerMessage;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- any server message
  engine.handleServerMessage = function (message: any) {
    const { type, payload } = message;
    if (type === 'SERVER_EVENT') events.push(`${payload.eventType} ${payload.orTag}`);
    return handle.call(this, message);
  };
  await reconnect(carol);
  await acknowledged(carol);
  expect(await skippedByMark()).toBe(skipped + 2);
  expect(events).toEqual([`OR_REMOVE ${tag}`]);
  await reconnect(carol);
  await until('Carol shows what is left', () => values(carol, KEY).length === 0);
  expect(await stored(KEY)).toEqual([]);
  expect(await stored('live')).toEqual(['L']);
  expect(values(carol, 'live')).toEqual(['L']);
}, 120_000);
