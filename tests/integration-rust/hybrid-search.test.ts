/**
 * Hybrid search does what its page says (TG-SRCH-002), against the release
 * binary: it works on a map without any index, a search that could never find
 * anything is an error in fixed words, and a live search asks the embedding
 * provider once. The provider is a local HTTP server.
 */

import * as fs from 'fs';
import * as http from 'http';
import * as os from 'os';
import * as path from 'path';
import type { AddressInfo } from 'net';

import { Predicates } from '@topgunbuild/core';
import { TopGunClient, type HybridSearchMethod } from '@topgunbuild/client';

import {
  spawnRustServer,
  createRustTestClient,
  createTestToken,
  createLWWRecord,
  waitUntil,
  MemoryStorageAdapter,
  SpawnedServer,
  TestClient,
} from './helpers';

interface Doc {
  title: string;
  category: string;
}

const TEXT = 'machine learning';
/** A title that holds the text and is not it: the provider is asked for titles too. */
const TITLE = `all about ${TEXT}`;
const DIMENSION = 8;
const ANSWER_WITHIN_MS = 2_000;
const TECH = Predicates.equal('category', 'tech');

const servers: SpawnedServer[] = [];
const providers: http.Server[] = [];
const clients: TopGunClient[] = [];
const raw: TestClient[] = [];
let ids = 0;

afterAll(async () => {
  for (const client of clients) await client.close();
  for (const client of raw) client.close();
  for (const server of servers) await server.cleanup();
  for (const provider of providers) {
    provider.closeAllConnections();
    provider.close();
  }
});

/** Starts a server; `log` gives what it has logged so far. */
async function startServer(env: Record<string, string> = {}) {
  const server = await spawnRustServer({ env });
  servers.push(server);
  let log = '';
  server.process.stdout?.on('data', (chunk) => (log += chunk));
  return { port: server.port, log: () => log };
}

async function connect(port: number): Promise<TopGunClient> {
  const client = new TopGunClient({
    serverUrl: `ws://127.0.0.1:${port}/ws`,
    storage: new MemoryStorageAdapter(),
    auth: { getToken: async () => createTestToken(`hybrid-${++ids}`) },
  });
  clients.push(client);
  await waitUntil(() => client.getConnectionState() === 'CONNECTED', 10_000, 20);
  return client;
}

async function connectRaw(port: number): Promise<TestClient> {
  const client = await createRustTestClient(port, { userId: `hybrid-${++ids}`, roles: ['admin'] });
  raw.push(client);
  await client.waitForMessage('AUTH_ACK', 10_000);
  return client;
}

/** An embedding provider. `mode` says what it answers, `asked` how often for TEXT. */
async function startProvider() {
  const MARKER = 'key sk-INTERNAL of org acme at 10.0.0.7';
  const provider = { mode: 'vectors' as 'vectors' | 'refuses' | 'fails' | 'silent', asked: 0 };
  const server = http.createServer((request, response) => {
    let body = '';
    request.on('data', (chunk) => (body += chunk));
    request.on('end', () => {
      const input = [JSON.parse(body).input].flat() as string[];
      if (input.includes(TEXT)) provider.asked++;
      if (provider.mode === 'silent') return;
      if (provider.mode !== 'vectors') {
        response.statusCode = provider.mode === 'refuses' ? 401 : 500;
        response.end(JSON.stringify({ error: `${MARKER} is invalid` }));
        return;
      }
      response.setHeader('content-type', 'application/json');
      const data = input.map((_, index) => ({ index, embedding: Array(DIMENSION).fill(0.5) }));
      response.end(JSON.stringify({ data }));
    });
  });
  providers.push(server);
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const env = {
    TOPGUN_EMBEDDING_PROVIDER: 'openai',
    TOPGUN_EMBEDDING_BASE_URL: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    TOPGUN_EMBEDDING_MODEL: 'm',
    TOPGUN_EMBEDDING_DIMENSION: String(DIMENSION),
    TOPGUN_EMBEDDING_API_KEY: 'x',
    TOPGUN_VECTOR_MAPS: JSON.stringify({
      docs: { fields: ['title'], dimension: DIMENSION },
      empty: { fields: ['title'], dimension: DIMENSION },
    }),
  };
  return { state: provider, env, MARKER };
}

