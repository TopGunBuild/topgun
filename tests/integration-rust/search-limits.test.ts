/**
 * One search costs a bounded amount and never holds up another one
 * (TG-SRCH-003), against the release binary.
 *
 * What a search text may hold: every text gets its answer in time, plain
 * syntax keeps its meaning, any other text is searched as its words, and a
 * text that is too long is refused. A query vector that does not fit the
 * index is answered with an error, once and live, and a live search that can
 * no longer be evaluated does not end those of other clients. The names that
 * are searched and the maps that are watched cost no threads. Raw frames where
 * the client would not send the text. A server that a case could stop is that
 * case's own.
 */

import { execFileSync } from 'child_process';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

import { serialize, type PredicateNode } from '@topgunbuild/core';
import { TopGunClient } from '@topgunbuild/client';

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

const ANSWER_WITHIN_MS = 2_000;
const DIMENSION = 8;
const TOO_LONG = 'the search text is too long';
const WRONG_LENGTH = "the query vector does not have the length of this map's vector index";
const NOT_FINITE = 'the query vector holds a value that is not a finite number';

const VECTOR_ENV = {
  TOPGUN_EMBEDDING_PROVIDER: 'deterministic',
  TOPGUN_EMBEDDING_DIMENSION: String(DIMENSION),
  TOPGUN_VECTOR_MAPS: JSON.stringify({
    docs: { fields: ['title'], dimension: DIMENSION },
    empty: { fields: ['title'], dimension: DIMENSION },
  }),
};

const servers: SpawnedServer[] = [];
const raw: TestClient[] = [];
const clients: TopGunClient[] = [];
let ids = 0;

/** Starts a server; `log` gives what it has logged so far. */
async function startServer(env: Record<string, string> = {}) {
  const server = await spawnRustServer({ env });
  servers.push(server);
  let log = '';
  server.process.stdout?.on('data', (chunk) => (log += chunk));
  return { port: server.port, process: server.process, log: () => log };
}

async function connect(port: number): Promise<TestClient> {
  const client = await createRustTestClient(port, { userId: `limits-${++ids}`, roles: ['admin'] });
  raw.push(client);
  await client.waitForMessage('AUTH_ACK', 10_000);
  return client;
}

/** The first frame `match` holds for; `undefined` when none came in time. */
async function frame(
  client: TestClient,
  match: (message: any) => boolean,
  ms = ANSWER_WITHIN_MS,
): Promise<any> {
  await waitUntil(() => client.messages.some(match), ms, 5).catch(() => {});
  return client.messages.find(match);
}

type Kind = 'SEARCH' | 'SEARCH_SUB' | 'HYBRID_SEARCH' | 'HYBRID_SEARCH_SUB' | 'VECTOR_SEARCH';

/** Sends one search and gives its id and its answer's payload, if it came. */
async function ask(client: TestClient, type: Kind, payload: object) {
  const id = `s-${++ids}`;
  const own =
    type === 'VECTOR_SEARCH'
      ? { id }
      : type.endsWith('_SUB')
        ? { subscriptionId: id }
        : { requestId: id };
  client.send({ type, payload: { ...own, ...payload } });
  const answer = await frame(
    client,
    (m) => m.type.endsWith('SEARCH_RESP') && (m.payload.requestId ?? m.payload.id) === id,
  );
  return { id, answer: answer?.payload };
}

const text = (type: Kind, mapName: string, query: string) =>
  type.startsWith('HYBRID')
    ? { mapName, queryText: query, methods: ['fullText'], k: 10 }
    : { mapName, query };

async function put(client: TestClient, mapName: string, key: string, value: unknown) {
  const id = `op-${++ids}`;
  client.send({
    type: 'OP_BATCH',
    payload: { ops: [{ id, mapName, opType: 'PUT', key, record: createLWWRecord(value) }] },
  });
  expect(
    await frame(client, (m) => m.type === 'OP_ACK' && m.payload.lastId === id, 10_000),
  ).toBeDefined();
}

