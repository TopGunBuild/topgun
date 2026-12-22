/**
 * Integration: a live query's rows are in the server's order, on a real server.
 *
 * Online, the client orders a live query by the server's sort-key order
 * (TG-SORT-001): booleans, numbers (`NaN` last), strings, then everything else
 * (null, absent, array, map, binary), which is missing; `desc` reverses a field;
 * ties by key; the field `_key` is the record's key. This file checks that order
 * against what the server itself sends, for every kind a client can write, under
 * both directions, each with and without a `limit` — and that a map of such
 * values leaves the node answering.
 *
 * Two clients: W writes through the TopGun client; S subscribes and its
 * inbound frames are recorded through the engine's generic message listener.
 * For each case:
 *
 * - the page: the keys of S's QUERY_RESP, in frame order, equal the rows the
 *   handle shows (set and order);
 * - the live window: after each of W's writes, the keys the server's
 *   QUERY_RESP and QUERY_UPDATEs leave in the window equal the rows the handle
 *   holds, and the rows the handle shows are those keys in the order of a fresh
 *   server page without a limit (a QUERY_RESP of a new one-shot query), the
 *   first `limit` of them. A fresh limited page is not the oracle: the window
 *   promotes only rows it has seen, so a row that falls out of it with no
 *   retained candidate below stays in it (TODO-1005).
 */

import { TopGunClient, SyncState } from '@topgunbuild/client';
import type { QueryFilter, QueryHandle } from '@topgunbuild/client';

import { spawnRustServer, createTestToken, MemoryStorageAdapter, SpawnedServer } from './helpers';

type Value = { v?: unknown; _key?: string };
type Write = [string, Value | null];

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

async function waitFor(predicate: () => boolean, describe: () => string, timeoutMs = 20_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await sleep(25);
  }
  throw new Error(`timed out: ${describe()}`);
}

function makeClient(port: number, userId: string): TopGunClient {
  const token = createTestToken(userId, ['ADMIN']);
  return new TopGunClient({
    serverUrl: `ws://localhost:${port}/ws`,
    storage: new MemoryStorageAdapter(),
    auth: { getToken: async () => token },
    backoff: { initialDelayMs: 200, maxDelayMs: 400, jitter: true },
  });
}

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine is private to the client
const engineOf = (client: TopGunClient): any => (client as any).syncEngine;

/** Seed values under `asc`: finite numbers (ties included), strings (an astral one), null, absent. */
const ASC_SEED: Write[] = [
  ['n1', { v: 5 }],
  ['n2', { v: -1.5 }],
  ['n3', { v: 5 }],
  ['n4', { v: 0 }],
  ['s1', { v: 'apple' }],
  ['s2', { v: '\u{1F600}' }],
  ['s3', { v: '�' }],
  ['s4', { v: '10' }],
  ['z1', { v: null }],
  ['z0', {}],
  ['z2', { v: null }],
];

/** Writes that admit a row into a window of 4, move one out of it, enter below it and leave. */
const ASC_WRITES: Write[] = [
  ['n5', { v: -10 }],
  ['n2', { v: null }],
  ['s5', { v: 'b' }],
  ['n4', { v: 'a' }],
  ['n5', null],
  ['z3', {}],
  ['n1', { v: -2 }],
];

/** Numbers and strings. */
const DESC_SEED: Write[] = [
  ['n1', { v: 5 }],
  ['n2', { v: -1.5 }],
  ['n3', { v: 5 }],
  ['n4', { v: 100 }],
  ['s1', { v: 'apple' }],
  ['s2', { v: '\u{1F600}' }],
  ['s3', { v: '�' }],
];

const DESC_WRITES: Write[] = [
  ['s4', { v: 'zzz' }],
  ['s1', { v: 50 }],
  ['n5', { v: 7 }],
  ['s4', null],
  ['n2', { v: '\u{10000}' }],
];

const BOOLEAN_SEED: Write[] = [
  ['a', { v: true }],
  ['b', { v: false }],
  ['c', { v: true }],
  ['d', { v: 1 }],
  ['e', { v: -1 }],
  ['f', { v: 'false' }],
  ['g', { v: false }],
];

const BOOLEAN_WRITES: Write[] = [
  ['d', { v: false }],
  ['a', { v: false }],
  ['b', { v: 'true' }],
  ['h', { v: true }],
  ['g', null],
];

const MISSING_SEED: Write[] = [
  ['a', { v: 3 }],
  ['b', { v: null }],
  ['c', {}],
  ['d', { v: 'x' }],
  ['e', { v: null }],
  ['f', { v: 7 }],
];

const MISSING_WRITES: Write[] = [
  ['a', {}],
  ['b', { v: 5 }],
  ['0', { v: null }],
  ['e', null],
  ['a', { v: 9 }],
];

