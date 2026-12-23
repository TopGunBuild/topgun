/**
 * Integration: a device gives back what the server lost of an OR-Map, and gets back to
 * normal after a full resync although the server holds nothing of one of its maps.
 *
 * A power loss under the default fsync policy, or a store restored from a backup, leaves
 * a server that lacks records it had acknowledged. The test makes that state without a
 * crash: it copies the data directory of a stopped server, lets the device write on the
 * original, and then starts the server on the copy. Which walk response shows the loss
 * depends on what else the server holds, down to nothing at all, where there is no walk.
 */

import * as fs from 'fs';
import * as net from 'net';
import * as os from 'os';
import * as path from 'path';

import { TopGunClient, SyncState } from '@topgunbuild/client';
import { hashString } from '@topgunbuild/core';
import type { ORMap } from '@topgunbuild/core';

import { ORMapSyncHandler } from '../../packages/client/src/sync/ORMapSyncHandler';
import { createTestToken, MemoryStorageAdapter, spawnRustServer, SpawnedServer } from './helpers';
import { merkleLeaves, sleep } from './helpers/two-binary';

const WAIT_MS = 20_000;
const MAP = 'walk_repair_or';
const EMPTY = 'walk_repair_empty';
const ANCHOR = 'anchor';

const firstDigit = (key: string) => hashString(key).toString(16).padStart(8, '0')[0];
/** A key under another child of the root than ANCHOR, so the anchored server lacks its whole branch. */
const LOST = Array.from({ length: 50 }, (_, i) => `lost-${i}`).find(
  (key) => firstDigit(key) !== firstDigit(ANCHOR),
)!;

interface Root {
  handler: unknown;
  mapName: string;
  rootHash: number;
  fullResync?: boolean;
}

interface Device {
  client: TopGunClient;
  relay: Relay;
  map: ORMap<string, string>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- private client state read by the test
  engine: any;
  /** What the client handed to its transport. */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- frames are read field by field
  sent: any[];
}

/** A TCP relay that takes one device off the network while others stay connected. */
class Relay {
  isUp = true;
  port = 0;
  private readonly sockets = new Set<net.Socket>();
  private readonly listener = net.createServer((inbound) => {
    if (!this.isUp || !server) return void inbound.destroy();
    const outbound = net.connect(server.port, '127.0.0.1');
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

  async listen(): Promise<void> {
    await new Promise<void>((resolve) => this.listener.listen(0, '127.0.0.1', resolve));
    this.port = (this.listener.address() as net.AddressInfo).port;
  }

  cut(): void {
    this.isUp = false;
    for (const socket of this.sockets) socket.destroy();
  }

  close(): void {
    this.cut();
    this.listener.close();
  }
}

const roots: Root[] = [];
let server: SpawnedServer | null = null;
let devices: Device[] = [];
let dirs: string[] = [];

async function until(what: string, holds: () => boolean | Promise<boolean>): Promise<void> {
  const deadline = Date.now() + WAIT_MS;
  while (!(await holds())) {
    if (Date.now() > deadline) throw new Error(`timed out: ${what}`);
    await sleep(50);
  }
}

function newDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'topgun-walk-repair-'));
  dirs.push(dir);
  return dir;
}

async function startServer(dir: string): Promise<void> {
  server = await spawnRustServer({
    env: {
      STORAGE_BACKEND: 'rocksdb',
      TOPGUN_DATA_DIR: path.join(dir, 'data'),
      TOPGUN_REDB_PATH: path.join(dir, 'legacy.redb'),
      TOPGUN_WAL_DIR: path.join(dir, 'wal'),
      TOPGUN_WAL_FSYNC_POLICY: 'per_op',
      RUST_LOG: 'error',
    },
  });
}

async function stopServer(): Promise<void> {
  const { process: child, cleanup } = server!;
  server = null;
  await cleanup();
  await until('the server has exited', () => child.exitCode !== null || child.signalCode !== null);
}

const connected = ({ client }: Device) => client.getConnectionState() === SyncState.CONNECTED;