/** The update of `key` a live search got. */
const update = (client: TestClient, id: string, key: string) =>
  frame(
    client,
    (m) =>
      m.type.endsWith('SEARCH_UPDATE') && m.payload.subscriptionId === id && m.payload.key === key,
  );

/** The threads and the resident MB of a process. */
function usage(pid: number): { threads: number; mb: number } {
  if (process.platform === 'linux') {
    const status = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
    const field = (name: string) =>
      Number(new RegExp(`^${name}:\\s+(\\d+)`, 'm').exec(status)?.[1]);
    return { threads: field('Threads'), mb: field('VmRSS') / 1024 };
  }
  const ps = (...args: string[]) => execFileSync('ps', [...args, '-p', String(pid)]).toString();
  // `-M` gives a header and a line for each thread.
  return { threads: ps('-M').trim().split('\n').length - 1, mb: Number(ps('-o', 'rss=')) / 1024 };
}

const f32 = (...values: number[]) => new Uint8Array(new Float32Array(values).buffer);

afterAll(async () => {
  for (const client of clients) await client.close();
  for (const client of raw) client.close();
  for (const server of servers) await server.cleanup();
});

describe('Integration: every search text gets an answer (Rust Server)', () => {
  const kinds: Kind[] = ['SEARCH', 'SEARCH_SUB', 'HYBRID_SEARCH', 'HYBRID_SEARCH_SUB'];
  const texts: [string, string, boolean][] = [
    ['1,000 times NOT', 'NOT '.repeat(1_000) + 'machine', false],
    ['5,000 times NOT', 'NOT '.repeat(5_000) + 'machine', true],
    ['40 open brackets', '('.repeat(40) + 'machine', false],
    ['40 fields', 'field:('.repeat(40) + 'machine' + ')'.repeat(40), false],
  ];
  const cases = kinds.flatMap((kind) =>
    texts.map(([name, query, refused]) => ({ kind, name, query, refused })),
  );

  test.each(cases)('$kind, $name', async ({ kind, query, refused }) => {
    const server = await startServer(VECTOR_ENV);
    const [a, b] = [await connect(server.port), await connect(server.port)];
    await put(a, 'docs', 'first', { title: 'machine learning' });
    await put(b, 'other', 'first', { title: 'machine learning' });

    const { id, answer } = await ask(a, kind, text(kind, 'docs', query));
    expect(answer).toBeDefined();
    expect(answer.error).toBe(refused ? TOO_LONG : undefined);
    expect(answer.results.map((r: any) => r.key)).toEqual(refused ? [] : ['first']);

    if (kind.endsWith('_SUB')) {
      const control = await ask(b, 'SEARCH_SUB', { mapName: 'docs', query: 'machine' });
      await put(b, 'docs', 'later', { title: 'machine room' });
      expect(await update(b, control.id, 'later')).toBeDefined();
      if (refused) {
        expect(a.messages.some((m) => m.payload?.subscriptionId === id)).toBe(false);
      } else {
        expect((await update(a, id, 'later'))?.payload.changeType).toBe('ENTER');
      }
    }
    const other = await ask(b, 'SEARCH', { mapName: 'other', query: 'machine' });
    expect(other.answer?.results).toHaveLength(1);
    expect(server.process.exitCode ?? server.process.signalCode).toBeNull();
  });

  test('a text of more than 4,096 bytes is refused, unless it is only embedded', async () => {
    const { port } = await startServer(VECTOR_ENV);
    const client = await connect(port);
    await put(client, 'docs', 'first', { title: 'machine learning' });
    const longest = 'machine '.repeat(512);
    expect(longest).toHaveLength(4_096);
    // The last one has fewer characters than the longest text, but more bytes.
    const longer = [`${longest}a`, 'é'.repeat(2_049)];
    for (const kind of kinds) {
      const fits = await ask(client, kind, text(kind, 'docs', longest));
      expect(fits.answer).toMatchObject({ results: [{ key: 'first' }] });
      expect(fits.answer.error).toBeUndefined();
      for (const query of longer) {
        const { answer } = await ask(client, kind, text(kind, 'docs', query));
        expect(answer).toMatchObject({ error: TOO_LONG, results: [] });
      }
    }
    for (const kind of kinds.slice(2)) {
      const payload = { ...text(kind, 'docs', longer[0]), methods: ['semantic'] };
      const { answer } = await ask(client, kind, payload);
      expect(answer).toBeDefined();
      expect(answer.error).toBeUndefined();
    }
  });

  test('syntax that is documented keeps its meaning, any other text is its words', async () => {
    const { port } = await startServer();
    const client = new TopGunClient({
      serverUrl: `ws://127.0.0.1:${port}/ws`,
      storage: new MemoryStorageAdapter(),
      auth: { getToken: async () => createTestToken('limits-texts') },
    });
    clients.push(client);
    await waitUntil(() => client.getConnectionState() === 'CONNECTED', 10_000, 20);
    const docs = client.getMap<string, { title: string }>('docs');
    const records: Record<string, string> = {
      ml: 'machine learning',
      mz: 'machine zebra',
      lz: 'learning zebra',
      node: 'a node.js server',
      js: 'js node',
      greek: 'ΟΔΟΣ ΑΘΗΝΑ',
      turkish: 'İSTANBUL Belediyesi',
      chinese: '机器学习 入门',
      mail: 'mail the team an e',
    };
    for (const [key, title] of Object.entries(records)) docs.set(key, { title });
    for (const key of Object.keys(records)) await client.confirmWrite('docs', key);

    // text, what it finds, its words when it is searched as words, a later record it finds
    const cases: [string, string[], string[] | null, string | null][] = [
      ["machine's", ['ml', 'mz'], ['machine', 's'], 'machine room'],
      ['machine’s', ['ml', 'mz'], ['machine', 's'], 'machine room'],
      ['machine "learn', ['ml', 'mz'], ['machine', 'learn'], 'learn more'],
      ['machine (', ['ml', 'mz'], ['machine'], 'machine room'],
      ['title:machine', ['ml', 'mz'], ['title', 'machine'], 'machine room'],
      ['http://machine', ['ml', 'mz'], ['http', 'machine'], 'machine room'],
      ['machine NOT learning', ['lz', 'ml', 'mz'], ['machine', 'not', 'learning'], 'not me'],
      ['ΟΔΟΣ (', ['greek'], ['οδοσ'], 'ΟΔΟΣ'],
      ['İSTANBUL (', ['turkish'], ['i̇stanbul'], 'İSTANBUL'],
      ['机器学习 (', ['chinese'], ['机器学习'], '机器学习'],
      ['"machine learning"', ['ml'], null, 'about machine learning'],
      ['machine -learning', ['mz'], null, 'machine room'],
      ['machine AND zebra', ['mz'], null, 'zebra and machine'],
      ['machine OR zebra', ['lz', 'ml', 'mz'], null, 'zebra'],
      ['node.js', ['node'], null, 'node.js'],
      ['-machine', [], null, null],
      ['-e-mail', [], null, null],
      ['"', [], null, null],
    ];
    const live = cases.map(([query]) => client.searchSubscribe<{ title: string }>('docs', query));
    const keysOf = (rows: { key: string }[]) => rows.map((row) => row.key).sort();
    for (const [at, [query, keys, words]] of cases.entries()) {
      const found = await client.search<{ title: string }>('docs', query);
      expect([query, keysOf(found)]).toEqual([query, keys]);
      await waitUntil(() => live[at].getSnapshotMeta().answered, ANSWER_WITHIN_MS, 5);
      expect(live[at].getSnapshotMeta().error).toBeNull();
      expect([query, keysOf(live[at].getResults())]).toEqual([query, keys]);
      if (words) {
        for (const row of [...found, ...live[at].getResults()]) {
          expect([query, row.matchedTerms]).toEqual([query, words]);
        }
      }
    }
    for (const [at, [query, , , later]] of cases.entries()) {
      if (later === null) continue;
      docs.set(`later-${at}`, { title: later });
      const entered = () => live[at].getResults().some((row) => row.key === `later-${at}`);
      await waitUntil(entered, ANSWER_WITHIN_MS, 5).catch(() => {});
      expect([query, entered()]).toEqual([query, true]);
    }
    for (const at of [15, 16, 17]) expect(live[at].getResults()).toEqual([]);
  });
});