const NAN_SEED: Write[] = [
  ['a', { v: NaN }],
  ['b', { v: 5 }],
  ['c', { v: Infinity }],
  ['d', { v: NaN }],
  ['e', { v: -Infinity }],
  ['f', { v: 'x' }],
  ['g', { v: -0 }],
  ['h', { v: 0 }],
];

const NAN_WRITES: Write[] = [
  ['b', { v: NaN }],
  ['a', { v: 1 }],
  ['0', { v: NaN }],
  ['e', { v: NaN }],
  ['d', { v: -Infinity }],
];

const COMPOSITE_SEED: Write[] = [
  ['a', { v: [2] }],
  ['b', { v: { x: 1 } }],
  ['c', { v: [1] }],
  ['d', { v: 4 }],
  ['e', { v: new Uint8Array([255]) }],
  ['f', { v: 'x' }],
  ['g', {}],
];

const COMPOSITE_WRITES: Write[] = [
  ['d', { v: [0] }],
  ['a', { v: 1 }],
  ['0', { v: { y: 2 } }],
  ['c', { v: {} }],
  ['b', null],
];

const MIXED_SEED: Write[] = [
  ['a', { v: 'text' }],
  ['b', { v: 2 }],
  ['c', { v: true }],
  ['d', { v: null }],
  ['e', { v: NaN }],
  ['f', { v: [1] }],
  ['g', { v: '' }],
  ['h', { v: false }],
  ['i', { v: { x: 1 } }],
  ['j', {}],
  ['k', { v: 2 ** 53 }],
  ['l', { v: -Infinity }],
];

const MIXED_WRITES: Write[] = [
  ['b', { v: 'b' }],
  ['a', { v: false }],
  ['h', { v: NaN }],
  ['e', { v: null }],
  ['d', { v: true }],
  ['m', { v: 0.5 }],
  ['c', null],
];

/** Records that hold a field named like the key. */
const KEY_SEED: Write[] = [
  ['a', { _key: 'z', v: 1 }],
  ['b', { v: 2 }],
  ['c', { _key: 'y', v: 3 }],
  ['d', { v: 1 }],
];

const KEY_WRITES: Write[] = [
  ['e', { _key: '0', v: 1 }],
  ['a', { _key: 'zz', v: 5 }],
  ['c', null],
  ['bb', { v: 0 }],
];

interface Case {
  name: string;
  filter: QueryFilter;
  seed: Write[];
  writes: Write[];
}

/** One case without a limit and one with. */
const bothWays = (
  name: string,
  sort: QueryFilter['sort'],
  limit: number,
  seed: Write[],
  writes: Write[],
): Case[] => [
  { name, filter: { sort }, seed, writes },
  { name: `${name}, limit ${limit}`, filter: { sort, limit }, seed, writes },
];

const CASES: Case[] = [
  ...bothWays('asc', { v: 'asc' }, 4, ASC_SEED, ASC_WRITES),
  ...bothWays('desc', { v: 'desc' }, 3, DESC_SEED, DESC_WRITES),
  ...bothWays('booleans asc', { v: 'asc' }, 3, BOOLEAN_SEED, BOOLEAN_WRITES),
  ...bothWays('booleans desc', { v: 'desc' }, 4, BOOLEAN_SEED, BOOLEAN_WRITES),
  ...bothWays('missing desc', { v: 'desc' }, 3, MISSING_SEED, MISSING_WRITES),
  ...bothWays('NaN asc', { v: 'asc' }, 5, NAN_SEED, NAN_WRITES),
  ...bothWays('NaN desc', { v: 'desc' }, 3, NAN_SEED, NAN_WRITES),
  ...bothWays('arrays and maps asc', { v: 'asc' }, 4, COMPOSITE_SEED, COMPOSITE_WRITES),
  ...bothWays('arrays and maps desc', { v: 'desc' }, 3, COMPOSITE_SEED, COMPOSITE_WRITES),
  ...bothWays('mixed kinds asc', { v: 'asc' }, 6, MIXED_SEED, MIXED_WRITES),
  ...bothWays('mixed kinds desc', { v: 'desc' }, 6, MIXED_SEED, MIXED_WRITES),
  ...bothWays('by _key desc', { _key: 'desc' }, 2, KEY_SEED, KEY_WRITES),
];

