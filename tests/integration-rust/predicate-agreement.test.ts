/**
 * Integration: a filter means the same on the client and on the server (TG-PRED-001),
 * against the release binary. Every vector of `predicate_vectors.json` is asked three
 * times: as the first answer of a query, as a live update after a write, and of a client
 * that holds the row and has no server. And a query the server cannot read is answered.
 *
 * Runs the binary named by RUST_SERVER_BINARY. Waits poll with a ceiling.
 */

import { readFileSync } from 'fs';
import { join } from 'path';

import { deserialize, Predicates, serialize } from '@topgunbuild/core';
import type { PredicateNode } from '@topgunbuild/core';
import { QueryError, SyncState, TopGunClient } from '@topgunbuild/client';
import type { QueryFilter } from '@topgunbuild/client';

import {
  createLWWRecord,
  createRustTestClient,
  createTestToken,
  MemoryStorageAdapter,
  spawnRustServer,
  SpawnedServer,
  TestClient,
  waitForSync,
  waitUntil,
} from './helpers';

interface VectorCase {
  name: string;
  recordHex: string;
  filterHex: string;
}

const { cases, differences } = JSON.parse(
  readFileSync(
    join(__dirname, '../../packages/core-rust/tests/fixtures/predicate_vectors.json'),
    'utf8',
  ),
) as {
  cases: (VectorCase & { expect: boolean })[];
  differences: (VectorCase & { client: boolean | 'throws'; server: boolean | 'refused' })[];
};

type Answer = boolean | 'refused' | 'silent';
type Filter = { where?: Record<string, unknown>; predicate?: PredicateNode };

const ANSWER_MS = 10_000;
const all: VectorCase[] = [...cases, ...differences];
const fromHex = <T>(hex: string) => deserialize<T>(Buffer.from(hex, 'hex'));
const filters = all.map((c) => fromHex<Filter>(c.filterHex));

