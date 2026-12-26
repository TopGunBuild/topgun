/**
 * Search results hold their record, and every search is answered (TG-SRCH-001).
 *
 * Real TopGunClients against the release binary: `search`, the first answer of
 * `searchSubscribe` and its live updates give the record a query gives; a
 * search hands out no record `queryOnce` refuses the same caller; a search
 * that is refused or cannot be read is answered at once; and a live search
 * that is left in the turn it was opened in is not served any longer
 * (TG-LIVE-006). And the advice of the guide on search holds: a search with a
 * limit and a filter over the records of its results.
 */

import * as jwt from 'jsonwebtoken';
import { TopGunClient } from '@topgunbuild/client';

import {
  spawnRustServer,
  createRustTestClient,
  createTestToken,
  createLWWRecord,
  waitUntil,
  MemoryStorageAdapter,
  SpawnedServer,
} from './helpers';

const ANSWER_WITHIN_MS = 2_000;
const TENANT_CLAIM = 'org_id';

type Row = { key: string; value: any; score: number };
type Frame = { type: string; payload?: any };

const clients: TopGunClient[] = [];
const servers: SpawnedServer[] = [];

async function startServer(env: Record<string, string> = {}): Promise<number> {
  const server = await spawnRustServer({ env });
  servers.push(server);
  return server.port;
}

/** A connected client that authenticates with `token`. */
async function connect(port: number, token: string): Promise<TopGunClient> {
  const client = new TopGunClient({
    serverUrl: `ws://127.0.0.1:${port}/ws`,
    storage: new MemoryStorageAdapter(),
    auth: { getToken: async () => token },
  });
  clients.push(client);
  await waitUntil(() => client.getConnectionState() === 'CONNECTED', 10_000, 20);
  return client;
}

/** The frames `client` receives from now on. */
function framesOf(client: TopGunClient): Frame[] {
  const frames: Frame[] = [];
  (client as any).syncEngine.on('message', (frame: Frame) => frames.push(frame));
  return frames;
}

/** The rows of a live search as they stand, by key. */
function liveRows(handle: { subscribe(cb: (rows: Row[]) => void): () => void }): Map<string, any> {
  const rows = new Map<string, any>();
  handle.subscribe((results) => {
    rows.clear();
    for (const row of results) rows.set(row.key, row.value);
  });
  return rows;
}

/** What `promise` ends as within the answer time: its value or its error's text. */
async function outcome<T>(promise: Promise<T>): Promise<{ value?: T; error?: string }> {
  let timer: NodeJS.Timeout | undefined;
  const late = new Promise<{ error: string }>((resolve) => {
    timer = setTimeout(() => resolve({ error: 'NO ANSWER' }), ANSWER_WITHIN_MS);
  });
  const settled = promise.then(
    (value) => ({ value }),
    (error: Error) => ({ error: error.message }),
  );
  const result = await Promise.race([settled, late]);
  clearTimeout(timer);
  return result;
}

const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));

afterAll(async () => {
  for (const client of clients) await client.close();
  for (const server of servers) await server.cleanup();
});