describe('Integration: live query order matches the server (client <-> Rust server)', () => {
  let server: SpawnedServer | null = null;
  let subscriber: TopGunClient | null = null;
  let writer: TopGunClient | null = null;

  beforeAll(async () => {
    server = await spawnRustServer();
    subscriber = makeClient(server.port, 'order-subscriber');
    writer = makeClient(server.port, 'order-writer');
    await subscriber.start();
    await writer.start();
    await waitFor(
      () =>
        subscriber!.getConnectionState() === SyncState.CONNECTED &&
        writer!.getConnectionState() === SyncState.CONNECTED,
      () => 'both clients connected',
    );
  }, 60_000);

  afterAll(async () => {
    await subscriber?.close().catch(() => {});
    await writer?.close().catch(() => {});
    await server?.cleanup().catch(() => {});
  });

  test.each(CASES)(
    '$name',
    async ({ name, filter, seed, writes }) => {
      const s = subscriber!;
      const w = writer!;
      const mapName = `order-${name.replace(/[^a-z0-9]+/g, '-')}-${Date.now()}`;
      const writerMap = w.getMap<string, Value>(mapName);
      const apply = ([key, value]: Write) => {
        if (value === null) writerMap.remove(key);
        else writerMap.set(key, value);
      };
      const drained = async (what: string) => {
        // A write counts as pending only once its commit resolved, after the current turn.
        await sleep(0);
        await waitFor(
          () => w.getPendingOpsCount() === 0,
          () => what,
        );
      };

      for (const write of seed) apply(write);
      await drained('seed acknowledged');
      // An acknowledged write can still be missing from a scan; wait until a fresh
      // server page holds the whole seed before the live subscribe.
      const all = await (async () => {
        const deadline = Date.now() + 20_000;
        while (Date.now() < deadline) {
          const rows = await s.queryOnce<Value>(mapName, {}, { timeoutMs: 5_000 }).catch(() => []);
          if (rows.length === seed.length) return rows;
          await sleep(100);
        }
        throw new Error('seed never became visible to a query');
      })();
      expect(all).toHaveLength(seed.length);

      // Every QUERY_RESP and QUERY_UPDATE S receives, by query id, in arrival order.
      // Each QUERY_SUB send carries a new wire id: `liveIds` holds every id a
      // frame of the live handle carried, `liveSends` every id it was sent under.
      const responses = new Map<string, string[][]>();
      const windows = new Map<string, Set<string>>();
      const liveIds = new Set<string>();
      const liveSends: string[] = [];
      let live: unknown = undefined;
      const handleOf = (id: string): unknown => engineOf(s).queryManager.handleOf(id);
      const wsm = engineOf(s).webSocketManager;
      const originalSend = wsm.sendMessage.bind(wsm);
      wsm.sendMessage = (
        message: { type?: string; payload?: { queryId?: string } },
        key?: string,
      ) => {
        const id = message?.payload?.queryId;
        if (message?.type === 'QUERY_SUB' && id && live !== undefined && handleOf(id) === live) {
          liveSends.push(id);
        }
        return originalSend(message, key);
      };
      engineOf(s).on('message', (raw: unknown) => {
        // eslint-disable-next-line @typescript-eslint/no-explicit-any -- inbound frames have no single static shape
        const msg = raw as any;
        const queryId: string | undefined = msg?.payload?.queryId;
        if (!queryId) return;
        if (live !== undefined && handleOf(queryId) === live) liveIds.add(queryId);
        if (msg.type === 'QUERY_RESP' && !msg.payload.code) {
          const keys = (msg.payload.results ?? []).map((r: { key: string }) => r.key);
          responses.set(queryId, [...(responses.get(queryId) ?? []), keys]);
          windows.set(queryId, new Set(keys));
        } else if (msg.type === 'QUERY_UPDATE') {
          const window = windows.get(queryId) ?? new Set<string>();
          if (msg.payload.changeType === 'LEAVE') window.delete(msg.payload.key);
          else window.add(msg.payload.key);
          windows.set(queryId, window);
        }
      });

      const handle: QueryHandle<Value> = s.query<Value>(mapName, filter);
      live = handle;
      const liveId = () => liveSends[liveSends.length - 1] ?? '';
      let shown: string[] = [];
      const unsubscribe = handle.subscribe((rows) => (shown = rows.map((r) => r._key)));
      const held = () => [...(handle as unknown as { rows: Map<string, unknown> }).rows.keys()];
      const sorted = (keys: Iterable<string>) => [...keys].sort();

      try {
        // The page: QUERY_RESP's keys, in frame order, are the rows the handle shows.
        await waitFor(
          () => handle.getSnapshotMeta().settled && (responses.get(liveId())?.length ?? 0) > 0,
          () => 'live query settled',
        );
        const page = responses.get(liveId())![0];
        expect(page.length).toBe(filter.limit ?? seed.length);
        expect(shown).toEqual(page);

        // The live window, after each write: the server's window set is the set
        // the handle holds, and a fresh server page is the order it shows.
        // A fresh one-shot page of the same query without its limit, read from its
        // raw QUERY_RESP, cut to the keys the server's live window holds.
        const unlimited: QueryFilter = { sort: filter.sort };
        const freshPage = async (): Promise<string[]> => {
          const before = new Set(responses.keys());
          await s.queryOnce<Value>(mapName, unlimited, { timeoutMs: 5_000 });
          const freshId = [...responses.keys()].find(
            (id) => !before.has(id) && !liveIds.has(id) && !liveSends.includes(id),
          );
          const order = freshId ? responses.get(freshId)![0] : [];
          const window = windows.get(liveId()) ?? new Set<string>();
          return order.filter((key) => window.has(key)).slice(0, filter.limit ?? Infinity);
        };
        const windowKeys = () => sorted(windows.get(liveId()) ?? []);

        for (const write of writes) {
          apply(write);
          await drained(`write ${JSON.stringify(write)} acknowledged`);
          // The write's QUERY_UPDATEs may trail its acknowledgement; poll until
          // the handle shows what a fresh page holds.
          const deadline = Date.now() + 20_000;
          let fresh = await freshPage();
          while (
            Date.now() < deadline &&
            (JSON.stringify(fresh) !== JSON.stringify(shown) ||
              JSON.stringify(windowKeys()) !== JSON.stringify(sorted(held())))
          ) {
            await sleep(50);
            fresh = await freshPage();
          }
          expect({ write, shown }).toEqual({ write, shown: fresh });
          expect({ write, held: sorted(held()) }).toEqual({ write, held: windowKeys() });
        }
      } finally {
        unsubscribe();
        wsm.sendMessage = originalSend;
      }
    },
    90_000,
  );
});

