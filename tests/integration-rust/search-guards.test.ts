/**
 * One search that cannot be served is answered on its own and ends nothing for
 * other clients, against the server binary.
 *
 * Every search and query of a node goes through one worker, and one task brings
 * the live searches of a map up to date, so after each such request another
 * client still gets its search, its query and its live updates. Each case has a
 * server of its own, because a server that fails one could not serve the next.
 *
 * Also what a search text means, and that the names that are searched and the
 * maps that are watched cost no threads.
 */

import { execFileSync } from 'child_process';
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
const TOO_LONG = 'the search text is too long';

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
  // The server logs a line for each operation. A pipe that nobody reads fills after
  // some 300 of them, and the server then waits for it and answers nobody.
  server.process.stdout?.resume();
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

type Kind = 'SEARCH' | 'SEARCH_SUB' | 'HYBRID_SEARCH' | 'HYBRID_SEARCH_SUB';
const KINDS: Kind[] = ['SEARCH', 'SEARCH_SUB', 'HYBRID_SEARCH', 'HYBRID_SEARCH_SUB'];

/** A search of the map `made`. */
const text = (kind: Kind, query: string, methods = ['fullText']) =>
  kind.startsWith('HYBRID')
    ? { mapName: 'made', queryText: query, methods, k: 10 }
    : { mapName: 'made', query };

/** The update of `key` a live search got. */
const update = (client: TestClient, id: string, key: string) =>
  frame(
    client,
    (m) =>
      m.type.endsWith('SEARCH_UPDATE') && m.payload.subscriptionId === id && m.payload.key === key,
  );

describe('Integration: every search text gets an answer (Rust Server)', () => {
  const texts: [string, string, boolean][] = [
    ['1,000 times NOT', 'NOT '.repeat(1_000) + 'machine', false],
    ['5,000 times NOT', 'NOT '.repeat(5_000) + 'machine', true],
    ['40 open brackets', '('.repeat(40) + 'machine', false],
    ['40 fields', 'field:('.repeat(40) + 'machine' + ')'.repeat(40), false],
  ];
  const cases = KINDS.flatMap((kind) =>
    texts.map(([name, query, refused]) => ({ kind, name, query, refused })),
  );

  test.each(cases)('$kind, $name', async ({ kind, query, refused }) => {
    await put(a, 'made', 'text', { title: 'machine learning' });
    const { id, answer } = await ask(a, kind, text(kind, query));
    expect(answer).toBeDefined();
    expect(answer.error).toBe(refused ? TOO_LONG : undefined);
    expect(answer.results.map((r: any) => r.key)).toEqual(refused ? [] : ['text']);
    // It writes to the map, so each live search of it is evaluated again.
    await expectOthersAreServed();
    if (kind.endsWith('_SUB') && !refused) {
      expect((await update(a, id, 'later'))?.changeType).toBe('ENTER');
    }
    expect(a.messages.some((m) => refused && m.payload?.subscriptionId === id)).toBe(false);
    expect(server.process.exitCode ?? server.process.signalCode).toBeNull();
  });

  test('a text of more than 4,096 bytes is refused, unless it is only embedded', async () => {
    await put(a, 'made', 'text', { title: 'machine learning' });
    const longest = 'machine '.repeat(512);
    // The last one has fewer characters than the longest text, but more bytes.
    const longer = [`${longest}a`, 'é'.repeat(2_049)];
    for (const kind of KINDS) {
      const fits = await ask(a, kind, text(kind, longest));
      expect(fits.answer).toMatchObject({ results: [{ key: 'text' }] });
      expect(fits.answer.error).toBeUndefined();
      for (const query of longer) {
        const { answer } = await ask(a, kind, text(kind, query));
        expect(answer).toMatchObject({ error: TOO_LONG, results: [] });
      }
    }
    for (const kind of KINDS.slice(2)) {
      const { answer } = await ask(a, kind, {
        ...text(kind, longer[0], ['semantic']),
        queryVector: f32(1, 0, 0),
      });
      expect(answer?.results.map((r: any) => r.key)).toEqual(['vector']);
    }
  });

  test('plain syntax keeps its meaning, any other text is its words', async () => {
    const records = { ml: 'machine learning', mz: 'machine zebra', lz: 'learning zebra' };
    for (const [key, title] of Object.entries(records)) await put(a, 'made', key, { title });
    // A text, what it finds, its words when it is searched as words.
    const cases: [string, string[], string[] | null][] = [
      ["machine's", ['ml', 'mz'], ['machine', 's']],
      ['machine "learn', ['ml', 'mz'], ['machine', 'learn']],
      ['title:machine', ['ml', 'mz'], ['title', 'machine']],
      ['machine NOT learning', ['lz', 'ml', 'mz'], ['machine', 'not', 'learning']],
      ['"machine learning"', ['ml'], null],
      ['machine -learning', ['mz'], null],
      ['machine AND zebra', ['mz'], null],
      ['-machine', [], null],
    ];
    for (const type of ['SEARCH', 'SEARCH_SUB']) {
      for (const [query, keys, words] of cases) {
        const { answer } = await ask(a, type, { mapName: 'made', query });
        expect(answer?.error).toBeUndefined();
        expect([query, answer.results.map((r: any) => r.key).sort()]).toEqual([query, keys]);
        for (const row of words ? answer.results : []) {
          expect([query, row.matchedTerms]).toEqual([query, words]);
        }
      }
    }
  });
});

/** The threads and the resident MB of the server. */
function usage(): { threads: number; mb: number } {
  const pid = server.process.pid!;
  if (process.platform === 'linux') {
    const status = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
    const field = (name: string) =>
      Number(new RegExp(`^${name}:\\s+(\\d+)`, 'm').exec(status)?.[1]);
    return { threads: field('Threads'), mb: field('VmRSS') / 1024 };
  }
  // `-M` gives a header and a line for each thread; no command line is read.
  const ps = (...args: string[]) => execFileSync('ps', [...args, '-p', String(pid)]).toString();
  return { threads: ps('-M').trim().split('\n').length - 1, mb: Number(ps('-o', 'rss=')) / 1024 };
}

describe('Integration: an index holds threads only while it is written (Rust Server)', () => {
  test('searched names and watched maps cost no threads', async () => {
    let most = { threads: 0, mb: 0 };
    const measure = () => {
      const now = usage();
      most = { threads: Math.max(most.threads, now.threads), mb: Math.max(most.mb, now.mb) };
    };
    const count = (type: string) => a.messages.filter((m) => m.type === type).length;
    /** Sends `n` frames, a hundred at a time, and waits for `n` more of `type`. */
    const sendAll = async (n: number, make: (i: number) => object, type: string) => {
      for (let sent = 0, had = count(type); sent < n; measure()) {
        for (const end = Math.min(n, sent + 100); sent < end; sent++) a.ws.send(pack(make(sent)));
        await waitUntil(() => count(type) >= had + sent, 10_000, 5).catch(() => {
          const got = count(type) - had;
          throw new Error(`${got} of ${sent} ${type}, ${JSON.stringify(most)}`);
        });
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

    await expectOthersAreServed();
    measure();
    console.log(`at most ${most.threads} threads and ${most.mb.toFixed(0)} MB`);
    expect(most.threads).toBeLessThan(200);
    expect(most.mb).toBeLessThan(200);
  }, 120_000);
});