describe('Integration: search results hold their record (Rust Server)', () => {
  let port: number;
  let a: TopGunClient;
  let b: TopGunClient;

  beforeAll(async () => {
    port = await startServer();
    a = await connect(port, createTestToken('search-values-a'));
    b = await connect(port, createTestToken('search-values-b'));
  });

  test('search, the first live answer and an ENTER each give what the writer reads', async () => {
    const values: Record<string, unknown> = {
      record: {
        title: 'needle one',
        n: 1.5,
        nested: { a: { b: [1, 'two', null] } },
        nothing: null,
        at: new Date(1_700_000_000_000),
        bytes: new Uint8Array([1, 2, 255]),
      },
      text: 'needle as a bare text',
      list: ['needle', 'in a list'],
    };
    const docs = a.getMap<string, any>('sv-docs');
    for (const [key, value] of Object.entries(values)) docs.set(key, value);
    for (const key of Object.keys(values)) await a.confirmWrite('sv-docs', key);
    const expected = new Map(Object.keys(values).map((key) => [key, docs.get(key)]));
    const tags = a.getORMap<string, string>('sv-tags');
    tags.add('t1', 'needle tag');

    await waitUntil(
      async () => (await b.search('sv-tags', 'needle')).length === 1,
      ANSWER_WITHIN_MS,
      50,
    );
    const found = (await b.search<any>('sv-docs', 'needle')) as Row[];
    expect(new Map(found.map((row) => [row.key, row.value]))).toEqual(expected);
    expect(((await b.search<any>('sv-tags', 'needle')) as Row[]).map((r) => r.value)).toEqual([
      null,
    ]);

    const live = liveRows(b.searchSubscribe<any>('sv-docs', 'needle') as any);
    await waitUntil(() => live.size === 3, ANSWER_WITHIN_MS, 10);
    expect(live).toEqual(expected);
    const liveTags = liveRows(b.searchSubscribe<any>('sv-tags', 'needle') as any);
    await waitUntil(() => liveTags.size === 1, ANSWER_WITHIN_MS, 10);
    expect([...liveTags.values()]).toEqual([null]);

    for (const [key, value] of Object.entries(values)) docs.set(`${key}-later`, value);
    tags.add('t2', 'needle tag, later');
    await waitUntil(() => live.size === 6 && liveTags.size === 2, ANSWER_WITHIN_MS, 10);
    for (const [key, value] of expected) {
      expect(live.get(`${key}-later`)).toEqual(value);
    }
    expect([...liveTags.values()]).toEqual([null, null]);
  });

  test('a live search follows every write of a record it holds', async () => {
    const docs = a.getMap<string, any>('sv-live');
    docs.set('kept', { title: 'needle kept', n: 0 });
    docs.set('moved', { title: 'needle moved', n: 0 });
    await a.confirmWrite('sv-live', 'moved');
    const live = liveRows(b.searchSubscribe<any>('sv-live', 'needle') as any);
    await waitUntil(() => live.size === 2, ANSWER_WITHIN_MS, 10);

    // Three times, because the first rewrite also changes the score.
    for (const n of [1, 2, 3]) {
      docs.set('kept', { title: 'needle kept', n });
      await waitUntil(() => live.get('kept')?.n === n, ANSWER_WITHIN_MS, 10).catch(() => {});
      expect(live.get('kept')).toEqual({ title: 'needle kept', n });
    }
    docs.set('moved', { title: 'no longer a hit', n: 1 });
    await waitUntil(() => !live.has('moved'), ANSWER_WITHIN_MS, 10);
    docs.remove('kept');
    await waitUntil(() => live.size === 0, ANSWER_WITHIN_MS, 10);
  });

  test('limit: 0 is empty, and what cannot be read is refused at once', async () => {
    const docs = a.getMap<string, any>('sv-limits');
    docs.set('k', { title: 'needle' });
    await a.confirmWrite('sv-limits', 'k');

    expect(await outcome(b.search('sv-limits', 'needle', { limit: 0 }))).toEqual({ value: [] });
    const frames = framesOf(b);
    const live = liveRows(b.searchSubscribe<any>('sv-limits', 'needle', { limit: 0 }) as any);
    await waitUntil(
      () => frames.some((f) => f.type === 'SEARCH_RESP' && f.payload.results.length === 0),
      ANSWER_WITHIN_MS,
      10,
    );
    expect(live.size).toBe(0);
    docs.set('later', { title: 'needle later' });
    await waitUntil(() => live.has('later'), ANSWER_WITHIN_MS, 10);

    const unreadable = { error: 'the search could not be read by this server' };
    expect(await outcome(b.search('sv-limits', 'needle', { limit: 1.5 }))).toEqual(unreadable);
    expect(
      await outcome(
        b.hybridSearch('sv-limits', 'needle', {
          methods: ['exact'],
          predicate: { op: 'no-such-operator', attribute: 'title', value: 'x' },
        } as any),
      ),
    ).toEqual(unreadable);
    expect(frames.some((f) => f.type === 'ERROR')).toBe(false);
    expect(b.getConnectionState()).toBe('CONNECTED');
    expect((await outcome(b.search('sv-limits', 'needle'))).value).toHaveLength(2);
  });

  test('a limit above 10,000 is 10,000', async () => {
    const writer = await createRustTestClient(port, { userId: 'search-values-bulk' });
    try {
      await writer.waitForMessage('AUTH_ACK', 10_000);
      for (let at = 0; at < 12_000; at += 500) {
        writer.messages.length = 0;
        writer.send({
          type: 'OP_BATCH',
          payload: {
            ops: Array.from({ length: 500 }, (_, i) => ({
              id: `bulk-${at + i}`,
              mapName: 'sv-big',
              opType: 'PUT',
              key: `r${at + i}`,
              record: createLWWRecord({ body: 'needle' }),
            })),
          },
        });
        expect((await writer.waitForMessage('OP_ACK', 10_000)).type).toBe('OP_ACK');
      }
    } finally {
      writer.close();
    }
    const found = (await b.search<any>('sv-big', 'needle', { limit: 20_000 })) as Row[];
    expect(found).toHaveLength(10_000);
    expect(found.every((row) => row.value?.body === 'needle')).toBe(true);
  });

  test.each([
    ['searchSubscribe', 'SEARCH_UPDATE'],
    ['hybridSearchSubscribe', 'HYBRID_SEARCH_UPDATE'],
  ] as const)('%s left in the turn it was opened in is not served', async (method, update) => {
    const map = `sv-${method}`;
    const c = await connect(port, createTestToken(`left-${method}`));
    const frames = framesOf(c);
    // Three bursts: how many of one overtake each other is a race.
    for (let burst = 0; burst < 3; burst++) {
      for (let i = 0; i < 60; i++) (c as any)[method](map, 'needle').dispose();
      await sleep(100);
    }
    // Opened last, so its update is sent beside those of any that stayed.
    const kept = liveRows((c as any)[method](map, 'needle'));
    await sleep(500);
    a.getMap<string, any>(map).set('k', { title: 'needle' });
    await waitUntil(() => kept.has('k'), ANSWER_WITHIN_MS, 10);
    await sleep(500);
    const served = new Set(
      frames.filter((f) => f.type === update).map((f) => f.payload.subscriptionId),
    );
    expect(served.size).toBe(1);
  });
});