describe('Integration: a filter means the same on the client and the server', () => {
  let server: SpawnedServer;
  let writer: TestClient;
  let reader: TestClient;
  const raw: TestClient[] = [];
  const opened: TopGunClient[] = [];
  let sent = 0;
  let rowsWritten = false;

  beforeAll(async () => {
    server = await spawnRustServer();
    [writer, reader] = [await connectRaw('writer'), await connectRaw('reader')];
  });

  afterAll(async () => {
    for (const client of raw) client.close();
    await Promise.all(opened.map((client) => client.close()));
    await server.cleanup();
  });

  async function connectRaw(nodeId: string): Promise<TestClient> {
    const client = await createRustTestClient(server.port, { nodeId, roles: ['ADMIN'] });
    raw.push(client);
    await client.waitForMessage('AUTH_ACK');
    return client;
  }

  async function connect(): Promise<TopGunClient> {
    const client = new TopGunClient({
      serverUrl: `ws://localhost:${server.port}/ws`,
      storage: new MemoryStorageAdapter(),
      auth: { getToken: async () => createTestToken('admin-1', ['admin']) },
    });
    opened.push(client);
    await client.start();
    await waitUntil(() => client.getConnectionState() === SyncState.CONNECTED, ANSWER_MS, 10);
    return client;
  }

  /** Writes the rows and returns once the server has acknowledged the last one. */
  async function put(rows: { mapName: string; key: string; value: unknown }[]): Promise<void> {
    const ops = rows.map((row) => ({
      id: String(++sent),
      opType: 'PUT',
      mapName: row.mapName,
      key: row.key,
      record: createLWWRecord(row.value, 'writer'),
    }));
    writer.messages.length = 0;
    writer.send({ type: 'OP_BATCH', payload: { ops } });
    await writer.waitForMessage('OP_ACK', ANSWER_MS);
  }

  /** The answer to each query id: whether it had a row, `refused`, or `silent`. */
  async function answers(ids: string[]): Promise<Answer[]> {
    const byId = () =>
      new Map(
        reader.messages
          .filter((m) => m.type === 'QUERY_RESP')
          .map((m) => [m.payload.queryId as string, m.payload]),
      );
    // The assertion after it names the queries that got no answer.
    await waitUntil(() => ids.every((id) => byId().has(id)), 5_000, 20).catch(() => undefined);
    const got = byId();
    return ids.map((id) => {
      const payload = got.get(id);
      if (!payload) return 'silent';
      return payload.code ? 'refused' : payload.results.length === 1;
    });
  }

  const named = (given: Answer[]) => all.map((c, i) => [c.name, given[i]]);
  const expected = [...cases.map((c) => c.expect), ...differences.map((c) => c.server)];

  test('as the first answer of a query', async () => {
    await put(all.map((c, i) => ({ mapName: `snap-${i}`, key: 'k', value: fromHex(c.recordHex) })));
    const ids = filters.map((query, i) => {
      const queryId = `s${i}`;
      reader.send({ type: 'QUERY_SUB', payload: { queryId, mapName: `snap-${i}`, query } });
      return queryId;
    });
    expect(named(await answers(ids))).toEqual(named(expected));
  });

  test('as a live update after a write', async () => {
    const ids: string[] = [];
    for (const [i, query] of filters.entries()) {
      const mapName = `live-${i}`;
      for (const [queryId, q] of [
        [`l${i}`, query],
        // Sees every write, so its update says that the other one is not coming.
        [`every${i}`, {}],
      ] as const) {
        ids.push(queryId);
        reader.send({ type: 'QUERY_SUB', payload: { queryId, mapName, query: q } });
      }
    }
    const first = await answers(ids);
    await put(all.map((c, i) => ({ mapName: `live-${i}`, key: 'k', value: fromHex(c.recordHex) })));
    const updated = (queryId: string) =>
      reader.messages.some((m) => m.type === 'QUERY_UPDATE' && m.payload.queryId === queryId);
    await waitUntil(() => all.every((_, i) => updated(`every${i}`)), ANSWER_MS, 20);
    await waitForSync(300);
    const live = all.map((_, i) => (first[2 * i] === false ? updated(`l${i}`) : first[2 * i]));
    expect(named(live)).toEqual(named(expected));
  });

  test('of a client that holds the row and has no server', async () => {
    const client = new TopGunClient({ storage: new MemoryStorageAdapter() });
    opened.push(client);
    await client.start();
    for (const [i, c] of all.entries()) {
      client.getMap<string, unknown>(`device-${i}`).set('k', fromHex(c.recordHex));
    }
    await waitForSync(100);
    const device = await Promise.all(
      filters.map(async (query, i): Promise<Answer> => {
        const failure = await client
          .queryOnce(`device-${i}`, query, { allowLocal: true, timeoutMs: 1_000 })
          .catch((error) => error);
        // Without a server the rows come inside the error that says so.
        return failure.localData.length === 1;
      }),
    );
    expect(named(device)).toEqual(
      // A query whose evaluation throws has no rows.
      named([...cases.map((c) => c.expect), ...differences.map((c) => c.client === true)]),
    );
  });

  // A row that is written again and still matches stays where it is.
  test.each<[string, Filter]>([
    ['a nested `where`', { where: { 'address.city': 'Kyiv' } }],
    ['`_key`', { predicate: Predicates.equal('_key', 'k') }],
    ['`_key` in `where`', { where: { _key: 'k' } }],
    [
      '`where` with a predicate',
      { where: { 'address.city': 'Kyiv' }, predicate: Predicates.greaterThan('n', 0) },
    ],
  ])('a listed row of %s that still matches is updated', async (name, query) => {
    const mapName = `again-${name.replace(/\W+/g, '-')}`;
    const value = { address: { city: 'Kyiv' }, n: 1 };
    await put([{ mapName, key: 'k', value }]);
    reader.send({ type: 'QUERY_SUB', payload: { queryId: mapName, mapName, query } });
    expect(await answers([mapName])).toEqual([true]);

    const updates = () =>
      reader.messages
        .filter((m) => m.type === 'QUERY_UPDATE' && m.payload.queryId === mapName)
        .map((m) => m.payload.changeType);
    await put([{ mapName, key: 'k', value: { ...value, n: 2 } }]);
    await waitUntil(() => updates().length > 0, ANSWER_MS, 10);
    expect(updates()).toEqual(['UPDATE']);
  });

  // Mixed types, missing fields and values that are no objects, in more than one tie.
  const ROWS: Record<string, unknown> = {
    a: { v: 10, w: 1 },
    b: { v: 9, w: 1 },
    c: { v: '10', w: 1 },
    d: { v: 'z' },
    e: { v: true },
    f: { v: false, w: 2 },
    g: { v: null },
    h: {},
    i: { v: [1] },
    j: { v: 9, w: 0 },
    k: { v: '\u{1F600}' },
    l: { v: '\uFF01' },
    m: 0,
    n: '',
    o: false,
    p: { v: { x: 1 }, w: 3 },
    B: { v: 9, w: 1 },
  };

  test.each<QueryFilter>([
    { sort: { v: 'asc' } },
    { sort: { v: 'desc' } },
    { sort: { v: 'asc' }, limit: 5 },
    { sort: { v: 'desc' }, limit: 8 },
    { sort: { v: 'asc', w: 'desc' }, limit: 6 },
    { sort: { w: 'asc', _key: 'desc' }, limit: 9 },
    { sort: { _key: 'desc' }, limit: 3 },
    { limit: 4 },
    { limit: 0 },
    { sort: { v: 'asc' }, limit: 4, where: { w: 1 } },
  ])('without a server, the rows and the order of the server: %j', async (filter) => {
    if (!rowsWritten) {
      await put(Object.entries(ROWS).map(([key, value]) => ({ mapName: 'order', key, value })));
      rowsWritten = true;
    }
    const online = await (await connect()).queryOnce('order', filter);

    const client = new TopGunClient({ storage: new MemoryStorageAdapter() });
    opened.push(client);
    await client.start();
    // In an order of its own, so that the order of the writes is not the answer.
    for (const key of Object.keys(ROWS).reverse()) {
      client.getMap<string, unknown>('order').set(key, ROWS[key]);
    }
    await waitForSync(50);
    const failure = await client
      .queryOnce('order', filter, { allowLocal: true, timeoutMs: 500 })
      .catch((error) => error);
    const keysOf = (rows: { _key: string }[]) => rows.map((row) => row._key);
    expect(keysOf(failure.localData)).toEqual(keysOf(online));

    const hybrid: string[][] = [];
    const stop = client.hybridQuery('order', filter).subscribe((rows) => hybrid.push(keysOf(rows)));
    await waitUntil(() => hybrid.length > 0, ANSWER_MS, 5);
    stop();
    // Without a sort the hybrid query keeps the order it was given, and that is the server's.
    expect(hybrid.at(-1)).toEqual(keysOf(online));
  });

  test('over HTTP `/sync` `_key` is a field of the record', async () => {
    const mapName = 'http-key';
    await put([
      { mapName, key: 'k', value: { n: 1, _key: 'own', a: { b: 1 } } },
      { mapName, key: 'own', value: { n: 2, a: { b: 2 } } },
    ]);
    const found = async (filter: Record<string, unknown>) => {
      const response = await fetch(`http://localhost:${server.port}/sync`, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/msgpack',
          Authorization: `Bearer ${createTestToken('admin-1', ['ADMIN'])}`,
        },
        body: Buffer.from(
          serialize({
            clientId: 'http-reader',
            clientHlc: { millis: Date.now(), counter: 0, nodeId: 'http-reader' },
            queries: [{ queryId: 'q', mapName, filter }],
          }),
        ),
      });
      const answer = deserialize<{ queryResults: { results: { n: number }[] }[] }>(
        new Uint8Array(await response.arrayBuffer()),
      );
      return answer.queryResults[0].results.map((row) => row.n);
    };
    expect(await found({ _key: 'own' })).toEqual([1]);
    expect(await found({ _key: 'k' })).toEqual([]);
    expect(await found({ 'a.b': 2 })).toEqual([2]);
  });

  test('contains, startsWith and endsWith, as an app writes them', async () => {
    await put([
      { mapName: 'texts', key: 'literal', value: { name: 'xa*y', tags: ['a*', 'b'] } },
      { mapName: 'texts', key: 'other', value: { name: 'aaa', tags: ['aa'] } },
    ]);
    const client = await connect();
    for (const [predicate, keys] of [
      [Predicates.contains('name', 'a*'), ['literal']],
      [Predicates.contains('tags', 'a*'), ['literal']],
      [Predicates.contains('name', 'A'), []],
      [Predicates.contains('name', undefined), []],
      [Predicates.startsWith('name', 'aa'), ['other']],
      [Predicates.endsWith('name', '*y'), ['literal']],
    ] as const) {
      const rows = await client.queryOnce('texts', { predicate });
      expect(rows.map((row) => row._key)).toEqual(keys);
    }
  });

  test.each([undefined, null])('`where` with %s selects no row, at first and live', async (o) => {
    const mapName = `where-${o}`;
    const rows = [
      { mapName, key: 'text', value: { o: 'bob', n: 1 } },
      { mapName, key: 'null', value: { o: null, n: 1 } },
      { mapName, key: 'none', value: { n: 1 } },
    ];
    await put(rows);
    const client = await connect();
    const everyRow = client.query<{ n: number }>(mapName, {});
    const live = [{ o }, { o, n: 1 }].map((where) => client.query(mapName, { where }));
    for (const handle of [everyRow, ...live]) handle.subscribe(() => undefined);
    await Promise.all([everyRow, ...live].map((handle) => handle.whenSettled()));
    expect(live.map((handle) => handle.getSnapshot())).toEqual([[], []]);
    for (const where of [{ o }, { o, n: 1 }]) {
      expect(await client.queryOnce(mapName, { where })).toEqual([]);
    }

    // What a query shows live is decided by another function than its first answer.
    await waitForSync(5);
    const shown: number[] = [];
    for (const handle of live) handle.subscribe((list) => shown.push(list.length));
    await put(rows.map((row) => ({ ...row, value: { ...row.value, again: true } })));
    await waitUntil(() => everyRow.getSnapshot().every((row) => 'again' in row), ANSWER_MS, 10);
    await waitForSync(200);
    expect(everyRow.getSnapshot()).toHaveLength(3);
    expect(live.map((handle) => handle.getSnapshot())).toEqual([[], []]);
    expect(shown.filter((length) => length > 0)).toEqual([]);
  });

  test.each<[string, PredicateNode, string]>([
    [
      'an operator it does not know',
      Predicates.match('name', 'x'),
      'QUERY_FAILED: the query could not be read by this server',
    ],
    [
      'a pattern it cannot compile',
      Predicates.regex('name', 'a(?=b)'),
      'QUERY_FAILED: a regular expression of the query does not compile on this server',
    ],
  ])('a query with %s is answered with an error', async (_name, predicate, message) => {
    const client = await connect();
    const startedAt = Date.now();
    const failure = { name: 'QueryError', code: 'QUERY_FAILED', message };
    await expect(client.queryOnce('refused', { predicate })).rejects.toMatchObject(failure);

    const live = client.query('refused', { predicate });
    const errors: (QueryError | null)[] = [];
    live.onError((error) => errors.push(error));
    live.subscribe(() => undefined);
    await waitUntil(() => errors.some(Boolean), ANSWER_MS, 10);
    // Neither ran into a timeout, the earliest of which is 5 s.
    expect(Date.now() - startedAt).toBeLessThan(4_000);
    expect(live.getError()).toMatchObject(failure);
  });
});
