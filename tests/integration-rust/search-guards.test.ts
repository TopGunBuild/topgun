/**
 * One search that cannot be served is answered on its own and ends nothing for
 * other clients, against the server binary.
 *
 * Every search and query of a node goes through one worker, and one task brings
 * the live searches of a map up to date, so after each such request another
 * client still gets its search, its query and its live updates. Each case has a
 * server of its own, because a server that fails one could not serve the next.
 */

import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

// Not the serializer of the core package: it turns the bytes of a vector into a map.
import { pack } from 'msgpackr';

import {
  createLWWRecord,
  createRustTestClient,
  createTestToken,
  spawnRustServer,
  SpawnedServer,
  TestClient,
  waitUntil,
} from './helpers';

const ANSWER_WITHIN_MS = 3_000;
const WRONG_LENGTH = "the query vector does not have the length of this map's vector index";
const NOT_FINITE = 'the query vector holds a value that is not a finite number';

const f32 = (...values: number[]) => new Uint8Array(new Float32Array(values).buffer);

let dir: string;
let server: SpawnedServer;
let a: TestClient;
let b: TestClient;
let ids = 0;

async function connect(): Promise<TestClient> {
  const client = await createRustTestClient(server.port, {
    userId: `guards-${++ids}`,
    roles: ['admin'],
  });
  await client.waitForMessage('AUTH_ACK', 10_000);
  return client;
}

/** The payload of the first frame `match` holds for; `undefined` when none came in time. */
async function frame(client: TestClient, match: (message: any) => boolean): Promise<any> {
  await waitUntil(() => client.messages.some(match), ANSWER_WITHIN_MS, 10).catch(() => {});
  return client.messages.find(match)?.payload;
}

/** Sends one search or query and gives its id and its answer, if it came. */
async function ask(client: TestClient, type: string, payload: object) {
  const id = `r-${++ids}`;
  const key =
    type === 'QUERY_SUB' ? 'queryId' : type.endsWith('_SUB') ? 'subscriptionId' : 'requestId';
  client.ws.send(pack({ type, payload: { [key]: id, ...payload } }));
  const answer = await frame(
    client,
    (m) => m.type.endsWith('_RESP') && (m.payload.requestId ?? m.payload.queryId) === id,
  );
  return { id, answer };
}

async function put(client: TestClient, mapName: string, key: string, value: unknown) {
  const id = `op-${++ids}`;
  client.ws.send(
    pack({
      type: 'OP_BATCH',
      payload: { ops: [{ id, mapName, opType: 'PUT', key, record: createLWWRecord(value) }] },
    }),
  );
  expect(await frame(client, (m) => m.type === 'OP_ACK' && m.payload.lastId === id)).toBeDefined();
}

/** Another client searches, queries and follows a map as if nothing had happened. */
async function expectOthersAreServed() {
  const search = await ask(b, 'SEARCH', { mapName: 'other', query: 'machine' });
  expect(search.answer?.results.map((r: any) => r.key)).toEqual(['first']);
  const query = await ask(b, 'QUERY_SUB', { mapName: 'other', query: {} });
  expect(query.answer?.results.map((r: any) => r.key)).toEqual(['first']);
  const live = await ask(b, 'HYBRID_SEARCH_SUB', {
    mapName: 'made',
    queryText: 'machine',
    methods: ['fullText'],
    k: 10,
  });
  expect(live.answer?.error).toBeUndefined();
  await put(b, 'made', 'later', { title: 'machine' });
  const update = await frame(
    b,
    (m) =>
      m.type === 'HYBRID_SEARCH_UPDATE' &&
      m.payload.subscriptionId === live.id &&
      m.payload.key === 'later',
  );
  expect(update?.changeType).toBe('ENTER');
}

beforeEach(async () => {
  dir = fs.mkdtempSync(path.join(os.tmpdir(), 'search-guards-'));
  server = await spawnRustServer({
    env: {
      TOPGUN_VECTOR_INDEX_PATH: path.join(dir, 'vector_indexes.json'),
      TOPGUN_INDEX_PATH: path.join(dir, 'scalar_indexes.json'),
    },
  });
  [a, b] = [await connect(), await connect()];
  const created = await fetch(`http://127.0.0.1:${server.port}/api/admin/indexes/vector`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      Authorization: `Bearer ${createTestToken('guards-operator', ['admin'])}`,
    },
    body: JSON.stringify({
      mapName: 'made',
      attribute: 'v',
      indexName: 'made_v',
      dimension: 3,
      distanceMetric: 'cosine',
    }),
  });
  expect(created.status).toBe(201);
  await put(b, 'other', 'first', { title: 'machine' });
  await put(a, 'made', 'vector', { v: pack({ type: 'f32', data: f32(1, 0, 0) }) });
});

afterEach(async () => {
  a?.close();
  b?.close();
  await server?.cleanup();
  fs.rmSync(dir, { recursive: true, force: true });
});

describe('Integration: a search that cannot be served ends alone (Rust Server)', () => {
  test.each(['SEARCH', 'SEARCH_SUB'])('%s with a limit of 0 finds nothing', async (type) => {
    const { answer } = await ask(a, type, {
      mapName: 'other',
      query: 'machine',
      options: { limit: 0 },
    });
    expect(answer).toMatchObject({ results: [] });
    expect(answer.error).toBeUndefined();
    await expectOthersAreServed();
  });

  const semantic = (queryVector: Uint8Array) => ({
    mapName: 'made',
    queryText: 'machine',
    methods: ['semantic'],
    k: 5,
    queryVector,
  });

  test.each([
    ['HYBRID_SEARCH', 'another length', f32(1, 0), WRONG_LENGTH],
    ['HYBRID_SEARCH_SUB', 'another length', f32(1, 0), WRONG_LENGTH],
    ['HYBRID_SEARCH', 'a value that is not a number', f32(1, 0, NaN), NOT_FINITE],
    ['HYBRID_SEARCH_SUB', 'a value that is not a number', f32(1, 0, NaN), NOT_FINITE],
  ])('%s with a vector of %s is refused', async (type, _, vector, error) => {
    const fits = await ask(a, 'HYBRID_SEARCH', semantic(f32(1, 0, 0)));
    expect(fits.answer?.results.map((r: any) => r.key)).toEqual(['vector']);

    const { id, answer } = await ask(a, type, semantic(vector));
    expect(answer).toMatchObject({ error, results: [] });
    await expectOthersAreServed();
    expect(a.messages.some((m) => m.payload?.subscriptionId === id)).toBe(false);
  });
});
