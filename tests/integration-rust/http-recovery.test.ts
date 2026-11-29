/**
 * A client on the HTTP transport recovers by itself: from polls that fail, from a
 * server that is not there yet, and it stays connected while nothing happens. The
 * engine runs with its default heartbeat, as the documented setup does.
 */

import * as net from 'net';

import { HLC, deserialize } from '@topgunbuild/core';
import { HttpSyncProvider, SyncEngine } from '@topgunbuild/client';

import {
  createRustTestClient,
  createTestToken,
  MemoryStorageAdapter,
  spawnRustServer,
  SpawnedServer,
  waitForSync,
  waitUntil,
} from './helpers';

const POLL_MS = 200;
const WAIT_MS = 10_000;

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

interface SentRequest {
  ops: string[];
  answered: boolean;
}

/** An engine over HTTP whose requests are recorded, and refused while `rejectNext` is above 0. */
function httpClient(port: number) {
  const requests: SentRequest[] = [];
  const control = { rejectNext: 0 };
  const hlc = new HLC('http-client');
  const provider = new HttpSyncProvider({
    url: `http://127.0.0.1:${port}`,
    clientId: 'http-client',
    hlc,
    authToken: createTestToken('alice', ['ADMIN']),
    pollIntervalMs: POLL_MS,
    fetchImpl: async (input, init) => {
      const body = deserialize<any>(new Uint8Array(init!.body as ArrayBuffer));
      const request: SentRequest = {
        ops: (body.operations ?? []).map((op: { id: string }) => op.id),
        answered: false,
      };
      requests.push(request);
      if (control.rejectNext > 0) {
        control.rejectNext -= 1;
        throw new Error('network down');
      }
      const response = await fetch(input, init);
      request.answered = response.ok;
      return response;
    },
  });
  const engine = new SyncEngine({
    nodeId: 'http-client',
    connectionProvider: provider,
    storageAdapter: new MemoryStorageAdapter(),
  });
  const write = (mapName: string, key: string) => {
    const timestamp = hlc.now();
    return engine.recordOperation(mapName, 'PUT', key, {
      record: { value: { key }, timestamp },
      timestamp,
    });
  };
  const stateIs = (state: string) =>
    waitUntil(() => engine.getConnectionState() === state, WAIT_MS, 10);
  return { engine, requests, control, write, stateIs };
}

/** The keys the server holds of `mapName`. */
async function serverKeys(port: number, mapName: string): Promise<string[]> {
  const reader = await createRustTestClient(port, { userId: 'reader', roles: ['ADMIN'] });
  try {
    await reader.waitForMessage('AUTH_ACK', WAIT_MS);
    reader.send({ type: 'QUERY_SUB', payload: { queryId: `q-${mapName}`, mapName, query: {} } });
    const response = await reader.waitForMessage('QUERY_RESP', WAIT_MS);
    return response.payload.results.map((r: { key: string }) => r.key).sort();
  } finally {
    reader.close();
  }
}

describe('Integration: the HTTP transport recovers by itself', () => {
  let server: SpawnedServer | null = null;

  afterEach(async () => {
    await server?.cleanup();
    server = null;
  });

  test('(a) writes before, during and after three failed polls reach the server, each in one answered request', async () => {
    server = await spawnRustServer();
    const { engine, requests, control, write, stateIs } = httpClient(server.port);
    try {
      await stateIs('CONNECTED');

      control.rejectNext = 3;
      const before = await write('recovery', 'before');
      await stateIs('DISCONNECTED');
      const during = await write('recovery', 'during');
      await stateIs('CONNECTED');
      expect(control.rejectNext).toBe(0);
      const after = await write('recovery', 'after');

      await waitUntil(() => engine.getPendingOpsCount() === 0, WAIT_MS);
      expect(await serverKeys(server.port, 'recovery')).toEqual(['after', 'before', 'during']);
      const answered = requests.filter((r) => r.answered).flatMap((r) => r.ops);
      expect(answered.sort()).toEqual([before, during, after].sort());
      expect(engine.getConnectionState()).toBe('CONNECTED');
    } finally {
      engine.close();
    }
  });

  test('(b) a client started before its server connects once the server is there', async () => {
    const port = await freePort();
    const { engine, requests, write, stateIs } = httpClient(port);
    try {
      await stateIs('DISCONNECTED');
      await write('late-server', 'written while down');
      await waitUntil(() => requests.length >= 3, WAIT_MS);

      server = await spawnRustServer({ port });
      await stateIs('CONNECTED');
      await waitUntil(() => engine.getPendingOpsCount() === 0, WAIT_MS);
      expect(await serverKeys(port, 'late-server')).toEqual(['written while down']);
    } finally {
      engine.close();
    }
  });

  test('(c) an idle client stays connected', async () => {
    server = await spawnRustServer();
    const { engine, stateIs } = httpClient(server.port);
    try {
      await stateIs('CONNECTED');
      const states: string[] = [];
      engine.onConnectionStateChange(({ to }) => states.push(to));

      // Longer than the heartbeat's timeout plus one of its intervals.
      await waitForSync(25_000);
      expect(states).toEqual([]);
      expect(engine.getConnectionState()).toBe('CONNECTED');
    } finally {
      engine.close();
    }
  });
});
