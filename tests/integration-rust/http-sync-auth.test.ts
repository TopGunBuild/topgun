/**
 * Who is served on `POST /sync` and at the admin login, against the real server
 * binary.
 *
 * On a server with a `JWT_SECRET` a request without a token that verifies is
 * answered 401 and nothing of it is applied; a WebSocket reader looks for the
 * records. On a `TOPGUN_NO_AUTH` server everybody is served.
 */

import * as jwt from 'jsonwebtoken';

import { deserialize, serialize } from '@topgunbuild/core';

import {
  createLWWRecord,
  createRustTestClient,
  createTestToken,
  spawnRustServer,
  SpawnedServer,
} from './helpers';

const JWT_SECRET = 'test-e2e-secret';
const WAIT_MS = 10_000;

const now = () => Math.floor(Date.now() / 1000);

function sign(claims: object, secret = JWT_SECRET): string {
  return jwt.sign({ sub: 'alice', roles: ['USER'], exp: now() + 3600, ...claims }, secret);
}

/** Headers no server with a secret may serve. */
const REFUSED: Array<[string, () => string | undefined]> = [
  ['no header', () => undefined],
  ['a scheme and nothing else', () => 'Bearer '],
  ['nonsense', () => 'Bearer not-a-token'],
  ['an expired token', () => `Bearer ${sign({ exp: now() - 120 })}`],
  ['a token of another secret', () => `Bearer ${sign({}, 'another-secret')}`],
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
const query = (mapName: string) => ({ queries: [{ queryId: 'q', mapName, filter: null }] });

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

describe('Integration: who the HTTP routes serve', () => {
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
    expect([asked.status, asked.body.queryResults[0].results]).toEqual([200, [{ key: 'valid' }]]);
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
      body: JSON.stringify({ id: 'all', mapPattern: '*', action: 'all', effect: 'allow' }),
    });
    expect(policy.ok).toBe(true);
    await checkMap(port, 'open-policy');
  });

  test('a TOPGUN_NO_AUTH server serves a request with no token and with nonsense for one', async () => {
    server = await spawnRustServer({ env: { TOPGUN_NO_AUTH: '1' } });
    const { port } = server;
    for (const header of [undefined, 'Bearer not-a-token']) {
      const wrote = await post(port, header, write('open', 'k'));
      expect([wrote.status, wrote.body.ack.lastId]).toEqual([200, '1']);
      const asked = await post(port, header, query('open'));
      expect([asked.status, asked.body.queryResults[0].results]).toEqual([200, [{ key: 'k' }]]);
    }
  });

  test('an empty admin password admits nobody, a configured one its owner', async () => {
    const login = async (port: number, password: string) => {
      const response = await fetch(`http://127.0.0.1:${port}/api/auth/login`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ username: 'admin', password }),
      });
      const body = (await response.json()) as { token?: string; message?: string };
      return [response.status, body.message ?? typeof body.token];
    };

    server = await spawnRustServer({ env: { TOPGUN_ADMIN_PASSWORD: '' } });
    expect(await login(server.port, '')).toEqual([500, 'admin password not configured']);
    await server.cleanup();

    server = await spawnRustServer({ env: { TOPGUN_ADMIN_PASSWORD: 's3cret' } });
    expect(await login(server.port, '')).toEqual([401, 'invalid credentials']);
    expect(await login(server.port, 's3cret')).toEqual([200, 'string']);
  });
});