/**
 * d00 to d59 hold the text, every third is `tech`; x00 to x09 are `tech`
 * without the text.
 */
async function seed(client: TopGunClient, mapName: string) {
  const map = client.getMap<string, Doc>(mapName);
  const keys: string[] = [];
  const put = (key: string, doc: Doc) => {
    map.set(key, doc);
    keys.push(key);
  };
  for (let i = 0; i < 60; i++) {
    const [pad, category] = i % 3 === 0 ? [8, 'tech'] : [1, 'food'];
    put(`d${String(i).padStart(2, '0')}`, {
      title: `${TEXT} ${'pad '.repeat(pad)}${i}`,
      category,
    });
  }
  for (let i = 0; i < 10; i++) put(`x0${i}`, { title: `gardening ${i}`, category: 'tech' });
  for (const key of keys) await client.confirmWrite(mapName, key);
  const tech = keys.filter((key) => key.startsWith('x') || Number(key.slice(1)) % 3 === 0);
  return { map, tech };
}

const keysOf = (rows: { key: string }[]) => rows.map((row) => row.key).sort();

describe('Integration: hybrid search needs no index on the server (Rust Server)', () => {
  test('exact, fullText and both, once and live, on a default server', async () => {
    const { port } = await startServer();
    const client = await connect(port);
    const { map, tech } = await seed(client, 'docs');

    const cases: [HybridSearchMethod[], (keys: string[]) => void][] = [
      [
        ['fullText'],
        (keys) => {
          expect(keys).toHaveLength(10);
          expect(keys.filter((key) => !key.startsWith('d'))).toEqual([]);
        },
      ],
      [['exact'], (keys) => expect(keys).toEqual(tech)],
      [['exact', 'fullText'], (keys) => expect(keys).toEqual(expect.arrayContaining(tech))],
    ];
    const live = cases.map(([methods, holds]) => {
      // The text part alone, because `tech` is a condition of `exact`.
      const options = methods.includes('exact')
        ? { methods, k: 50, predicate: TECH }
        : { methods, k: 10 };
      return { holds, options, handle: client.hybridSearchSubscribe<Doc>('docs', TEXT, options) };
    });
    for (const { holds, options, handle } of live) {
      holds(keysOf(await client.hybridSearch('docs', TEXT, options)));
      await waitUntil(() => handle.getSnapshotMeta().answered, ANSWER_WITHIN_MS, 5);
      expect(handle.getSnapshotMeta().error).toBeNull();
      holds(keysOf(handle.getResults()));
    }

    // The shortest record that holds the text ranks first.
    map.set('new', { title: TEXT, category: 'tech' });
    for (const { handle, options } of live) {
      const row = () => handle.getResults().find(({ key }) => key === 'new');
      await waitUntil(() => row() !== undefined, ANSWER_WITHIN_MS, 5).catch(() => {});
      expect([options.methods, row()?.value]).toEqual([
        options.methods,
        expect.objectContaining({ title: TEXT, category: 'tech' }),
      ]);
    }
  });
});