describe('Integration: an index holds threads only while it is written (Rust Server)', () => {
  test('searched names and watched maps cost no threads', async () => {
    const server = await startServer();
    const pid = server.process.pid!;
    const [a, b] = [await connect(server.port), await connect(server.port)];
    let most = { threads: 0, mb: 0 };
    const measure = () => {
      const now = usage(pid);
      most = { threads: Math.max(most.threads, now.threads), mb: Math.max(most.mb, now.mb) };
    };
    const count = (type: string) => a.messages.filter((m) => m.type === type).length;
    /** Sends `n` frames, a hundred at a time, and waits for `n` more of `type`. */
    const sendAll = async (n: number, make: (i: number) => object, type: string) => {
      for (let sent = 0, had = count(type); sent < n; measure()) {
        for (const end = Math.min(n, sent + 100); sent < end; sent++) a.send(make(sent));
        await waitUntil(() => count(type) >= had + sent, 10_000, 5);
      }
    };
    const query = 'machine';
    const search = (i: number) => ({
      type: 'SEARCH',
      payload: { requestId: `once-${i}`, mapName: `once-${i}`, query },
    });
    const subscribe = (prefix: string) => (i: number) => ({
      type: 'SEARCH_SUB',
      payload: { subscriptionId: `${prefix}-${i}`, mapName: `${prefix}-${i}`, query },
    });
    const write = (key: string) => (i: number) => ({
      type: 'OP_BATCH',
      payload: {
        ops: [
          {
            id: `${key}-${i}`,
            mapName: `map-${i}`,
            opType: 'PUT',
            key,
            record: createLWWRecord({ title: 'machine room' }),
          },
        ],
      },
    });
    await sendAll(2_000, search, 'SEARCH_RESP');
    await sendAll(2_000, subscribe('live'), 'SEARCH_RESP');
    await sendAll(300, write('first'), 'OP_ACK');
    await sendAll(300, subscribe('map'), 'SEARCH_RESP');
    await sendAll(300, write('second'), 'SEARCH_UPDATE');
    await sendAll(300, write('third'), 'SEARCH_UPDATE');

    const answers = a.messages.filter((m) => m.type === 'SEARCH_RESP').map((m) => m.payload);
    expect(answers.filter((answer) => answer.error)).toEqual([]);
    expect(answers.filter((answer) => answer.results.length === 1)).toHaveLength(300);
    const updates = a.messages
      .filter((m) => m.type === 'SEARCH_UPDATE')
      .map(({ payload }) => `${payload.subscriptionId} ${payload.changeType} ${payload.key}`);
    const wanted = Array.from({ length: 300 }, (_, i) => [
      `map-${i} ENTER second`,
      `map-${i} ENTER third`,
    ]);
    expect(updates.sort()).toEqual(wanted.flat().sort());

    await put(b, 'own', 'first', { title: 'machine learning' });
    const { answer } = await ask(b, 'SEARCH', { mapName: 'own', query });
    expect(answer?.results).toHaveLength(1);
    measure();
    expect(most.threads).toBeLessThan(200);
    expect(most.mb).toBeLessThan(200);
  }, 120_000);
});

