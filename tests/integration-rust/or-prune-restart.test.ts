/**
 * Integration: a removed OR-Map value stays removed when the server restarts
 * after it pruned the tombstone.
 *
 * A device that was away still holds the value and never heard of the remove.
 * Once the tombstone is gone, only the server's memory of how far it pruned
 * tells that device apart from one in good order, so that has to survive a
 * restart, a clean one and `kill -9` alike. The device is then answered with a
 * full resync instead of an ordinary walk, whose push would bring the value
 * back for everyone.
 *
 * The server waits for an absent device over a restart, so the tombstone goes only
 * where a start finds more of them than it waits for. With one tombstone an epoch a
 * test can get there; at the default width the tombstone is simply still held.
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
/** A pass over the tombstones of two bursts, each stored with an fsync of its own. */
const LONG_PRUNE_MS = 90_000;
const MAP = 'prune_restart_or';
const KEY = 'removed-and-kept';
const FILLER = 'filler';

/** A TCP relay in front of the server, so one device can be taken off the network. */
class Link {
  target = 0;
  port = 0;
  private up = true;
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
    outbound.pipe(inbound);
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

async function startServer(epochWidth: string | undefined): Promise<void> {
  server = await spawnRustServer({
    env: {
      STORAGE_BACKEND: 'rocksdb',
      TOPGUN_DATA_DIR: path.join(dir, 'data'),
      TOPGUN_REDB_PATH: path.join(dir, 'legacy.redb'),
      TOPGUN_WAL_DIR: path.join(dir, 'wal'),
      TOPGUN_WAL_FSYNC_POLICY: 'per_op',
      RUST_LOG: 'error',
      ...(epochWidth === undefined ? {} : { TOPGUN_EPOCH_WIDTH: epochWidth }),
    },
  });
  for (const device of devices) device.link.target = server.port;
}

async function stopServer(how: 'clean' | 'kill'): Promise<void> {
  const { process: child, cleanup } = server!;
  server = null;
  const gone = () => child.exitCode !== null || child.signalCode !== null;
  if (how === 'kill') {
    child.kill('SIGKILL');
    await until('the server is killed', gone);
  }
  await cleanup();
  await until('the server has exited', gone);
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- private client state read by the test
const engineOf = (device: Device): any => (device.client as any).syncEngine;

const connected = (client: TopGunClient) => client.getConnectionState() === SyncState.CONNECTED;

async function newDevice(user: string): Promise<Device> {
  const link = new Link();
  await link.listen();
  link.target = server!.port;
  const token = createTestToken(user, ['ADMIN']);
  const client = new TopGunClient({
    serverUrl: `ws://127.0.0.1:${link.port}/ws`,
    storage: new MemoryStorageAdapter(),
    auth: { getToken: async () => token },
    backoff: { initialDelayMs: 50, maxDelayMs: 100, jitter: false, maxRetries: 100_000 },
  });
  const device: Device = { client, link, map: client.getORMap<string, string>(MAP) };
  devices.push(device);
  await client.start();
  await until(`${user} connects`, () => connected(client));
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

/**
 * The keys of a map arrive in several answers, in any order, so one key that is there says nothing
 * about another. The device confirms an epoch once it has merged them all.
 */
const firstSyncEnded = (device: Device) =>
  until('the first sync of the device has ended', () => engineOf(device).lastAckedEpoch > 0);

/** Moves on by one epoch and lets a prune pass run after `device` confirmed the one before. */
async function anotherRound(device: Device, round: number): Promise<void> {
  device.map.add(FILLER, `f${round}`);
  device.map.remove(FILLER, `f${round}`);
  await acknowledged(device);
  await reconnect(device);
}

/**
 * Two restarts, each after 600 removes of `device`, so that the second start finds more
 * tombstones than it keeps waiting for absent devices with (1002 at one tombstone an epoch).
 *
 * Nobody confirms after a burst before its restart. The counter then falls back to the last
 * confirmed epoch, and the absent device is never 1000 epochs behind, where the server would
 * delete its row: with the row there, only the boundary tells it from a device in good order.
 */
async function restartUntilTheAbsentAreGivenUp(device: Device): Promise<void> {
  for (const burst of [1, 2]) {
    for (let n = 0; n < 600; n++) {
      device.map.add(`burst-${burst}-${n}`, 'b');
      device.map.remove(`burst-${burst}-${n}`, 'b');
    }
    await acknowledged(device);
    device.link.cut();
    await stopServer('clean');
    await startServer('1');
    const before = engineOf(device).lastAckedEpoch;
    await reconnect(device);
    await until(
      'the first sync after the start is confirmed',
      () => engineOf(device).lastAckedEpoch !== before && engineOf(device).lastAckedEpoch > 0,
    );
  }
}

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
  dir = fs.mkdtempSync(path.join(os.tmpdir(), 'topgun-prune-restart-'));
});

afterEach(async () => {
  for (const { client, link } of devices) {
    await client.close();
    link.close();
  }
  devices = [];
  if (server) await stopServer('clean');
  fs.rmSync(dir, { recursive: true, force: true });
});

test.each([
  { width: '1', lastStop: 'clean' },
  { width: '1', lastStop: 'kill' },
  { width: undefined, lastStop: 'clean' },
  { width: undefined, lastStop: 'kill' },
] as const)(
  'a device that was away brings no removed value back after a restart (epoch width $width, last stop $lastStop)',
  async ({ width, lastStop }) => {
    await startServer(width);
    const alice = await newDevice('alice');
    const carol = await newDevice('carol');
    alice.map.add(KEY, 'X');
    alice.map.add(KEY, 'Y');
    alice.map.add(FILLER, 'f0');
    await acknowledged(alice);
    alice.map.remove(FILLER, 'f0');
    await acknowledged(alice);
    await until('Carol holds both values and has confirmed an epoch', async () => {
      await reconnect(carol);
      return values(carol, KEY).length === 2 && engineOf(carol).lastAckedEpoch > 0;
    });
    carol.link.cut();

    alice.map.remove(KEY, 'X');
    await acknowledged(alice);
    expect(await stored(KEY)).toEqual(['Y']);

    const pruned = width === '1';
    if (pruned) {
      await restartUntilTheAbsentAreGivenUp(alice);
      let round = 0;
      await until(
        "X's tombstone is pruned",
        async () => {
          await anotherRound(alice, ++round);
          return (await slot(KEY)).tombstones.length === 0;
        },
        LONG_PRUNE_MS,
      );
    } else {
      alice.link.cut();
      await stopServer('clean');
      await startServer(width);
      alice.link.connect();
      for (let round = 1; round <= 5; round++) await anotherRound(alice, round);
      expect((await slot(KEY)).tombstones).toHaveLength(1);
    }

    alice.link.cut();
    await stopServer(lastStop);
    await startServer(width);
    expect((await slot(KEY)).tombstones).toHaveLength(pruned ? 0 : 1);
    expect(values(carol, KEY)).toEqual(['X', 'Y']);

    const root = await reconnect(carol);
    if (pruned) expect(root.fullResync).toBe(true);
    // The resync drops her map before the server's records arrive, so for a
    // moment she holds neither value.
    await until(
      'Carol has taken over the state of the server',
      () => values(carol, KEY).join() === 'Y',
    );
    // Her own writes go on, and by the time the server has one, whatever her
    // walk pushed has arrived before it.
    carol.map.add('mine', 'Z');
    await acknowledged(carol);
    expect(await stored('mine')).toEqual(['Z']);
    expect(await stored(KEY)).toEqual(['Y']);

    const fresh = await newDevice('fresh');
    await firstSyncEnded(fresh);
    expect(values(fresh, 'mine')).toHaveLength(1);
    expect(values(fresh, KEY)).toEqual(['Y']);
  },
  240_000,
);

/**
 * The other side of the same record: a server that pruned nothing has to know
 * that after a restart too, or it takes the highest confirmed epoch for the
 * boundary and resyncs every device behind it.
 */
test('a server that pruned nothing sends no device into a full resync after restarts', async () => {
  const confirmed = (device: Device, above: number) =>
    until('the device has confirmed an epoch', () => engineOf(device).lastAckedEpoch > above);
  await startServer('1');
  const alice = await newDevice('alice');
  const bob = await newDevice('bob');
  alice.map.add(KEY, 'X');
  await acknowledged(alice);
  for (const device of [alice, bob]) {
    await reconnect(device);
    await confirmed(device, 0);
  }
  const first = engineOf(alice).lastAckedEpoch;
  bob.link.cut();
  alice.link.cut();
  await stopServer('clean');

  await startServer('1');
  await reconnect(alice);
  await confirmed(alice, first);
  alice.link.cut();
  await stopServer('clean');

  await startServer('1');
  expect((await reconnect(bob)).fullResync).toBeFalsy();
}, 120_000);

/**
 * The same when the removed value was all its key held. Once the server pruned it has no trace
 * of the key, and a walk hands back what the server lacks (TG-MRK-002), so here nothing but
 * the full resync stands between the device and a removed value that is back.
 */
test.each([
  { width: '1', lastStop: 'clean' },
  { width: '1', lastStop: 'kill' },
  { width: undefined, lastStop: 'clean' },
  { width: undefined, lastStop: 'kill' },
] as const)(
  'a device that was away brings no key back that the server has forgotten (epoch width $width, last stop $lastStop)',
  async ({ width, lastStop }) => {
    await startServer(width);
    const alice = await newDevice('alice');
    const carol = await newDevice('carol');
    alice.map.add(KEY, 'X');
    alice.map.add('other', 'O');
    alice.map.add(FILLER, 'f0');
    await acknowledged(alice);
    alice.map.remove(FILLER, 'f0');
    await acknowledged(alice);
    await until('Carol holds the value and has confirmed an epoch', async () => {
      await reconnect(carol);
      return values(carol, KEY).length === 1 && engineOf(carol).lastAckedEpoch > 0;
    });
    carol.link.cut();
    alice.map.remove(KEY, 'X');
    await acknowledged(alice);

    const pruned = width === '1';
    if (pruned) {
      await restartUntilTheAbsentAreGivenUp(alice);
      let round = 0;
      await until(
        'the server has forgotten the key',
        async () => {
          await anotherRound(alice, ++round);
          return (await slot(KEY)) === undefined;
        },
        LONG_PRUNE_MS,
      );
    } else {
      alice.link.cut();
      await stopServer('clean');
      await startServer(width);
      alice.link.connect();
      for (let round = 1; round <= 5; round++) await anotherRound(alice, round);
    }
    alice.link.cut();
    await stopServer(lastStop);
    await startServer(width);
    if (pruned) expect(await slot(KEY)).toBeUndefined();
    else expect((await slot(KEY)).tombstones).toHaveLength(1);
    expect(values(carol, KEY)).toEqual(['X']);

    await reconnect(carol);
    // A full resync forgets the epoch she confirmed, and ends with a new one.
    await until('her sync has ended', () => engineOf(carol).lastAckedEpoch > 0);
    carol.map.add('mine', 'Z');
    await acknowledged(carol);
    // By then the server has read whatever her walk pushed, and one more walk of hers.
    await reconnect(carol);
    carol.map.add('mine', 'Z2');
    await acknowledged(carol);
    expect(await stored(KEY)).toEqual([]);
    expect(values(carol, KEY)).toEqual([]);
    const fresh = await newDevice('fresh');
    await firstSyncEnded(fresh);
    expect(values(fresh, 'mine')).toHaveLength(2);
    expect(values(fresh, KEY)).toEqual([]);
  },
  240_000,
);
