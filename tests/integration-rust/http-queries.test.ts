/**
 * Queries over `POST /sync` (TG-LIVE-006), as raw requests against the real
 * server binary.
 *
 * One server with a tenant claim, policies and a store of its own, restarted
 * once. The same query goes over both transports, as an item of `queries` and as
 * a one-shot `QUERY_SUB`, and must get the same rows in the same order, the same
 * `hasMore` and the same error. Then what only a request has: several queries
 * beside operations, items that cannot be read, and a query asked again.
 */

import * as fs from 'fs';
import * as jwt from 'jsonwebtoken';
import * as os from 'os';
import * as path from 'path';

import { deserialize, serialize } from '@topgunbuild/core';

import {
  createLWWRecord,
  createRustTestClient,
  spawnRustServer,
  SpawnedServer,
  TestClient,
  waitForSync,
  waitUntil,
} from './helpers';

const JWT_SECRET = 'test-e2e-secret';
const WAIT_MS = 20_000;
const LIMIT = 10_000;

const sign = (claims: object) => jwt.sign(claims, JWT_SECRET, { expiresIn: '1h' });
const ALICE = sign({ sub: 'alice', roles: ['USER'], org_id: 'acme' });
const OPERATOR = sign({ sub: 'operator', roles: ['admin'] });

const ROWS: Record<string, unknown> = {
  a: { name: 'Ada', age: 36, team: 'x' },
  b: { name: 'Bob', age: 25, team: 'y' },
  c: { name: 'Cy', age: 36, team: 'y' },
  d: { name: 'Di', age: 52, team: 'x' },
  e: { name: 'Eve', team: 'x' },
  text: 'no object',
};

let dir: string;
let server: SpawnedServer;
let client: TestClient;
let opSeq = 0;
let querySeq = 0;

async function start(): Promise<void> {
  server = await spawnRustServer({
    env: {
      STORAGE_BACKEND: 'rocksdb',
      TOPGUN_TENANT_CLAIM: 'org_id',
      TOPGUN_DATA_DIR: path.join(dir, 'topgun-data'),
      TOPGUN_REDB_PATH: path.join(dir, 'topgun.redb'),
      TOPGUN_WAL_DIR: path.join(dir, 'wal'),
      TOPGUN_INDEX_PATH: path.join(dir, 'scalar_indexes.json'),
      TOPGUN_VECTOR_INDEX_PATH: path.join(dir, 'vector_indexes.json'),
    },
  });
  client = await createRustTestClient(server.port, { autoAuth: false });
  await client.waitForMessage('AUTH_REQUIRED', WAIT_MS);
  client.send({ type: 'AUTH', token: ALICE });
  await client.waitForMessage('AUTH_ACK', WAIT_MS);
}

async function stop(): Promise<void> {
  client?.close();
  if (!server) return;
  await server.cleanup();
  await waitUntil(
    () => server.process.exitCode !== null || server.process.signalCode !== null,
    WAIT_MS,
  );
}

async function sync(half: object): Promise<any> {
  const response = await fetch(`http://127.0.0.1:${server.port}/sync`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/msgpack', Authorization: `Bearer ${ALICE}` },
    body: Buffer.from(
      serialize({
        clientId: 'http-queries',
        clientHlc: { millis: Date.now(), counter: 0, nodeId: 'http-queries' },
        ...half,
      }),
    ),
  });
  expect(response.status).toBe(200);
  return deserialize<any>(new Uint8Array(await response.arrayBuffer()));
}

const put = (mapName: string, key: string, value: unknown, ttlMs?: number) => ({
  id: String(++opSeq),
  mapName,
  opType: 'PUT',
  key,
  record: { ...createLWWRecord(value), ...(ttlMs === undefined ? {} : { ttlMs }) },
});
const remove = (mapName: string, key: string) => ({
  ...put(mapName, key, null),
  opType: 'REMOVE',
});

async function write(ops: Array<{ id: string }>): Promise<void> {
  client.send({ type: 'OP_BATCH', payload: { ops } });
  const { id } = ops[ops.length - 1];
  await waitUntil(
    () => client.messages.some((m) => m.type === 'OP_ACK' && m.payload.lastId === id),
    WAIT_MS,
    10,
  );
}

const by = (field: string, direction = 'asc') => ({ field, direction });

interface Asked {
  mapName: string;
  query: object;
  fields?: string[];
}