describe('Integration: a query vector fits its index or is refused (Rust Server)', () => {
  const semantic = (mapName: string, queryVector: Uint8Array) => ({
    mapName,
    queryText: 'machine',
    methods: ['semantic'],
    k: 5,
    queryVector,
  });

  test.each([
    ['another length', f32(1, 2), WRONG_LENGTH],
    ['no value', f32(), WRONG_LENGTH],
    ['NaN', f32(NaN, 0, 0, 0, 0, 0, 0, 1), NOT_FINITE],
    ['infinity', f32(1, 0, 0, 0, 0, 0, 0, -Infinity), NOT_FINITE],
  ])('%s, once and live, on a map with a record and on an empty one', async (_, vector, error) => {
    const server = await startServer(VECTOR_ENV);
    const [a, b] = [await connect(server.port), await connect(server.port)];
    await put(a, 'docs', 'first', { title: 'machine learning' });
    await put(b, 'other', 'first', { title: 'machine learning' });
    const live = await ask(b, 'HYBRID_SEARCH_SUB', text('HYBRID_SEARCH_SUB', 'other', 'machine'));
    expect(live.answer).toBeDefined();
    // The vector of the record is made after its write is acknowledged.
    const fits = semantic('docs', f32(1, 1, 1, 1, 1, 1, 1, 1));
    await waitUntil(
      async () => (await ask(a, 'HYBRID_SEARCH', fits)).answer?.results.length === 1,
      10_000,
      50,
    );

    for (const mapName of ['docs', 'empty']) {
      for (const kind of ['HYBRID_SEARCH', 'HYBRID_SEARCH_SUB'] as const) {
        const { answer } = await ask(a, kind, semantic(mapName, vector));
        expect(answer).toMatchObject({ error, results: [] });
      }
    }
    const ann = { mapName: 'docs', queryVector: vector, k: 5 };
    const { answer: alone } = await ask(a, 'VECTOR_SEARCH', ann);
    expect(alone?.results).toEqual([]);
    expect(alone.error).toEqual(error === NOT_FINITE ? NOT_FINITE : expect.any(String));
    // Both maps are evaluated again, and the other client's live search goes on.
    await put(a, 'docs', 'second', { title: 'machine learning' });
    await put(a, 'empty', 'second', { title: 'machine learning' });
    for (const key of ['second', 'third']) {
      await put(b, 'other', key, { title: 'machine room' });
      expect((await update(b, live.id, key))?.payload.changeType).toBe('ENTER');
    }
    expect(server.log()).not.toContain('panicked');
  });

  test('a live search outlives an index that is made again with another length', async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'search-limits-'));
    try {
      const server = await startServer({
        TOPGUN_VECTOR_INDEX_PATH: path.join(dir, 'vector_indexes.json'),
        TOPGUN_INDEX_PATH: path.join(dir, 'scalar_indexes.json'),
      });
      const token = createTestToken('limits-operator', ['admin']);
      const admin = async (method: string, route: string, body?: object) =>
        (
          await fetch(`http://127.0.0.1:${server.port}/api/admin/indexes/vector${route}`, {
            method,
            headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${token}` },
            body: body && JSON.stringify(body),
          })
        ).status;
      const index = (dimension: number) => ({
        mapName: 'made',
        attribute: 'v',
        indexName: 'made_v',
        dimension,
        distanceMetric: 'cosine',
      });
      const record = (...values: number[]) => ({
        title: 'machine',
        v: serialize({ type: 'f32', data: f32(...values) }),
      });
      const [a, b] = [await connect(server.port), await connect(server.port)];
      expect(await admin('POST', '', index(2))).toBe(201);
      await put(a, 'made', 'two', record(1, 0));
      await put(b, 'other', 'first', { title: 'machine' });
      const vector = await ask(a, 'HYBRID_SEARCH_SUB', semantic('made', f32(1, 0)));
      expect(vector.answer?.results.map((r: any) => r.key)).toEqual(['two']);
      const live = await ask(b, 'HYBRID_SEARCH_SUB', text('HYBRID_SEARCH_SUB', 'other', 'machine'));

      expect(await admin('DELETE', '/made/made_v')).toBeLessThan(300);
      expect(await admin('POST', '', index(3))).toBe(201);
      for (const key of ['three', 'four', 'five']) {
        await put(a, 'made', key, record(1, 0, 0));
        await put(b, 'other', key, { title: 'machine' });
        expect((await update(b, live.id, key))?.payload.changeType).toBe('ENTER');
      }
      const again = await ask(a, 'HYBRID_SEARCH', semantic('made', f32(1, 0, 0)));
      expect(again.answer?.results.length).toBeGreaterThan(0);
      expect(a.messages.some((m) => m.payload?.changeType === 'LEAVE')).toBe(false);
      expect(server.log()).not.toContain('panicked');
      const lines = server.log().split('\n');
      expect(lines.filter((l) => l.includes('ERROR') && l.includes('made'))).toHaveLength(1);
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test('the largest k gets the records there are', async () => {
    const { port } = await startServer(VECTOR_ENV);
    const client = await connect(port);
    await put(client, 'docs', 'first', { title: 'machine learning' });
    const search = {
      mapName: 'docs',
      queryVector: f32(1, 1, 1, 1, 1, 1, 1, 1),
      k: 4_294_967_295,
    };
    let answer: any;
    await waitUntil(
      async () => {
        ({ answer } = await ask(client, 'VECTOR_SEARCH', search));
        return answer === undefined || answer.results.length > 0;
      },
      10_000,
      50,
    );
    expect(answer?.results.map((r: any) => r.key)).toEqual(['first']);
  });
});

describe('Integration: a costly pattern holds up nobody else (Rust Server)', () => {
  /** Random bits: the text on which `costly` never repeats a state. */
  const bits = (length: number) => {
    let state = 1;
    return Array.from({ length }, () => {
      state = (Math.imul(state, 1_664_525) + 1_013_904_223) >>> 0;
      return state >>> 31;
    }).join('');
  };
  /** About a fifth of a second on a text of 16 KiB, and never found. */
  const costly: PredicateNode = { op: 'regex', attribute: 'title', value: '[01]*1[01]{3000}x' };
  const LONG = bits(16 * 1024);

  async function fill(
    client: TestClient,
    mapName: string,
    count: number,
    record: (i: number) => object,
  ) {
    for (let from = 0; from < count; from += 100) {
      const id = `op-${++ids}`;
      const ops = Array.from({ length: Math.min(100, count - from) }, (_, i) => ({
        id: `${id}-${i}`,
        mapName,
        opType: 'PUT',
        key: `k${from + i}`,
        record: createLWWRecord(record(from + i)),
      }));
      client.send({ type: 'OP_BATCH', payload: { ops } });
      const last = ops[ops.length - 1].id;
      const acked = (m: any) => m.type === 'OP_ACK' && m.payload.lastId === last;
      expect(await frame(client, acked, 10_000)).toBeDefined();
    }
  }

  const query = (queryId: string, mapName: string, predicate: object) => ({
    type: 'QUERY_SUB',
    payload: { queryId, mapName, query: { predicate }, snapshotOnly: true },
  });
  const answerTo = (queryId: string) => (m: any) =>
    m.type === 'QUERY_RESP' && m.payload.queryId === queryId;

  test('32 costly queries leave the queries of others their turn', async () => {
    const { port } = await startServer();
    const other = await connect(port);
    const busy = await Promise.all([1, 2, 3, 4].map(() => connect(port)));
    await fill(busy[0], 'rows', 2_000, (i) => ({ title: `row${i}` }));
    await put(other, 'other', 'first', { title: 'machine' });
    // The largest pattern a predicate may hold; the last sign is the first that fails.
    const largest = { op: 'regex', attribute: 'title', value: '\\w{40}' };
    for (let i = 0; i < 32; i++) busy[i % 4].send(query(`busy-${i}`, 'rows', largest));

    other.send(query('other', 'other', { op: 'eq', attribute: 'title', value: 'machine' }));
    const started = Date.now();
    const ready = await fetch(`http://127.0.0.1:${port}/health/ready`);
    expect(ready.status).toBe(200);
    expect(Date.now() - started).toBeLessThan(1_000);
    const answer = await frame(other, answerTo('other'));
    expect(answer?.payload.results).toHaveLength(1);
    for (let i = 0; i < 32; i++) {
      const busyAnswer = await frame(busy[i % 4], answerTo(`busy-${i}`), 30_000);
      expect(busyAnswer?.payload).toMatchObject({ results: [] });
      expect(busyAnswer.payload.error).toBeUndefined();
    }
  }, 60_000);

  test.each(['HYBRID_SEARCH', 'VECTOR_SEARCH'] as const)(
    'a costly %s ends after five seconds, and the next search is answered',
    async (kind) => {
      const { port } = await startServer(VECTOR_ENV);
      const [a, b] = [await connect(port), await connect(port)];
      await fill(a, 'docs', 100, () => ({ title: LONG }));
      // `empty` has indexes too, so a hybrid search of it finds the record.
      await put(b, 'empty', 'first', { title: 'machine learning' });
      const queryVector = f32(1, 1, 1, 1, 1, 1, 1, 1);
      const ann = { mapName: 'docs', queryVector, k: 100 };
      // The vectors of the records are made after their writes are acknowledged.
      const all = { ...ann, options: { includeValue: false } };
      await waitUntil(
        async () => (await ask(a, 'VECTOR_SEARCH', all)).answer?.results.length === 100,
        20_000,
        50,
      );

      const id = `costly-${++ids}`;
      const payload =
        kind === 'VECTOR_SEARCH'
          ? { id, ...ann, options: { filter: costly } }
          : { requestId: id, ...text(kind, 'docs', ''), methods: ['exact'], predicate: costly };
      const started = Date.now();
      a.send({ type: kind, payload });
      await new Promise((resolve) => setTimeout(resolve, 100));
      // One that waits for the same worker: a vector search shares its map's, every
      // hybrid search that of the node.
      b.send({
        type: kind,
        payload:
          kind === 'VECTOR_SEARCH'
            ? { id: 'after', ...all, k: 1 }
            : { requestId: 'after', ...text(kind, 'empty', 'machine') },
      });
      const after = (m: any) => (m.payload?.requestId ?? m.payload?.id) === 'after';
      expect((await frame(b, after, 30_000))?.payload).toMatchObject({ results: [{}] });
      // The five seconds, and room for the one record that is being matched.
      expect(Date.now() - started).toBeGreaterThan(4_000);
      expect(Date.now() - started).toBeLessThan(8_000);
    },
    60_000,
  );

  test('a live search out of time says so, until it is up to date again', async () => {
    const { port } = await startServer(VECTOR_ENV);
    const client = new TopGunClient({
      serverUrl: `ws://127.0.0.1:${port}/ws`,
      storage: new MemoryStorageAdapter(),
      auth: { getToken: async () => createTestToken('limits-live') },
    });
    clients.push(client);
    const docs = client.getMap<string, { title: string }>('docs');
    docs.set('first', { title: `${'0'.repeat(10)}1${'0'.repeat(3_000)}x` });
    await client.confirmWrite('docs', 'first');
    const live = client.hybridSearchSubscribe<{ title: string }>('docs', '', {
      methods: ['exact'],
      k: 100,
      predicate: costly,
    });
    await waitUntil(() => live.getSnapshotMeta().answered, 10_000, 5);
    expect(live.getSnapshotMeta().error).toBeNull();
    expect(live.getResults().map((row) => row.key)).toEqual(['first']);

    for (let i = 0; i < 20; i++) docs.set(`long-${i}`, { title: LONG });
    await waitUntil(() => live.getSnapshotMeta().error !== null, 20_000, 5);
    expect(live.getSnapshotMeta().error?.message).toBe(
      'the live search could not be brought up to date',
    );
    expect(live.getResults().map((row) => row.key)).toEqual(['first']);

    // No row changes, and the error ends all the same.
    for (let i = 0; i < 20; i++) docs.remove(`long-${i}`);
    await waitUntil(() => live.getSnapshotMeta().error === null, 30_000, 5);
    expect(live.getResults().map((row) => row.key)).toEqual(['first']);
    live.dispose();
  }, 90_000);
});