async function newDevice(user: string, ...otherMaps: string[]): Promise<Device> {
  const relay = new Relay();
  await relay.listen();
  const token = createTestToken(user, ['ADMIN']);
  const client = new TopGunClient({
    serverUrl: `ws://127.0.0.1:${relay.port}/ws`,
    storage: new MemoryStorageAdapter(),
    auth: { getToken: async () => token },
    backoff: { initialDelayMs: 50, maxDelayMs: 100, jitter: false, maxRetries: 100_000 },
  });
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- private client state read by the test
  const engine = (client as any).syncEngine;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- frames are read field by field
  const sent: any[] = [];
  const send = engine.webSocketManager.sendMessage.bind(engine.webSocketManager);
  jest.spyOn(engine.webSocketManager, 'sendMessage').mockImplementation((message, key) => {
    sent.push(message);
    return send(message, key);
  });
  const map = client.getORMap<string, string>(MAP);
  for (const name of otherMaps) client.getORMap(name);
  const device = { client, relay, map, engine, sent };
  devices.push(device);
  await client.start();
  await until(`${user} connects`, () => connected(device));
  return device;
}

/** Brings the device back; resolves with the root the server answered the sync of `mapName` with. */
async function reconnect(device: Device, mapName = MAP): Promise<Root> {
  device.relay.cut();
  await until('the device is offline', () => !connected(device));
  const seen = roots.length;
  device.relay.isUp = true;
  return rootOf(device, mapName, seen);
}

async function rootOf(device: Device, mapName: string, from = 0): Promise<Root> {
  const answer = () =>
    roots
      .slice(from)
      .find((r) => r.handler === device.engine.orMapSyncHandler && r.mapName === mapName);
  await until('the sync is answered', () => answer() !== undefined);
  return answer()!;
}

const acknowledged = async (device: Device) => {
  // A write counts as pending only once its commit resolved, after the current turn.
  await sleep(0);
  await until('every write is acknowledged', () =>
    device.engine.opLog.every((op: { synced?: boolean | number }) => op.synced),
  );
};

const framesOf = (device: Device, type: string, mapName: string) =>
  device.sent.filter((frame) => frame.type === type && frame.payload.mapName === mapName);

/** What the server stores, key by key, read through its Merkle leaves. */
const stored = async (): Promise<Record<string, unknown[]>> =>
  Object.fromEntries(
    [...(await merkleLeaves(server!.port, MAP, true))].map(([key, leaf]) => [
      key,
      leaf.records.map((record: { value: unknown }) => record.value),
    ]),
  );

const shown = ({ map }: Device): Record<string, string[]> =>
  Object.fromEntries(map.allKeys().map((key) => [key, map.get(key)]));

beforeAll(() => {
  const original = ORMapSyncHandler.prototype.handleORMapSyncRespRoot;
  jest.spyOn(ORMapSyncHandler.prototype, 'handleORMapSyncRespRoot').mockImplementation(function (
    this: ORMapSyncHandler,
    payload,
  ) {
    roots.push({ handler: this, ...payload });
    return original.call(this, payload);
  });
});

afterAll(() => jest.restoreAllMocks());

afterEach(async () => {
  for (const { client, relay } of devices) {
    await client.close();
    relay.close();
  }
  devices = [];
  if (server) await stopServer();
  for (const dir of dirs) fs.rmSync(dir, { recursive: true, force: true });
  dirs = [];
});

const LARGE = 'v'.repeat(64 * 1024);

const losses: Array<{
  what: string;
  before: Record<string, string>;
  lost: Record<string, string>;
}> = [
  { what: 'the whole map', before: {}, lost: { [LOST]: 'V' } },
  { what: 'a branch at depth 1', before: { [ANCHOR]: 'A' }, lost: { [LOST]: 'V' } },
  {
    what: 'a whole map of more than one message',
    before: {},
    lost: Object.fromEntries(Array.from({ length: 48 }, (_, i) => [`large-${i}`, LARGE + i])),
  },
];

/**
 * A device that is offline and holds what `kept` and `lost` wrote, and a server that runs
 * and holds only what `kept` wrote.
 */
async function deviceOfAServerThatLost(
  kept: (map: Device['map']) => void,
  lost: (map: Device['map']) => void,
): Promise<Device> {
  const original = newDir();
  await startServer(original);
  const device = await newDevice('alice');
  kept(device.map);
  await acknowledged(device);
  await stopServer();
  const copy = newDir();
  fs.cpSync(original, copy, { recursive: true });

  await startServer(original);
  await until('Alice is back', () => connected(device));
  lost(device.map);
  await acknowledged(device);
  device.relay.cut();
  await stopServer();

  await startServer(copy);
  return device;
}

async function onlineSubscriber(): Promise<Device> {
  const device = await newDevice('bob');
  device.client.query(MAP, {}).subscribe(() => undefined);
  // Its answer follows that of the subscription, which the server then holds.
  await device.client.queryOnce('unrelated', {});
  return device;
}