describe('Integration: a hybrid search that cannot be served says why (Rust Server)', () => {
  const NO_INDEX = 'semantic search needs a vector index on this map';
  const NO_PROVIDER = 'no embedding provider configured for semantic search';
  const PROVIDER_FAILED = 'the embedding provider failed';

  type Kind = 'HYBRID_SEARCH' | 'HYBRID_SEARCH_SUB';
  const kinds: Kind[] = ['HYBRID_SEARCH', 'HYBRID_SEARCH_SUB'];
  const f32 = (...values: number[]) => new Uint8Array(new Float32Array(values).buffer);

  /** Sends one search and gives its answer's payload, if it came in time. */
  async function ask(
    client: TestClient,
    type: Kind,
    payload: object,
    { id = `s-${++ids}`, ms = ANSWER_WITHIN_MS } = {},
  ) {
    const own = type === 'HYBRID_SEARCH' ? { requestId: id } : { subscriptionId: id };
    const from = client.messages.length;
    client.send({ type, payload: { mapName: 'docs', queryText: TEXT, k: 10, ...own, ...payload } });
    const answer = () =>
      client.messages
        .slice(from)
        .find((m) => m.type === 'HYBRID_SEARCH_RESP' && m.payload.requestId === id);
    await waitUntil(() => answer() !== undefined, ms, 5).catch(() => {});
    return answer()?.payload;
  }

  async function put(client: TestClient, mapName: string, key: string, value: unknown) {
    const id = `op-${++ids}`;
    client.send({
      type: 'OP_BATCH',
      payload: { ops: [{ id, mapName, opType: 'PUT', key, record: createLWWRecord(value) }] },
    });
    const acked = () => client.messages.some((m) => m.type === 'OP_ACK' && m.payload.lastId === id);
    await waitUntil(acked, 10_000, 5);
  }

  /** Whether a live search `id` got an update of `key`. */
  const updated = (client: TestClient, id: string, key: string) =>
    client.messages.some(
      (m) =>
        m.type === 'HYBRID_SEARCH_UPDATE' &&
        m.payload.subscriptionId === id &&
        m.payload.key === key,
    );

  test('each cause has its text, and a failed subscribe leaves no live search', async () => {
    const { state, env, MARKER } = await startProvider();
    const server = await startServer(env);
    const client = await connectRaw(server.port);
    await put(client, 'docs', 'first', { title: TITLE });
    await put(client, 'plain', 'first', { title: TITLE });

    const regex = { op: 'regex', attribute: 'title', value: '(' };
    // payload, error, whether only a live search is refused for it
    const cases: [object, string, boolean?][] = [
      [{ methods: ['fullText'], queryText: 'a'.repeat(4_097) }, 'the search text is too long'],
      [
        { methods: ['exact'], predicate: regex },
        'a regular expression of the predicate is invalid, or its patterns are too many or too large',
      ],
      [{ methods: [] }, 'no search method given'],
      [{ methods: ['exact'] }, 'exact search needs a predicate'],
      [{ methods: ['fullText'], k: 201 }, 'a live hybrid search returns at most 200 results', true],
      [{ mapName: 'plain', methods: ['semantic'] }, NO_INDEX],
      [{ mapName: 'plain', methods: ['fullText', 'semantic'] }, NO_INDEX],
      [
        { methods: ['semantic'], queryVector: f32(1, 2) },
        "the query vector does not have the length of this map's vector index",
      ],
      [
        { methods: ['semantic'], queryVector: f32(NaN, 0, 0, 0, 0, 0, 0, 1) },
        'the query vector holds a value that is not a finite number',
      ],
    ];
    const failed: string[] = [];
    for (const [at, [payload, error, onlyLive]] of cases.entries()) {
      const once = await ask(client, 'HYBRID_SEARCH', payload);
      expect([error, once?.error]).toEqual([error, onlyLive ? undefined : error]);
      const id = `live-${at}`;
      failed.push(id);
      const older = await ask(client, 'HYBRID_SEARCH_SUB', { methods: ['fullText'] }, { id });
      expect(older?.results).toHaveLength(1);
      const live = await ask(client, 'HYBRID_SEARCH_SUB', payload, { id });
      expect(live).toMatchObject({ error, results: [] });
    }
    // None of them was a question for the provider.
    expect(state.asked).toBe(0);

    state.mode = 'refuses';
    for (const kind of kinds) {
      const answer = await ask(client, kind, { methods: ['fullText', 'semantic'] });
      expect(answer).toMatchObject({ error: PROVIDER_FAILED, results: [] });
    }
    expect(state.asked).toBe(2);
    const lines = () => server.log().split('\n');
    const logged = () => lines().filter((l) => l.includes('a hybrid search failed'));
    await waitUntil(() => logged().length === 2, 5_000, 10);
    for (const line of logged()) {
      expect(line).toContain('WARN');
      expect(line).toContain(MARKER);
      expect(line).toContain('docs');
      expect(line).not.toContain(TEXT);
    }
    expect(JSON.stringify(client.messages)).not.toContain('sk-INTERNAL');
    state.mode = 'vectors';

    // The connection stays, and only the control is a live search.
    const control = { id: 'control' };
    const answer = await ask(client, 'HYBRID_SEARCH_SUB', { methods: ['fullText'] }, control);
    expect(answer?.results).toHaveLength(1);
    await put(client, 'docs', 'later', { title: TITLE });
    await waitUntil(() => updated(client, 'control', 'later'), ANSWER_WITHIN_MS, 5);
    expect(failed.filter((id) => updated(client, id, 'later'))).toEqual([]);

    // A map with an index and no record has nothing to find, and nothing is wrong.
    for (const kind of kinds) {
      const none = await ask(client, kind, { mapName: 'empty', methods: ['semantic'] });
      expect(none).toMatchObject({ results: [] });
      expect(none.error).toBeUndefined();
    }
  }, 60_000);

  test('a provider that does not answer is named after four seconds', async () => {
    const { state, env } = await startProvider();
    const { port } = await startServer(env);
    const client = await connectRaw(port);
    state.mode = 'silent';
    for (const kind of kinds) {
      const started = Date.now();
      const answer = await ask(client, kind, { methods: ['semantic'] }, { ms: 8_000 });
      expect(answer).toMatchObject({ error: PROVIDER_FAILED, results: [] });
      expect(Date.now() - started).toBeGreaterThan(3_500);
      expect(Date.now() - started).toBeLessThan(5_000);
    }
  }, 30_000);

  test('an index alone does not embed a text', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'hybrid-search-'));
    try {
      const { port } = await startServer({
        TOPGUN_VECTOR_INDEX_PATH: path.join(dir, 'vector_indexes.json'),
        TOPGUN_INDEX_PATH: path.join(dir, 'scalar_indexes.json'),
      });
      const made = await fetch(`http://127.0.0.1:${port}/api/admin/indexes/vector`, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          Authorization: `Bearer ${createTestToken('hybrid-operator', ['admin'])}`,
        },
        body: JSON.stringify({
          mapName: 'docs',
          attribute: 'v',
          indexName: 'docs_v',
          dimension: 2,
          distanceMetric: 'cosine',
        }),
      });
      expect(made.status).toBe(201);
      const client = await connectRaw(port);
      for (const kind of kinds) {
        const answer = await ask(client, kind, { methods: ['semantic'] });
        expect(answer).toMatchObject({ error: NO_PROVIDER, results: [] });
      }
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe('Integration: a live hybrid search embeds its text once (Rust Server)', () => {
  test('ten writes ask the provider nothing, and one that fails costs no row', async () => {
    const { state, env } = await startProvider();
    const { port } = await startServer(env);
    const client = await connect(port);
    const docs = client.getMap<string, Doc>('docs');
    const open = async (methods: HybridSearchMethod[]) => {
      const handle = client.hybridSearchSubscribe<Doc>('docs', TEXT, { methods, k: 50 });
      await waitUntil(() => handle.getSnapshotMeta().answered, ANSWER_WITHIN_MS, 5);
      expect(handle.getSnapshotMeta().error).toBeNull();
      return handle;
    };

    const semantic = await open(['semantic']);
    expect(state.asked).toBe(1);
    const written = Array.from({ length: 10 }, (_, i) => `k${i}`);
    for (const [i, key] of written.entries()) {
      docs.set(key, { title: `gardening ${i}`, category: 'food' });
      // One at a time, so that each write has a pass of its own.
      const entered = () => keysOf(semantic.getResults()).includes(key);
      await waitUntil(entered, 5_000, 5).catch(() => {});
      expect([key, entered()]).toEqual([key, true]);
    }
    expect(keysOf(semantic.getResults())).toEqual(written);
    expect(state.asked).toBe(1);

    const both = await open(['fullText', 'semantic']);
    expect(state.asked).toBe(2);
    state.mode = 'fails';
    docs.set('found', { title: TITLE, category: 'tech' });
    const found = () => both.getResults().find((row) => row.key === 'found');
    await waitUntil(() => found() !== undefined, 5_000, 5).catch(() => {});
    expect(found()?.value).toMatchObject({ title: TITLE });
    expect(both.getSnapshotMeta().error).toBeNull();
    expect(state.asked).toBe(2);
  }, 60_000);
});