describe('Integration: a search hands out only what a query does (Rust Server)', () => {
  const MAP = 'sv-policy';
  const adminHeaders = {
    Authorization: `Bearer ${createTestToken('sv-admin', ['admin'])}`,
    'Content-Type': 'application/json',
  };

  /** Both ways to read `map` as `client`, each its records by key or its error. */
  async function readBoth(client: TopGunClient, map: string) {
    const query = await outcome(client.queryOnce<any>(map, {}));
    const search = await outcome(client.search<any>(map, 'needle', { limit: 100 }));
    const rows = new Map(
      ((query.value ?? []) as any[]).map(({ _key, ...record }) => [_key as string, record]),
    );
    return { query, search, rows };
  }

  /** Every hit is a row of the query, with the same content; both or neither are refused. */
  async function expectNoMoreThanAQuery(client: TopGunClient, map: string): Promise<number> {
    const { query, search, rows } = await readBoth(client, map);
    expect(search.error).toBe(query.error && 'the search could not be served: forbidden');
    const hits = (search.value ?? []) as Row[];
    for (const hit of hits) expect(hit.value).toEqual(rows.get(hit.key));
    return hits.length;
  }

  test('under each policy, with an expired record in neither', async () => {
    const port = await startServer({
      TOPGUN_ADMIN_SUBJECTS: 'sv-admin',
      // The sweep never runs, so the expired record stays in the index.
      TOPGUN_EXPIRY_SWEEP_INTERVAL_MS: '86400000',
    });
    const writer = await connect(port, createTestToken('sv-writer'));
    const reader = await connect(port, createTestToken('sv-reader'));
    const docs = writer.getMap<string, any>(MAP);
    docs.set('open', { title: 'needle open', secret: false });
    docs.set('hidden', { title: 'needle hidden', secret: true });
    docs.set('other', { title: 'no hit', secret: false });
    docs.set('short', { title: 'needle short', secret: false }, 700);
    await writer.confirmWrite(MAP, 'short');
    const before = await readBoth(reader, MAP);
    expect((before.search.value as Row[]).map((r) => r.key).sort()).toEqual([
      'hidden',
      'open',
      'short',
    ]);
    await sleep(1_200);

    expect(await expectNoMoreThanAQuery(reader, MAP)).toBe(2);
    const { rows } = await readBoth(reader, MAP);
    expect([...rows.keys()].sort()).toEqual(['hidden', 'open', 'other']);

    const url = `http://127.0.0.1:${port}/api/admin/policies`;
    const allow = { mapPattern: MAP, action: 'read', effect: 'allow' };
    const deny = { ...allow, effect: 'deny' };
    const served: Record<string, number> = {};
    for (const [name, policies] of Object.entries({
      'allow, deny if secret': [allow, { ...deny, conditionExpr: 'data.secret == true' }],
      'allow if not secret': [{ ...allow, conditionExpr: 'data.secret == false' }],
      'allow unless secret': [{ ...allow, conditionExpr: '!(data.secret == true)' }],
      allow: [allow],
      deny: [deny],
    })) {
      const ids: string[] = [];
      for (const [n, policy] of policies.entries()) {
        const id = `sv-${n}`;
        const res = await fetch(url, {
          method: 'POST',
          headers: adminHeaders,
          body: JSON.stringify({ id, ...policy }),
        });
        // A server that takes no condition on a record for a read refuses it.
        if (res.status === 400 && 'conditionExpr' in policy) continue;
        expect(res.status).toBe(201);
        ids.push(id);
      }
      if (ids.length === policies.length) {
        served[name] = await expectNoMoreThanAQuery(reader, MAP);
      }
      for (const id of ids) {
        expect((await fetch(`${url}/${id}`, { method: 'DELETE', headers: adminHeaders })).ok).toBe(
          true,
        );
      }
    }
    expect(served).toMatchObject({ allow: 2, deny: 0 });

    // The text of a refusal is the same for a map that exists and one that does not.
    await fetch(url, {
      method: 'POST',
      headers: adminHeaders,
      body: JSON.stringify({ id: 'sv-elsewhere', ...allow, mapPattern: 'sv-elsewhere' }),
    });
    const refused = { error: 'the search could not be served: forbidden' };
    for (const map of [MAP, 'sv-no-such-map']) {
      expect(await outcome(reader.search(map, 'needle'))).toEqual(refused);
      expect(await outcome(reader.hybridSearch(map, 'needle'))).toEqual(refused);
    }
    // A live search is refused the same way, with one frame under its own id.
    const frames = framesOf(reader);
    reader.searchSubscribe(MAP, 'needle');
    reader.hybridSearchSubscribe(MAP, 'needle');
    const answers = () => frames.filter((f) => /SEARCH_RESP$|^ERROR$/.test(f.type));
    await waitUntil(() => answers().length >= 2, ANSWER_WITHIN_MS, 10).catch(() => {});
    await sleep(200);
    expect(
      answers()
        .map((f) => [f.type, f.payload.error, f.payload.results])
        .sort(),
    ).toEqual([
      ['HYBRID_SEARCH_RESP', refused.error, []],
      ['SEARCH_RESP', refused.error, []],
    ]);
    expect(reader.getConnectionState()).toBe('CONNECTED');
  });

  test('a client of another tenant is refused', async () => {
    const port = await startServer({ TOPGUN_TENANT_CLAIM: TENANT_CLAIM });
    const token = (sub: string, tenant: string) =>
      jwt.sign({ sub, roles: ['USER'], [TENANT_CLAIM]: tenant }, 'test-e2e-secret', {
        expiresIn: '1h',
      });
    const owner = await connect(port, token('sv-owner', 'x'));
    const stranger = await connect(port, token('sv-stranger', 'y'));
    owner.getMap<string, any>('x.docs').set('k', { title: 'needle' });
    await owner.confirmWrite('x.docs', 'k');

    expect(await expectNoMoreThanAQuery(owner, 'x.docs')).toBe(1);
    expect((await readBoth(stranger, 'x.docs')).query.error).toBeDefined();
    expect(await expectNoMoreThanAQuery(stranger, 'x.docs')).toBe(0);
  });
});

