/**
 * Integration: a removed OR-Map value stays removed when the server restarts
 * while the device that added it is away and has not heard that its add arrived.
 *
 * The device sends that add again when it returns. What tells the server that the
 * value was removed in the meantime is the tombstone, so the server has to keep it
 * for this device over the restart, clean or by `kill -9`: also for a device that
 * never confirmed a sync, which an add in a first session is.
 */

import * as fs from 'fs';
import * as net from 'net';
import * as os from 'os';
import * as path from 'path';

import { TopGunClient, SyncState } from '@topgunbuild/client';
import type { ORMap } from '@topgunbuild/core';

import { createTestToken, MemoryStorageAdapter, spawnRustServer, SpawnedServer } from './helpers';
import { merkleLeaves, sleep } from './helpers/two-binary';

const WAIT_MS = 20_000;
const MAP = 'restart_waits_or';
const KEY = 'removed-and-kept';
const FILLER = 'filler';

/** A TCP relay in front of the server, so one device can be taken off the network. */
class Link {
  target = 0;
  port = 0;
  /** Drops what the server sends, so an op arrives and its ack does not. */
  muted = false;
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
    outbound.on('data', (data) => {
      if (!this.muted) inbound.write(data);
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
}

let server: SpawnedServer | null = null;
let devices: Device[] = [];
let dir = '';

async function until(what: string, holds: () => boolean | Promise<boolean>): Promise<void> {
  const deadline = Date.now() + WAIT_MS;
  while (!(await holds())) {
    if (Date.now() > deadline) throw new Error(`timed out: ${what}`);
    await sleep(50);
  }
}

async function startServer(): Promise<void> {
  server = await spawnRustServer({
    env: {
      STORAGE_BACKEND: 'rocksdb',
      TOPGUN_DATA_DIR: path.join(dir, 'data'),
      TOPGUN_REDB_PATH: path.join(dir, 'legacy.redb'),
      TOPGUN_WAL_DIR: path.join(dir, 'wal'),
      TOPGUN_WAL_FSYNC_POLICY: 'per_op',
      RUST_LOG: 'error',
      TOPGUN_EPOCH_WIDTH: '1',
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

/**
 * `mapOpened: 'unheard'` opens the map once the connection stands and the server's answers no
 * longer arrive, so the device confirms no sync there.
 */
async function newDevice(user: string, mapOpened: 'first' | 'unheard' = 'first'): Promise<Device> {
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
  let map = mapOpened === 'first' ? client.getORMap<string, string>(MAP) : undefined;
  await client.start();
  await until(`${user} connects`, () => connected(client));
  link.muted = mapOpened === 'unheard';
  map ??= client.getORMap<string, string>(MAP);
  const device: Device = { client, link, map };
  devices.push(device);
  return device;
}

async function reconnect(device: Device): Promise<void> {
  device.link.cut();
  await until('the device is offline', () => !connected(device.client));
  device.link.connect();
  await until('the device is online', () => connected(device.client));
}

const confirmedEpoch = (device: Device): number => engineOf(device).lastAckedEpoch;

/**
 * Closes an epoch, then confirms the next one on a new connection. Two removes, because the first
 * one after a start goes into an epoch that is open already and may be confirmed. And again where
 * they closed none: a remove made while the walk of the connection runs can reach the server with
 * the walk's push first, and a tombstone that came by a push gets no epoch.
 */
async function closeAndConfirm(device: Device, round: string): Promise<void> {
  const before = confirmedEpoch(device);
  let attempt = 0;
  await until(`epoch confirmed, ${round}`, async () => {
    if (confirmedEpoch(device) > before) return true;
    attempt += 1;
    for (const value of [`${round}.${attempt}`, `${round}.${attempt}+`]) {
      device.map.add(FILLER, value);
      device.map.remove(FILLER, value);
    }
    await acknowledged(device);
    await reconnect(device);
    await sleep(100);
    return confirmedEpoch(device) > before;
  });
}

/** The highest epoch whose tombstones are durable. A prune takes none above it. */
async function durableEpoch(): Promise<number> {
  const text = await (await fetch(`http://127.0.0.1:${server!.port}/metrics`)).text();
  return Number(/^topgun_or_prune_durable_epoch_watermark (\d+)/m.exec(text)?.[1] ?? 0);
}

/**
 * Six rounds and more, until nothing but a device that is waited for keeps the tombstones
 * stored before them: they are durable, which takes until the next sync of the store, and
 * `device` has confirmed them. Each round's remove asks for a prune pass.
 */
async function confirmUntilPrunable(device: Device, name: string): Promise<void> {
  const last = confirmedEpoch(device) + 1;
  let round = 0;
  await until(`the tombstones are durable, ${name}`, async () => {
    round += 1;
    await closeAndConfirm(device, `${name}${round}`);
    if (round >= 6 && (await durableEpoch()) >= last) return true;
    await sleep(200);
    return false;
  });
  for (let more = 1; more <= 2; more++) await closeAndConfirm(device, `${name}-more${more}`);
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

beforeEach(() => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), 'topgun-restart-waits-'));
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

const tombstoneHeld = async (tag: string) => ((await slot(KEY))?.tombstones ?? []).includes(tag);

const unanswered = (device: Device) =>
  engineOf(device).opLog.filter((op: { synced?: boolean | number }) => !op.synced).length;

test.each([
  { carolHad: 'confirmed', restart: 'clean' },
  { carolHad: 'confirmed', restart: 'kill' },
  { carolHad: 'not confirmed', restart: 'clean' },
  { carolHad: 'not confirmed', restart: 'kill' },
] as const)(
  'a removed value stays removed when the server restarts while its device is away ($carolHad before, $restart)',
  async ({ carolHad, restart }) => {
    await startServer();
    const alice = await newDevice('alice');
    alice.map.add(KEY, 'Y');
    await acknowledged(alice);
    await closeAndConfirm(alice, 'first');

    const carol = await newDevice('carol', carolHad === 'confirmed' ? 'first' : 'unheard');
    if (carolHad === 'confirmed') {
      await until('Carol has confirmed an epoch', () => confirmedEpoch(carol) > 0);
    } else {
      // The client opens a late map in the store of the device before it takes a write.
      await sleep(300);
    }
    carol.link.muted = true;
    const tag = carol.map.add(KEY, 'X').tag;
    await until('the server has X', async () => (await stored(KEY)).includes('X'));
    carol.link.cut();
    carol.link.muted = false;
    await until('Carol is offline', () => !connected(carol.client));
    expect(unanswered(carol)).toBe(1);
    expect(confirmedEpoch(carol) > 0).toBe(carolHad === 'confirmed');
    carol.map.add('mine', 'Z');

    await until('Alice holds X', async () => {
      await reconnect(alice);
      await sleep(200);
      return values(alice, KEY).length === 2;
    });
    alice.map.remove(KEY, 'X');
    await acknowledged(alice);
    await confirmUntilPrunable(alice, 'before');
    const heldBefore = await tombstoneHeld(tag);

    alice.link.cut();
    await stopServer(restart);
    await startServer();
    alice.link.connect();
    await until('Alice is back', () => connected(alice.client));
    await confirmUntilPrunable(alice, 'after');
    const heldAfter = await tombstoneHeld(tag);
    // Alice holds the tombstone herself and would heal a server that had lost it.
    alice.link.cut();

    await reconnect(carol);
    await acknowledged(carol);
    await until('Carol has confirmed', () => confirmedEpoch(carol) > 0);
    await reconnect(carol);
    await acknowledged(carol);
    // Whatever Carol's walk pushed is read by the server before this add of hers.
    carol.map.add('mine', 'Z2');
    await acknowledged(carol);
    // The keys of a map arrive in several answers. A device confirms once it has merged them all.
    const fresh = await newDevice('fresh');
    await until('a fresh device has synced', () => confirmedEpoch(fresh) > 0);
    // One comparison, so that a server that lost the tombstone also shows what follows.
    expect({
      heldBefore,
      heldAfter,
      server: await stored(KEY),
      carol: values(carol, KEY),
      fresh: values(fresh, KEY),
      offlineAdd: await stored('mine'),
    }).toEqual({
      heldBefore: true,
      heldAfter: true,
      server: ['Y'],
      carol: ['Y'],
      fresh: ['Y'],
      offlineAdd: ['Z', 'Z2'],
    });

    // Nobody is waited for longer than it takes: once all have confirmed, it goes.
    alice.link.connect();
    await until('Alice is back', () => connected(alice.client));
    await closeAndConfirm(alice, 'last');
    let round = 0;
    await until("X's tombstone is pruned", async () => {
      round += 1;
      await closeAndConfirm(alice, `end${round}`);
      for (const device of [carol, fresh]) await reconnect(device);
      return !(await tombstoneHeld(tag));
    });
    expect(await stored(KEY)).toEqual(['Y']);
  },
  180_000,
);