/** The answer over each transport, without the cursor, which holds the time. */
async function overBoth(asked: Asked): Promise<{ http: any; ws: any }> {
  const item = { queryId: `q-${++querySeq}`, ...asked };
  const body = await sync({ queries: [item] });
  expect(body.errors).toBeUndefined();
  expect(body.queryResults).toHaveLength(1);
  client.send({ type: 'QUERY_SUB', payload: { ...item, snapshotOnly: true } });
  const answer = () =>
    client.messages.find((m) => m.type === 'QUERY_RESP' && m.payload.queryId === item.queryId);
  await waitUntil(() => answer() !== undefined, WAIT_MS, 10);
  return { http: body.queryResults[0], ws: answer().payload };
}

const withoutCursor = ({ nextCursor, ...rest }: any) => ({
  ...rest,
  hasCursor: nextCursor !== undefined,
});

/** Asks over both transports, compares, and gives the rows. */
async function sameRows(asked: Asked): Promise<any> {
  const { http, ws } = await overBoth(asked);
  expect(withoutCursor(http)).toEqual(withoutCursor(ws));
  expect(http.error).toBeUndefined();
  return http;
}
const keysOf = (answer: any) => answer.results.map((row: any) => row.key);

describe('Integration: queries over POST /sync are answered as a QUERY_SUB is', () => {
  beforeAll(async () => {
    dir = fs.mkdtempSync(path.join(os.tmpdir(), 'topgun-http-queries-'));
    await start();
    for (const [id, mapPattern, effect] of [
      ['all', '**', 'allow'],
      ['closed', 'acme.closed', 'deny'],
    ]) {
      const response = await fetch(`http://127.0.0.1:${server.port}/api/admin/policies`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${OPERATOR}` },
        body: JSON.stringify({ id, mapPattern, action: 'all', effect }),
      });
      expect(response.status).toBe(201);
    }
    await write(Object.entries(ROWS).map(([key, value]) => put('acme.people', key, value)));
    await write(Object.entries(ROWS).map(([key, value]) => put('acme.stored', key, value)));
  });

  afterAll(async () => {
    await stop();
    if (dir) fs.rmSync(dir, { recursive: true, force: true });
  });

  test('the same rows, order and hasMore on both transports', async () => {
    const mapName = 'acme.people';
    const all = await sameRows({ mapName, query: {} });
    expect(Object.fromEntries(all.results.map((r: any) => [r.key, r.value]))).toEqual(ROWS);
    expect(all.results).toHaveLength(6);

    const oldFirst = { sort: [by('age', 'desc'), by('name')] };
    const older = { op: 'gt', attribute: 'age', value: 30 };
    for (const [query, keys] of [
      [{ where: { team: 'y' }, sort: [by('name')] }, ['b', 'c']],
      [{ predicate: older, ...oldFirst }, ['d', 'a', 'c']],
      [{ where: { _key: 'b' } }, ['b']],
      [{ where: { team: 'z' } }, []],
    ] as const) {
      expect(keysOf(await sameRows({ mapName, query }))).toEqual(keys);
    }

    const projected = await sameRows({
      mapName,
      query: { where: { team: 'y' }, sort: [by('name')] },
      fields: ['name'],
    });
    expect(projected.results).toEqual([
      { key: 'b', value: { name: 'Bob' } },
      { key: 'c', value: { name: 'Cy' } },
    ]);

    // Two pages; each transport goes on from the cursor HTTP gave.
    const paged = { predicate: older, ...oldFirst, limit: 2 };
    const first = await sameRows({ mapName, query: paged });
    expect([keysOf(first), first.hasMore]).toEqual([['d', 'a'], true]);
    const second = await sameRows({ mapName, query: { ...paged, cursor: first.nextCursor } });
    expect([keysOf(second), second.hasMore, second.cursorStatus]).toEqual([
      ['c'],
      undefined,
      'valid',
    ]);
  });

  test('a grouped query is served without snapshotOnly', async () => {
    const query = {
      groupBy: ['team'],
      aggregations: [{ func: 'sum', field: 'age' }],
      predicate: { op: 'gt', attribute: 'age', value: 0 },
    };
    // The groups come in no order of their own.
    const { http, ws } = await overBoth({ mapName: 'acme.people', query });
    for (const answer of [http, ws]) {
      expect(answer.error).toBeUndefined();
      const groups = answer.results.map((r: any) => [r.value.team, r.value.__sum_age]);
      expect(groups.sort()).toEqual([
        ['x', 88],
        ['y', 61],
      ]);
    }
  });

  test('an expired record is in no answer', async () => {
    const mapName = 'acme.ttl';
    await write([put(mapName, 'kept', { n: 1 }), put(mapName, 'gone', { n: 2 }, 300)]);
    await waitForSync(600);
    expect(keysOf(await sameRows({ mapName, query: {} }))).toEqual(['kept']);
  });

  test('at most 10,000 rows, and hasMore says that there are others', async () => {
    const mapName = 'acme.many';
    const ops = Array.from({ length: LIMIT + 1 }, (_, i) => put(mapName, `k${i}`, { i }));
    for (let i = 0; i < ops.length; i += 1000) await write(ops.slice(i, i + 1000));
    const answer = await sameRows({ mapName, query: { sort: [by('i')] } });
    expect([answer.results.length, answer.hasMore]).toEqual([LIMIT, true]);
    expect(answer.results[LIMIT - 1].key).toBe(`k${LIMIT - 1}`);
  });

  test('the same error on both transports, and it names no map and no tenant', async () => {
    const query = {};
    const pattern = { predicate: { op: 'regex', attribute: 'name', value: '(' } };
    const refused = 'the query could not be served: forbidden';
    for (const [asked, error] of [
      [{ mapName: 'acme.closed', query }, refused],
      [{ mapName: '_topgun_device_credentials', query }, refused],
      [{ mapName: 'other.people', query }, refused],
      [
        { mapName: 'acme.people', query: pattern },
        'a regular expression of the query does not compile on this server',
      ],
      [
        { mapName: 'acme.people', query: { cursor: 'not-a-cursor' } },
        'the query could not be served: internal',
      ],
    ] as Array<[Asked, string]>) {
      const { http, ws } = await overBoth(asked);
      expect(http).toEqual(ws);
      expect(http).toEqual({
        queryId: http.queryId,
        results: [],
        error,
        code: 'QUERY_FAILED',
      });
    }
  });

  test('one item for each query, in the order asked, beside an operation of the request', async () => {
    const mapName = 'acme.beside';
    const op = put(mapName, 'k', { n: 1 });
    const unreadable = {
      results: [],
      error: 'the query could not be read by this server',
      code: 'QUERY_FAILED',
    };
    const body = await sync({
      operations: [op],
      queries: [
        { queryId: 'unknown', mapName, query: { predicate: { op: 'nope', attribute: 'n' } } },
        { queryId: 'good', mapName, query: {} },
        { mapName, query: {} },
        { queryId: 7, mapName, query: {} },
        'no map',
        { queryId: 'old', mapName, filter: null },
      ],
    });
    expect({ ack: body.ack, errors: body.errors, queryResults: body.queryResults }).toEqual({
      ack: { lastId: op.id },
      errors: undefined,
      queryResults: [
        { queryId: 'unknown', ...unreadable },
        // It sees the operation of its own request.
        { queryId: 'good', results: [{ key: 'k', value: { n: 1 } }], cursorStatus: 'none' },
        { queryId: 'old', ...unreadable },
      ],
    });
    expect(keysOf(await sameRows({ mapName, query: {} }))).toEqual(['k']);
  });

  test('a query without any filter, asked again, follows every change', async () => {
    const mapName = 'acme.polled';
    const poll = async () => {
      const { queryResults } = await sync({
        queries: [
          { queryId: 'all', mapName, query: {} },
          { queryId: 'open', mapName, query: { where: { open: true } } },
        ],
      });
      return queryResults.map(({ results }: any) => results);
    };
    const row = (key: string, value: unknown) => ({ key, value });
    expect(await poll()).toEqual([[], []]);
    await write([put(mapName, 'k', { open: true })]);
    expect(await poll()).toEqual([[row('k', { open: true })], [row('k', { open: true })]]);
    await write([put(mapName, 'k', { open: false })]);
    expect(await poll()).toEqual([[row('k', { open: false })], []]);
    await write([remove(mapName, 'k')]);
    expect(await poll()).toEqual([[], []]);
  });

  test('a record that is stored but not in memory after a restart is in the answer', async () => {
    await stop();
    await start();
    // HTTP goes first, so that nothing else has read the map since the start.
    const { results } = await sameRows({ mapName: 'acme.stored', query: {} });
    expect(Object.fromEntries(results.map((r: any) => [r.key, r.value]))).toEqual(ROWS);
  });
});
