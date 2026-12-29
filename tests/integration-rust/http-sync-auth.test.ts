/**
 * Who is served on `POST /sync` (TG-AUTH-003), against the real server binary.
 *
 * On a server with a `JWT_SECRET` a request without a token that verifies is
 * answered 401 and nothing of it is applied, with policies and without them; a
 * WebSocket reader looks for the records. On a `TOPGUN_NO_AUTH` server everybody
 * is served. The last test is the real client over HTTP with an expired token.
 */

import { randomBytes } from 'crypto';
import * as jwt from 'jsonwebtoken';

import { HLC, deserialize, serialize } from '@topgunbuild/core';
import { HttpSyncProvider, SyncEngine } from '@topgunbuild/client';

import {
  createLWWRecord,
  createRustTestClient,
  createTestToken,
  MemoryStorageAdapter,
  spawnRustServer,
  SpawnedServer,
  waitUntil,
} from './helpers';

const JWT_SECRET = 'test-e2e-secret';
const WAIT_MS = 10_000;

const now = () => Math.floor(Date.now() / 1000);

function sign(claims: object, secret = JWT_SECRET): string {
  return jwt.sign({ sub: 'alice', roles: ['USER'], exp: now() + 3600, ...claims }, secret);
}

const EXPIRED = () => sign({ exp: now() - 120 });

/** Headers no server with a secret may serve. */
const REFUSED: Array<[string, () => string | undefined]> = [
  ['no header', () => undefined],
  ['nonsense', () => 'Bearer not-a-token'],
  ['an expired token', () => `Bearer ${EXPIRED()}`],
  ['a token of another secret', () => `Bearer ${sign({}, randomBytes(32).toString('hex'))}`],
];

async function post(port: number, authorization: string | undefined, half: object) {
  const response = await fetch(`http://127.0.0.1:${port}/sync`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/msgpack',
      ...(authorization === undefined ? {} : { Authorization: authorization }),
    },
    body: Buffer.from(
      serialize({
        clientId: 'raw-http',
        clientHlc: { millis: Date.now(), counter: 0, nodeId: 'raw-http' },
        ...half,
      }),
    ),
  });
  const bytes = new Uint8Array(await response.arrayBuffer());
  return { status: response.status, body: response.ok ? deserialize<any>(bytes) : null };
}

const write = (mapName: string, key: string) => ({
  operations: [{ id: '1', mapName, opType: 'PUT', key, record: createLWWRecord({ key }) }],
});
const query = (mapName: string) => ({ queries: [{ queryId: 'q', mapName, query: {} }] });

/** The keys a WebSocket reader finds in `mapName`. */
async function serverKeys(port: number, mapName: string): Promise<string[]> {
  const reader = await createRustTestClient(port, { userId: 'reader', roles: ['USER'] });
  try {
    await reader.waitForMessage('AUTH_ACK', WAIT_MS);
    reader.send({ type: 'QUERY_SUB', payload: { queryId: 'r', mapName, query: {} } });
    const response = await reader.waitForMessage('QUERY_RESP', WAIT_MS);
    return response.payload.results.map((r: { key: string }) => r.key).sort();
  } finally {
    reader.close();
  }
}