describe('Integration: a map of values that have no order leaves the node answering', () => {
  let server: SpawnedServer | null = null;
  let client: TopGunClient | null = null;

  beforeAll(async () => {
    server = await spawnRustServer();
    client = makeClient(server.port, 'order-liveness');
    await client.start();
    await waitFor(
      () => client!.getConnectionState() === SyncState.CONNECTED,
      () => 'client connected',
    );
  }, 60_000);

  afterAll(async () => {
    await client?.close().catch(() => {});
    await server?.cleanup().catch(() => {});
  });

  test('a live subscribe and a filtered query sort NaN and arrays, and another map is answered', async () => {
    const c = client!;
    // A fixed sequence, so a failing run repeats.
    let state = 437;
    const random = () => {
      state = (Math.imul(state, 1_664_525) + 1_013_904_223) >>> 0;
      return state / 2 ** 32;
    };
    const value = (): unknown => {
      const kind = random();
      if (kind < 0.25) return NaN;
      if (kind < 0.35) return [Math.floor(random() * 100)];
      return Math.floor(random() * 1000);
    };
    type Row = { all: number; v?: unknown };
    const fill = (mapName: string, n: number) => {
      const map = c.getMap<string, Row>(mapName);
      for (let i = 0; i < n; i++) map.set(`k${String(i).padStart(3, '0')}`, { all: 1, v: value() });
    };
    const stamp = Date.now();
    const live = `order-live-${stamp}`;
    const once = `order-once-${stamp}`;
    const other = `order-other-${stamp}`;
    fill(live, 64);
    fill(once, 200);
    c.getMap<string, Row>(other).set('k', { all: 1 });
    // A write counts as pending only once its commit resolved, after the current turn.
    await sleep(0);
    await waitFor(
      () => c.getPendingOpsCount() === 0,
      () => 'writes acknowledged',
    );
    for (const [mapName, n] of [
      [live, 64],
      [once, 200],
      [other, 1],
    ] as const) {
      const deadline = Date.now() + 20_000;
      let rows = 0;
      while (rows !== n && Date.now() < deadline) {
        await sleep(100);
        rows = (await c.queryOnce<Row>(mapName, {}, { timeoutMs: 5_000 }).catch(() => [])).length;
      }
      expect({ mapName, rows }).toEqual({ mapName, rows: n });
    }

    const handle = c.query<Row>(live, { sort: { v: 'asc' } });
    const unsubscribe = handle.subscribe(() => {});
    try {
      const settled = waitFor(
        () => handle.getSnapshotMeta().settled,
        () => 'live query settled',
      ).then(
        () => 'answered',
        () => 'not answered',
      );
      const ask = (mapName: string, filter: QueryFilter) =>
        c.queryOnce<Row>(mapName, filter, { timeoutMs: 10_000 }).then(
          (rows) => rows.length,
          (error: Error) => error.message,
        );
      const filtered = await ask(once, { where: { all: 1 }, sort: { v: 'desc' } });
      const answers = {
        live: await settled,
        filtered,
        other: await ask(other, {}),
      };
      expect(answers).toEqual({ live: 'answered', filtered: 200, other: 1 });
    } finally {
      unsubscribe();
    }
  }, 120_000);
});