describe('Integration: search and filter together (Rust Server)', () => {
  type Doc = { text: string; category: string };
  const MAP = 'together';
  const isTech = (hit: { value: Doc }) => hit.value.category === 'tech';
  const keys = (hits: { key: string }[]) => hits.map((hit) => hit.key);
  const ranked = Array.from({ length: 10 }, (_, i) => `tech-${i}`);
  let writer: TopGunClient;
  let reader: TopGunClient;

  const write = async (key: string, doc: Doc) => {
    writer.getMap<string, Doc>(MAP).set(key, doc);
    expect(await writer.confirmWrite(MAP, key)).toBe('synced');
  };

  beforeAll(async () => {
    const port = await startServer();
    writer = await connect(port, createTestToken('together-writer'));
    reader = await connect(port, createTestToken('together-reader'));
    for (let i = 0; i < 20; i++) await write(`news-${i}`, { text: 'needle', category: 'news' });
    // The longer the text around the word, the lower the rank.
    for (const [i, key] of ranked.entries()) {
      await write(key, { text: `needle ${'hay '.repeat(20 * (i + 1))}`, category: 'tech' });
    }
    await waitUntil(
      async () => (await reader.search(MAP, 'needle', { limit: 200 })).length === 30,
      10_000,
      50,
    );
  });

  test('once: all of the category, in the order of the search', async () => {
    const hits = await reader.search<Doc>(MAP, 'needle', { limit: 200 });
    expect(keys(hits.filter(isTech))).toEqual(ranked);
    // They rank last, so the ten results of a search without a limit hold none of them.
    expect((await reader.search<Doc>(MAP, 'needle')).filter(isTech)).toEqual([]);
  });

  test('live: a record is shown while its text and its category both match', async () => {
    await write('x', { text: 'hay', category: 'tech' });
    const live = reader.searchSubscribe<Doc>(MAP, 'needle', { limit: 200 });
    let hits: { key: string; value: Doc }[] = [];
    live.subscribe((results) => (hits = results));
    const found = () => keys(hits.filter(isTech));
    const shows = (...extra: string[]) =>
      waitUntil(() => found().length === ranked.length + extra.length, 10_000, 10).then(() =>
        expect(found().sort()).toEqual([...ranked, ...extra].sort()),
      );
    await shows();
    const both = { text: 'needle and hay', category: 'tech' };

    await write('x', both);
    await shows('x');
    await write('x', { ...both, category: 'news' });
    await shows();
    // Only the filter left it out.
    expect(keys(hits)).toContain('x');

    await write('x', both);
    await shows('x');
    await write('x', { ...both, text: 'hay' });
    await shows();
    expect(keys(hits)).not.toContain('x');
    live.dispose();
  });
});