describe('Integration: POST /sync asks for a token when the server has a secret', () => {
  let server: SpawnedServer | null = null;

  afterEach(async () => {
    await server?.cleanup();
    server = null;
  });

  /** Every refused header writes and asks for `mapName`; then a valid token does. */
  async function checkMap(port: number, mapName: string) {
    const statuses: Array<[string, number, number]> = [];
    for (const [label, header] of REFUSED) {
      const wrote = await post(port, header(), write(mapName, label));
      const asked = await post(port, header(), query(mapName));
      statuses.push([label, wrote.status, asked.status]);
    }
    expect(statuses).toEqual(REFUSED.map(([label]) => [label, 401, 401]));

    const alice = `Bearer ${sign({})}`;
    const wrote = await post(port, alice, write(mapName, 'valid'));
    expect([wrote.status, wrote.body.ack.lastId]).toEqual([200, '1']);
    const asked = await post(port, alice, query(mapName));
    expect([asked.status, asked.body.queryResults[0].results]).toEqual([
      200,
      [{ key: 'valid', value: { key: 'valid' } }],
    ]);
    // Expired, but within the leeway the WebSocket handshake grants as well.
    const lately = await post(port, `Bearer ${sign({ exp: now() - 30 })}`, query(mapName));
    expect(lately.status).toBe(200);

    expect(await serverKeys(port, mapName)).toEqual(['valid']);
  }

  test('a refused token neither writes nor reads, without policies and with one that allows everything', async () => {
    server = await spawnRustServer();
    const { port } = server;
    await checkMap(port, 'no-policies');

    const policy = await fetch(`http://127.0.0.1:${port}/api/admin/policies`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Authorization: `Bearer ${createTestToken('operator', ['admin'])}`,
      },
      body: JSON.stringify({ id: 'all', mapPattern: '**', action: 'all', effect: 'allow' }),
    });
    expect(policy.ok).toBe(true);
    await checkMap(port, 'open-policy');
  });

  test('a token whose tenant or guest claim is refused is answered 401', async () => {
    server = await spawnRustServer({
      env: { TOPGUN_TENANT_CLAIM: 'org_id', TOPGUN_GUEST_CLAIM: 'tg_guest' },
    });
    const { port } = server;
    const cases: Array<[string, object, number]> = [
      ['a user of a tenant', { org_id: 'acme' }, 200],
      ['a guest of a tenant', { org_id: 'acme', tg_guest: true }, 200],
      ['no tenant', {}, 401],
      ['a tenant with a dot', { org_id: 'ac.me' }, 401],
      ['a guest claim that is no boolean', { org_id: 'acme', tg_guest: 'true' }, 401],
    ];
    const statuses: Array<[string, number]> = [];
    for (const [label, claims] of cases) {
      const { status } = await post(port, `Bearer ${sign(claims)}`, write('acme.notes', label));
      statuses.push([label, status]);
    }
    expect(statuses).toEqual(cases.map(([label, , status]) => [label, status]));
  });

  test('a TOPGUN_NO_AUTH server serves a request with no token and with nonsense for one', async () => {
    server = await spawnRustServer({ env: { TOPGUN_NO_AUTH: 'true' } });
    const { port } = server;
    for (const header of [undefined, 'Bearer not-a-token']) {
      const wrote = await post(port, header, write('open', 'k'));
      expect([wrote.status, wrote.body.ack.lastId]).toEqual([200, '1']);
      const asked = await post(port, header, query('open'));
      expect([asked.status, asked.body.queryResults[0].results]).toEqual([
        200,
        [{ key: 'k', value: { key: 'k' } }],
      ]);
    }
  });

  test('a client with an expired token is disconnected, keeps its write and delivers it once after a new token', async () => {
    server = await spawnRustServer();
    const { port } = server;
    const statuses: number[] = [];
    const delivered: string[] = [];
    const hlc = new HLC('http-client');
    const provider = new HttpSyncProvider({
      url: `http://127.0.0.1:${port}`,
      clientId: 'http-client',
      hlc,
      authToken: EXPIRED(),
      pollIntervalMs: 200,
      fetchImpl: async (input, init) => {
        const sent = deserialize<any>(new Uint8Array(init!.body as ArrayBuffer));
        const response = await fetch(input, init);
        statuses.push(response.status);
        if (response.ok) {
          delivered.push(...(sent.operations ?? []).map((op: { id: string }) => op.id));
        }
        return response;
      },
    });
    const engine = new SyncEngine({
      nodeId: 'http-client',
      connectionProvider: provider,
      storageAdapter: new MemoryStorageAdapter(),
    });
    try {
      const timestamp = hlc.now();
      const id = await engine.recordOperation('kept', 'PUT', 'k', {
        record: { value: { key: 'k' }, timestamp },
        timestamp,
      });
      await waitUntil(() => statuses.length >= 3, WAIT_MS);
      expect(engine.getConnectionState()).toBe('DISCONNECTED');
      expect(new Set(statuses)).toEqual(new Set([401]));
      expect(engine.getPendingOpsCount()).toBe(1);
      expect(await serverKeys(port, 'kept')).toEqual([]);

      provider.setAuthToken(createTestToken('alice'));
      await waitUntil(() => engine.getConnectionState() === 'CONNECTED', WAIT_MS);
      await waitUntil(() => engine.getPendingOpsCount() === 0, WAIT_MS);
      const polls = statuses.length;
      await waitUntil(() => statuses.length >= polls + 3, WAIT_MS);
      expect(delivered).toEqual([id]);
      expect(await serverKeys(port, 'kept')).toEqual(['k']);
    } finally {
      engine.close();
    }
  });
});