test.each(losses)(
  'a server that lost $what gets it back from the device that holds it',
  async ({ before, lost }) => {
    const add = (records: Record<string, string>) => (map: Device['map']) => {
      for (const [key, value] of Object.entries(records)) map.add(key, value);
    };
    const alice = await deviceOfAServerThatLost(add(before), add(lost));
    const whole = Object.fromEntries(
      Object.entries({ ...before, ...lost }).map(([key, value]) => [key, [value]]),
    );
    expect(Object.keys(await stored())).toEqual(Object.keys(before));
    const bob = await onlineSubscriber();
    const rootsOfBob = () =>
      roots.filter((root) => root.handler === bob.engine.orMapSyncHandler).length;
    const syncsOfBob = rootsOfBob();

    alice.sent.length = 0;
    const root = await reconnect(alice);
    expect(root.fullResync).toBeFalsy();
    const connection = alice.engine.connectionGeneration;
    await until('the online device shows what came back', () =>
      Object.keys(lost).every((key) => bob.map.get(key).length === 1),
    );
    expect(shown(bob)).toEqual(whole);
    expect(rootsOfBob()).toBe(syncsOfBob);
    expect(await stored()).toEqual(whole);
    const pushed = framesOf(alice, 'ORMAP_PUSH_DIFF', MAP)
      .flatMap((frame) => frame.payload.entries)
      .flatMap((entry) => entry.records.map(() => entry.key));
    expect(pushed.sort()).toEqual(Object.keys(lost).sort());
    // The connection took it all and still works.
    alice.map.add('after', 'Z');
    await acknowledged(alice);
    expect(alice.engine.connectionGeneration).toBe(connection);

    const fresh = await newDevice('fresh');
    await until('a fresh device has synced', () => fresh.map.get('after').length === 1);
    await until(
      'the fresh device holds all',
      () => fresh.map.allKeys().length === alice.map.allKeys().length,
    );
    expect(shown(fresh)).toEqual({ ...whole, after: ['Z'] });

    alice.sent.length = 0;
    const second = await reconnect(alice);
    expect(second.rootHash).toBe(alice.map.getMerkleTree().getRootHash());
    expect(framesOf(alice, 'ORMAP_PUSH_DIFF', MAP)).toEqual([]);
  },
  120_000,
);

test('a record whose TTL passed while the device was away does not come back', async () => {
  const alice = await deviceOfAServerThatLost(
    (map) => map.add(ANCHOR, 'A'),
    (map) => {
      map.add(LOST, 'V');
      map.add('session', 'S', 3_000);
    },
  );
  const bob = await onlineSubscriber();
  await until('the record has expired', () => alice.map.get('session').length === 0);

  alice.sent.length = 0;
  await reconnect(alice);
  await until('the online device shows what came back', () => bob.map.get(LOST).length === 1);
  const pushed = framesOf(alice, 'ORMAP_PUSH_DIFF', MAP).flatMap((frame) => frame.payload.entries);
  expect(pushed.map((entry) => entry.key)).toEqual([LOST]);
  expect(await stored()).toEqual({ [ANCHOR]: ['A'], [LOST]: ['V'] });
  expect(bob.map.get('session')).toEqual([]);
}, 60_000);

test('a device is back to normal after one full resync although the server holds nothing of one map', async () => {
  const dir = newDir();
  await startServer(dir);
  const alice = await newDevice('alice');
  alice.map.add(ANCHOR, 'A');
  alice.map.add(ANCHOR, 'gone');
  await acknowledged(alice);
  alice.map.remove(ANCHOR, 'gone');
  await acknowledged(alice);
  // A server that starts with a stored tombstone answers every device it does not know
  // with a full resync.
  await stopServer();
  await startServer(dir);

  const carol = await newDevice('carol', EMPTY);
  for (const name of [MAP, EMPTY]) {
    expect((await rootOf(carol, name)).fullResync).toBe(true);
  }
  await until('Carol has confirmed the epoch', () => carol.engine.lastAckedEpoch > 0);
  expect(shown(carol)).toEqual({ [ANCHOR]: ['A'] });
  expect(framesOf(carol, 'ORMAP_MERKLE_REQ_BUCKET', EMPTY)).toEqual([]);
  // Once a later write is answered, the server has read the confirmation too.
  carol.map.add('mine', 'Z');
  await acknowledged(carol);

  const first = roots.length;
  await reconnect(carol);
  for (const name of [MAP, EMPTY]) {
    expect((await rootOf(carol, name, first)).fullResync).toBeFalsy();
  }
}, 60_000);
