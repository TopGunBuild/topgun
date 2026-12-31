/**
 * What an OR-Map stored is overwritten, lost or revived by no write, load, reset or
 * restart of this client (TG-SYNC-004 (g), TG-MRK-002). Every assertion about storage
 * reads the disk back, and a restart cuts the calls in flight.
 */
import { HLC, LWWMap } from '@topgunbuild/core';
import type { ORMap, ORMapRecord } from '@topgunbuild/core';
import { TopGunClient } from '../TopGunClient';
import type { TopGunClientConfig } from '../TopGunClient';
import {
  orMapKeyTombstonesBucketKey,
  orMapKeyTombstonesBucketOf,
} from '../utils/orMapKeyTombstones';
import { logger } from '../utils/logger';
import { Disk, ServerModel, Storage, Wire, settle } from './helpers/orMapHarness';
import type { Frame, StorageCall } from './helpers/orMapHarness';

jest.mock('../connection/SingleServerProvider', () => ({
  get SingleServerProvider() {
    return jest.requireActual('./helpers/orMapHarness').Wire;
  },
}));

const MAP = 'm';
const T_KEY = `__sys__:${MAP}:tombstones`;
const bucketKeyOf = (key: string) =>
  orMapKeyTombstonesBucketKey(MAP, orMapKeyTombstonesBucketOf(key));

let stamp = 0;
const oldHlc = new HLC('earlier', { clockSource: { now: () => 1_700_000_000_000 + stamp } });
/** A record an earlier session stored. */
function stored(value: string): ORMapRecord<string> {
  stamp++;
  const timestamp = oldHlc.now();
  return { value, timestamp, tag: HLC.toString(timestamp) };
}
const server = new HLC('server');
function served(value: string): ORMapRecord<string> {
  const timestamp = server.now();
  return { value, timestamp, tag: HLC.toString(timestamp) };
}

interface Session {
  disk: Disk;
  storage: Storage;
  wire: Wire;
  client: TopGunClient;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine is private to the client
  engine: any;
}

const sessions: Session[] = [];

function start(
  disk: Disk,
  prepare: (storage: Storage, wire: Wire) => void = () => undefined,
  config: Partial<TopGunClientConfig> = {},
): Session {
  const storage = new Storage(disk);
  const wire = new Wire();
  prepare(storage, wire);
  Wire.next = wire;
  const client = new TopGunClient({
    nodeId: `device-${sessions.length}`,
    serverUrl: 'ws://wire',
    storage,
    ...config,
  });
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine is private to the client
  const session = { disk, storage, wire, client, engine: (client as any).syncEngine };
  sessions.push(session);
  return session;
}

/** The process ends: calls in flight have no effect. */
async function kill(session: Session): Promise<void> {
  session.storage.cut();
  await session.client.close();
}

const values = (map: ORMap<string, string>, key: string): string[] => map.get(key).sort();
const allValues = (map: ORMap<string, string>): string[] =>
  map
    .allKeys()
    .flatMap((key) => map.get(key))
    .sort();
const listOf = (disk: Disk, key: string, name = MAP): string[] =>
  ((disk.kv.get(`${name}:${key}`) as ORMapRecord<string>[] | undefined) ?? [])
    .map((record) => record.value)
    .sort();
const tombstonesOf = (disk: Disk): string[] => [
  ...((disk.meta.get(T_KEY) as string[] | undefined) ?? []),
];
const attributedOf = (disk: Disk, key: string): string[] => [
  ...(new Map((disk.meta.get(bucketKeyOf(key)) as Array<[string, string[]]>) ?? []).get(key) ?? []),
];
/** The derived entries of the map: its lists, tombstone set and buckets. */
const entriesOf = (disk: Disk): unknown => {
  const lists = [...disk.kv].filter(([key]) => key.startsWith(`${MAP}:`));
  const meta = [...disk.meta].filter(
    ([key]) => key.startsWith(`__sys__:${MAP}:`) && !key.endsWith(':ormap'),
  );
  return structuredClone([lists, meta]);
};
/** Every value `map` shows from now on. */
function watch(map: ORMap<string, string>): string[] {
  const seen = allValues(map);
  map.subscribe((entries) => seen.push(...entries.flatMap(([, shown]) => shown)));
  return seen;
}
/** Disk holds what memory holds, entry by entry, and nothing else of the map. */
function expectStoredAsShown(disk: Disk, map: ORMap<string, string>): void {
  const tagsOf = (records: Iterable<ORMapRecord<string>>) => [...records].map((r) => r.tag).sort();
  const lists = Object.fromEntries(
    [...disk.kv]
      .filter(([key]) => key.startsWith(`${MAP}:`))
      .map(([key, list]) => [key.slice(MAP.length + 1), tagsOf(list as ORMapRecord<string>[])]),
  );
  expect(lists).toEqual(
    Object.fromEntries(map.allKeys().map((key) => [key, tagsOf(map.getRecords(key))])),
  );
  expect(tombstonesOf(disk).sort()).toEqual(map.getTombstones().sort());
  const attributed = [...disk.meta]
    .filter(([key]) => key.startsWith(`__sys__:${MAP}:keyTombstones:`))
    .flatMap(([, pairs]) => pairs as Array<[string, string[]]>)
    .map(([key, tags]) => [key, [...tags].sort()]);
  expect(Object.fromEntries(attributed)).toEqual(
    Object.fromEntries(
      [...map.getSnapshot().keyTombstones].map(([key, tags]) => [key, [...tags].sort()]),
    ),
  );
}

const unhandled: unknown[] = [];
const onUnhandled = (reason: unknown) => unhandled.push(reason);

beforeEach(() => {
  jest.useFakeTimers({ doNotFake: ['setImmediate', 'nextTick', 'queueMicrotask'] });
  unhandled.length = 0;
  process.on('unhandledRejection', onUnhandled);
});

afterEach(async () => {
  for (const session of sessions.splice(0)) await kill(session);
  jest.restoreAllMocks();
  jest.useRealTimers();
  await settle();
  process.off('unhandledRejection', onUnhandled);
  expect(unhandled).toEqual([]);
});

const errorLines = () => jest.spyOn(logger, 'error').mockImplementation(() => undefined as never);

/** The entries two sessions' tests start from: `K` with two values, `Z` read after it. */
function seeded() {
  const disk = new Disk();
  const old = stored('old');
  const doomed = stored('doomed');
  const last = stored('last');
  const gone = stored('gone');
  disk.seedMap(MAP, { K: [old, doomed], Z: [last] }, { K: [gone.tag] }, bucketKeyOf);
  return { disk, old, doomed, last, gone };
}

const readsOfALoad: Array<[string, (call: StorageCall) => boolean]> = [
  ['the tombstone set', (c) => c.op === 'getMeta' && c.key === T_KEY],
  ['the listing of the meta keys', (c) => c.op === 'getAllMetaKeys'],
  ['a bucket', (c) => c.op === 'getMeta' && c.key === bucketKeyOf('K')],
  ['the listing of the keys', (c) => c.op === 'getAllKeys'],
  ['the list of a key', (c) => c.op === 'get' && c.key === `${MAP}:K`],
  ['the list of a later key', (c) => c.op === 'get' && c.key === `${MAP}:Z`],
];

describe('changes made while the map loads', () => {
  test.each(readsOfALoad)(
    'held at %s: shown and sent at once, the stored entries untouched until the load ends, then the union',
    async (_read, matches) => {
      const { disk, doomed, gone } = seeded();
      const before = entriesOf(disk);
      let hold!: ReturnType<Storage['hold']>;
      const { client, wire, engine } = start(disk, (storage) => {
        hold = storage.hold(matches);
      });
      const lww = client.getMap<string, string>('l');
      const map = client.getORMap<string, string>(MAP);
      await hold.reached;
      await settle();
      // One admission without a sync start: that one lists the store for itself.
      jest.spyOn(engine, 'startMerkleSync').mockResolvedValue(undefined);
      wire.admit();
      await settle();

      map.add('K', 'fresh');
      expect(map.get('K')).toContain('fresh');
      const isLoaded = map.get('K').includes('old');
      if (isLoaded) map.remove('K', 'old');
      const fromServer = served('served');
      wire.say({
        type: 'SERVER_BATCH_EVENT',
        payload: {
          events: [
            { mapName: MAP, eventType: 'OR_ADD', key: 'K', orRecord: fromServer },
            { mapName: MAP, eventType: 'OR_REMOVE', key: 'K', orTag: doomed.tag },
            { mapName: 'l', eventType: 'PUT', key: 'k', record: served('lww') },
          ],
        },
      });
      await settle();

      expect(map.get('K')).toEqual(expect.arrayContaining(['fresh', 'served']));
      expect(map.get('K')).not.toContain('doomed');
      expect(entriesOf(disk)).toEqual(before);
      // The rest of the batch was handled: no handler waits for the load.
      expect(lww.get('k')).toBe('lww');
      const opTypes = isLoaded ? ['OR_ADD', 'OR_REMOVE'] : ['OR_ADD'];
      expect([...disk.rows.values()].map((row) => row.opType)).toEqual(opTypes);
      expect(wire.ops().map((op) => op.opType)).toEqual(opTypes);

      hold.open();
      await settle(8);
      const expected = isLoaded ? ['fresh', 'served'] : ['fresh', 'old', 'served'];
      expect(values(map, 'K')).toEqual(expected);
      expect(values(map, 'Z')).toEqual(['last']);
      expect(listOf(disk, 'K')).toEqual(expected);
      expect(tombstonesOf(disk)).toEqual(expect.arrayContaining([gone.tag, doomed.tag]));
      expectStoredAsShown(disk, map);
    },
  );

  test('the first server change of a map with no marker, cut after each call: what is stored, its marker is', async () => {
    let stores = 0;
    for (let writes = 0; writes < 8; writes++) {
      const disk = new Disk();
      let left = writes;
      const session = start(disk, (storage) => {
        storage.gate = (call) => {
          if (['put', 'remove', 'setMeta', 'commit'].includes(call.op) && left-- <= 0) {
            storage.cut();
          }
        };
      });
      const map = session.client.getORMap<string, string>(MAP);
      await settle();
      const { engine } = session;
      const add = served('v');
      void engine.applyServerEvent(MAP, 'OR_ADD', 'K', undefined, add);
      void engine.applyServerEvent(MAP, 'OR_REMOVE', 'K', undefined, undefined, 'tag');
      await settle();
      expect(map.get('K')).toEqual(['v']);
      const hasEntries = (entriesOf(disk) as unknown[][]).some((part) => part.length > 0);
      if (hasEntries) {
        stores++;
        expect(disk.meta.get(`__sys__:${MAP}:ormap`)).toBe(1);
      }
    }
    expect(stores).toBeGreaterThan(2);
  });

  test('a server remove paid after the load, cut after each call: no record is gone without its tombstone', async () => {
    let cutBetween = 0;
    for (let writes = 0; writes < 5; writes++) {
      const { disk, old } = seeded();
      let hold!: ReturnType<Storage['hold']>;
      const { engine, client } = start(disk, (storage) => {
        hold = storage.hold((c) => c.op === 'get' && c.key === `${MAP}:Z`);
        let left = writes;
        const next = storage.gate;
        storage.gate = async (call) => {
          if (['put', 'remove', 'setMeta'].includes(call.op) && left-- <= 0) storage.cut();
          await next(call);
        };
      });
      client.getORMap<string, string>(MAP);
      await hold.reached;
      await engine.applyServerEvent(MAP, 'OR_REMOVE', 'K', undefined, undefined, old.tag);
      hold.open();
      await settle();
      if (!listOf(disk, 'K').includes('old')) {
        expect(tombstonesOf(disk)).toContain(old.tag);
        expect(attributedOf(disk, 'K')).toContain(old.tag);
      } else if (tombstonesOf(disk).includes(old.tag)) cutBetween++;
    }
    expect(cutBetween).toBeGreaterThan(0);
  });
});

describe('the entries of a map', () => {
  test('one changed while it is written is written again', async () => {
    const { disk, old, doomed } = seeded();
    const { client, storage, engine } = start(disk);
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    const hold = storage.hold((c) => c.op === 'setMeta' && c.key === T_KEY);
    void engine.applyServerEvent(MAP, 'OR_REMOVE', 'K', undefined, undefined, old.tag);
    await hold.reached;
    void engine.applyServerEvent(MAP, 'OR_REMOVE', 'K', undefined, undefined, doomed.tag);
    hold.open();
    await settle(8);
    expect(tombstonesOf(disk)).toEqual(expect.arrayContaining([old.tag, doomed.tag]));
    expectStoredAsShown(disk, map);
  });

  test.each<[string, unknown]>([
    ['5', 5],
    ['1.5', 1.5],
    ['true', true],
    ['10', BigInt(10)],
    ['null', null],
    ['007', '007'],
  ])(
    'a key given as a non-string (%s) keeps the stored list and shows a value once',
    async (text, key) => {
      const disk = new Disk();
      disk.seedMap(MAP, { [text]: [stored('old')] });
      const { client } = start(disk);
      const map = client.getORMap<unknown, string>(MAP);
      await settle(8);
      map.add(key, 'a');
      map.add(key, 'b');
      await settle();
      const shown = () =>
        map
          .allKeys()
          .flatMap((k) => map.get(k))
          .sort();
      expect(shown()).toEqual(['a', 'b', 'old']);
      expect(listOf(disk, text)).toEqual(['a', 'b', 'old']);

      const [tag] = map.remove(key, 'a');
      await settle();
      expect(shown()).toEqual(['b', 'old']);
      expect(listOf(disk, text)).toEqual(['b', 'old']);
      expect(disk.meta.get(bucketKeyOf(text))).toEqual([[text, [tag]]]);
    },
  );

  test('a list whose text only looks like a bigint takes none of its records', async () => {
    const disk = new Disk();
    disk.seedMap(MAP, { '007': [stored('agent')], '-0': [stored('zero')] });
    const { client } = start(disk);
    const map = client.getORMap<unknown, string>(MAP);
    await settle(8);
    map.add(BigInt(7), 'seven');
    map.add(BigInt(0), 'none');
    map.add('007', 'bond');
    map.add('-0', 'minus');
    await settle();
    expect(listOf(disk, '007')).toEqual(['agent', 'bond']);
    expect(listOf(disk, '-0')).toEqual(['minus', 'zero']);
    expect(listOf(disk, '7')).toEqual(['seven']);
  });

  test.each<[string, unknown]>([
    ['an object', { id: 1 }],
    ['an array', ['K']],
    ['a symbol', Symbol('K')],
    ['a function', () => 'K'],
  ])('%s is refused as a key before anything changes', async (_what, key) => {
    const { disk } = seeded();
    const { client } = start(disk);
    const map = client.getORMap<unknown, string>(MAP);
    await settle(8);
    const before = entriesOf(disk);
    expect(() => map.add(key, 'v')).toThrow(TypeError);
    await settle();
    expect(map.allKeys()).toEqual(['K', 'Z']);
    expect(entriesOf(disk)).toEqual(before);
    expect(disk.rows.size).toBe(0);
  });

  test("the unreadable list of the key '' does not stand for every list", async () => {
    errorLines();
    const disk = new Disk();
    const empty = stored('empty');
    disk.seedMap(MAP, { '': [empty], K: [stored('old')] });
    const { client } = start(disk, (storage) => {
      storage.gate = (call) => {
        if (call.op === 'get' && call.key === `${MAP}:`) throw new Error('unreadable');
      };
    });
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    map.add('K', 'new');
    map.add('', 'new');
    await settle();
    expect(listOf(disk, 'K')).toEqual(['new', 'old']);
    expect(disk.kv.get(`${MAP}:`)).toEqual([empty]);
  });
});

describe('a restart before the load ended', () => {
  /** A session that added `fresh` and removed `old` during its load, and then died. */
  async function interrupted() {
    const seed = seeded();
    let hold!: ReturnType<Storage['hold']>;
    const session = start(seed.disk, (storage) => {
      hold = storage.hold((c) => c.op === 'get' && c.key === `${MAP}:Z`);
    });
    const map = session.client.getORMap<string, string>(MAP);
    await hold.reached;
    await settle();
    map.add('K', 'fresh');
    map.remove('K', 'old');
    await settle();
    await kill(session);
    expect(listOf(seed.disk, 'K')).toEqual(['doomed', 'old']);
    expect(seed.disk.rows.size).toBe(2);
    return seed;
  }

  function expectWhole(disk: Disk, map: ORMap<string, string>, removed: string): void {
    expect(values(map, 'K')).toEqual(['doomed', 'fresh']);
    expect(values(map, 'Z')).toEqual(['last']);
    expect(map.getKeyTombstones('K').has(removed)).toBe(true);
    expect(listOf(disk, 'K')).toEqual(['doomed', 'fresh']);
    expect(attributedOf(disk, 'K')).toContain(removed);
    expectStoredAsShown(disk, map);
  }

  test('offline, the op log read before the load ends: old and new are shown, the removed value never', async () => {
    const { disk, old } = await interrupted();
    let hold!: ReturnType<Storage['hold']>;
    const { client } = start(disk, (storage) => {
      hold = storage.hold((c) => c.op === 'getMeta' && c.key === T_KEY);
    });
    const map = client.getORMap<string, string>(MAP);
    const seen = watch(map);
    await settle();
    hold.open();
    await settle(8);
    expectWhole(disk, map, old.tag);
    expect(seen).not.toContain('old');
    expect(disk.rows.size).toBe(2);
  });

  test.each(['before', 'after'])(
    'online, the ops acknowledged and their rows deleted while the map reads its keys, opened %s that',
    async (opened) => {
      const { disk, old } = await interrupted();
      let hold!: ReturnType<Storage['hold']>;
      const { client, wire } = start(disk, (storage) => {
        hold = storage.hold((c) => c.op === 'get' && c.key.startsWith(`${MAP}:`));
      });
      const seen: string[] = [];
      const open = () => {
        const map = client.getORMap<string, string>(MAP);
        seen.push(...watch(map));
        map.subscribe((entries) => seen.push(...entries.flatMap(([, shown]) => shown)));
        return map;
      };
      const early = opened === 'before' ? open() : undefined;
      wire.admit();
      await settle();
      expect(wire.ops()).toHaveLength(2);
      wire.accept(...wire.ops().map((op) => op.id));
      await settle();
      expect(disk.rows.size).toBe(0);
      const map = early ?? open();
      hold.open();
      await settle(8);
      expectWhole(disk, map, old.tag);
      expect(seen).not.toContain('old');
    },
  );

  test('the op log read after the load: the same state at the end', async () => {
    const { disk, old } = await interrupted();
    let hold!: ReturnType<Storage['hold']>;
    const { client } = start(disk, (storage) => {
      hold = storage.hold((c) => c.op === 'getPendingOps');
    });
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    expect(values(map, 'Z')).toEqual(['last']);
    hold.open();
    await settle(8);
    expectWhole(disk, map, old.tag);
  });

  test("a response that empties a key's attribution while a remove waits to commit does not outlast it", async () => {
    const { disk, old, doomed } = seeded();
    const { client, storage, engine } = start(disk);
    const map = client.getORMap<string, string>(MAP);
    await settle();
    const hold = storage.hold((c) => c.op === 'commit');
    map.remove('K', 'old');
    await hold.reached;
    await engine.orMapSyncHandler.handleORMapDiffResponse.call(engine.orMapSyncHandler, {
      mapName: MAP,
      entries: [],
    });
    const answered = engine.orMapSyncHandler.handleORMapDiffResponse({
      mapName: MAP,
      entries: [{ key: 'K', records: [doomed], tombstones: [] }],
    });
    await settle();
    expect(map.getKeyTombstones('K').size).toBe(0);
    hold.open();
    await answered;
    await settle();
    expect([...map.getKeyTombstones('K')]).toEqual([old.tag]);
    expect(attributedOf(disk, 'K')).toEqual([old.tag]);
  });
});

describe('an entry that could not be read', () => {
  // `J` shares no bucket with `K`.
  const failures: Array<[string, (call: StorageCall) => boolean, string[]]> = [
    ['a list', (c) => c.op === 'get' && c.key === `${MAP}:K`, [`${MAP}:K`]],
    ['the tombstone set', (c) => c.op === 'getMeta' && c.key === T_KEY, [T_KEY]],
    ['a bucket', (c) => c.op === 'getMeta' && c.key === bucketKeyOf('K'), [bucketKeyOf('K')]],
    [
      'the listing of the keys',
      (c) => c.op === 'getAllKeys',
      [`${MAP}:K`, `${MAP}:J`, `${MAP}:New`],
    ],
    [
      'the listing of the meta keys',
      (c) => c.op === 'getAllMetaKeys',
      [bucketKeyOf('K'), bucketKeyOf('J')],
    ],
  ];

  test.each(failures)(
    '%s: it is left as it is, the others are stored, and the next session has both',
    async (_what, matches, untouched) => {
      errorLines();
      expect(bucketKeyOf('J')).not.toBe(bucketKeyOf('K'));
      const disk = new Disk();
      const [old, j, k0, j0] = ['old', 'j', 'k0', 'j0'].map(stored);
      disk.seedMap(MAP, { K: [old], J: [j] }, { K: [k0.tag], J: [j0.tag] }, bucketKeyOf);
      const at = (key: string) =>
        structuredClone(key.startsWith('__sys__') ? disk.meta.get(key) : disk.kv.get(key));
      const before = new Map(untouched.map((key) => [key, at(key)]));

      const first = start(disk, (storage) => {
        storage.gate = (call) => {
          if (matches(call)) throw new Error('unreadable');
        };
      });
      const map = first.client.getORMap<string, string>(MAP);
      await settle(8);
      jest.spyOn(first.engine, 'startMerkleSync').mockResolvedValue(undefined);
      first.wire.admit();
      await settle();
      const isLeft = (key: string) => untouched.includes(key);
      const isShown = (key: string) => !isLeft(`${MAP}:${key}`);
      expect(map.get('J')).toEqual(isShown('J') ? ['j'] : []);

      map.add('K', 'fresh');
      map.add('J', 'fresh');
      map.add('New', 'fresh');
      const [ownTag] = map.remove('J', 'fresh');
      await first.engine.applyServerEvent(MAP, 'OR_REMOVE', 'K', undefined, undefined, 'srv-tag');
      await settle();

      expect(map.get('K')).toContain('fresh');
      expect(disk.rows.size).toBe(4);
      // The remove waits for the answer to the add of its tag.
      expect(first.wire.ops().map((op) => op.key)).toEqual(['K', 'J', 'New']);
      for (const [key, value] of before) expect(at(key)).toEqual(value);
      if (isShown('K')) expect(listOf(disk, 'K')).toEqual(['fresh', 'old']);
      if (isShown('New')) expect(listOf(disk, 'New')).toEqual(['fresh']);
      if (!isLeft(T_KEY)) {
        expect(tombstonesOf(disk).sort()).toEqual([k0.tag, j0.tag, 'srv-tag', ownTag].sort());
      }
      if (!isLeft(bucketKeyOf('J'))) expect(attributedOf(disk, 'J')).toContain(ownTag);
      if (!isLeft(bucketKeyOf('K'))) expect(attributedOf(disk, 'K')).toContain('srv-tag');

      await kill(first);
      const second = start(disk);
      const again = second.client.getORMap<string, string>(MAP);
      await settle(8);
      expect(values(again, 'K')).toEqual(['fresh', 'old']);
      expect(values(again, 'J')).toEqual(['j']);
      expect(values(again, 'New')).toEqual(['fresh']);
      for (const tag of [k0.tag, j0.tag, ownTag]) expect(again.isTombstoned(tag)).toBe(true);
    },
  );

  test('a load that never ends: ops stored and sent, no entry changed, no init for this map alone, one line at 30 s', async () => {
    const error = errorLines();
    const { disk } = seeded();
    disk.seedMap('n', { a: [stored('n')] });
    const before = entriesOf(disk);
    const { client, wire } = start(disk, (storage) => {
      storage.hold((c) => c.op === 'get' && c.key === `${MAP}:K`);
    });
    client.getMap('l');
    const map = client.getORMap<string, string>(MAP);
    await settle();
    wire.admit();
    await settle(8);
    map.add('K', 'fresh');
    wire.event('OR_ADD', MAP, 'K', { orRecord: served('served') });
    await settle();

    expect(map.get('K')).toEqual(['fresh', 'served']);
    expect(disk.rows.size).toBe(1);
    expect(wire.ops()).toHaveLength(1);
    expect(entriesOf(disk)).toEqual(before);
    expect(wire.inits()).toEqual(['n']);
    expect(wire.of('SYNC_INIT').map((frame) => frame.mapName)).toEqual(['l']);

    const lines = () => error.mock.calls.filter(([context]) => (context as Frame)?.mapName);
    await jest.advanceTimersByTimeAsync(29_000);
    expect(lines()).toEqual([]);
    await jest.advanceTimersByTimeAsync(2_000);
    expect(lines()).toHaveLength(1);
    expect(lines()[0][0]).toMatchObject({ mapName: MAP });
    await jest.advanceTimersByTimeAsync(120_000);
    expect(lines()).toHaveLength(1);
  });
});

describe('the covering epoch of a map that owes', () => {
  const acks = (wire: Wire) => wire.of('CLIENT_APPLY_ACK').map((frame) => frame.cursor);

  /** A connected client with the map loaded and its init sent and not answered. */
  async function connected() {
    const seed = seeded();
    const session = start(seed.disk);
    const map = session.client.getORMap<string, string>(MAP);
    await settle(8);
    session.wire.admit();
    await settle();
    expect(session.wire.inits()).toEqual([MAP]);
    const equalRoot = (coveringEpoch: number) =>
      session.wire.say({
        type: 'ORMAP_SYNC_RESP_ROOT',
        payload: { mapName: MAP, rootHash: map.getMerkleTree().getRootHash(), coveringEpoch },
      });
    return { ...seed, ...session, map, equalRoot };
  }
  const isSetWrite = (c: StorageCall) => c.op === 'setMeta' && c.key === T_KEY;

  test('equal roots while a payment is held: one ack, with the highest epoch, once everything is stored', async () => {
    const { wire, storage, equalRoot, doomed, disk } = await connected();
    const hold = storage.hold(isSetWrite);
    wire.event('OR_REMOVE', MAP, 'K', { orTag: doomed.tag, epoch: 6 });
    await hold.reached;
    equalRoot(7);
    await settle();
    expect(acks(wire)).toEqual([]);
    hold.open();
    await settle();
    expect(tombstonesOf(disk)).toContain(doomed.tag);
    expect(acks(wire)).toEqual([7]);
  });

  test('after a payment failed: no ack for equal roots nor for a drained walk, and one after the next change stored everything', async () => {
    errorLines();
    const { wire, storage, map, doomed, disk } = await connected();
    let isFull = true;
    storage.gate = (call) => {
      if (isFull && isSetWrite(call)) throw new Error('the disk is full');
    };
    wire.event('OR_REMOVE', MAP, 'K', { orTag: doomed.tag, epoch: 6 });
    await settle();
    // The walk over another key: its own writes succeed.
    wire.say({
      type: 'ORMAP_SYNC_RESP_ROOT',
      payload: { mapName: MAP, rootHash: 1, coveringEpoch: 9 },
    });
    await settle();
    wire.say({
      type: 'ORMAP_SYNC_RESP_LEAF',
      payload: {
        mapName: MAP,
        path: '',
        coveringEpoch: 9,
        entries: [
          { key: 'K', records: map.getRecords('K'), tombstones: [...map.getKeyTombstones('K')] },
          { key: 'Z', records: map.getRecords('Z'), tombstones: [] },
        ],
      },
    });
    await settle();
    expect(tombstonesOf(disk)).not.toContain(doomed.tag);
    expect(acks(wire)).toEqual([]);

    isFull = false;
    map.add('Other', 'v');
    await settle();
    expect(tombstonesOf(disk)).toContain(doomed.tag);
    expect(acks(wire)).toEqual([9]);
  });

  /** A leaf that tombstones `doomed` of `K`. */
  const leafOf = (map: ORMap<string, string>, doomed: string) => ({
    mapName: MAP,
    path: '',
    coveringEpoch: 9,
    entries: [
      {
        key: 'K',
        records: map.getRecords('K').filter(({ tag }) => tag !== doomed),
        tombstones: [...map.getKeyTombstones('K'), doomed],
      },
      { key: 'Z', records: map.getRecords('Z'), tombstones: [] },
    ],
  });
  const responses: Array<[string, string]> = [
    ['leaf', 'handleORMapSyncRespLeaf'],
    ['diff', 'handleORMapDiffResponse'],
  ];

  test.each(responses)(
    'a %s response whose connection is lost while a list is written: its tombstone is stored before an epoch is confirmed',
    async (_kind, handle) => {
      const { wire, storage, map, engine, equalRoot, doomed, disk } = await connected();
      const hold = storage.hold((c) => c.op === 'put' && c.key === `${MAP}:K`);
      void engine.orMapSyncHandler[handle](leafOf(map, doomed.tag));
      await hold.reached;
      wire.lose();
      hold.open();
      await settle(8);
      wire.admit();
      await settle(8);
      equalRoot(9);
      await settle();
      expect(acks(wire)).toEqual([9]);
      expect(tombstonesOf(disk)).toContain(doomed.tag);
      expect(attributedOf(disk, 'K')).toContain(doomed.tag);
      expectStoredAsShown(disk, map);
    },
  );

  test.each(responses)(
    'a %s response whose listener throws: all of it is merged and stored all the same',
    async (_kind, handle) => {
      errorLines();
      const { map, engine, doomed, disk } = await connected();
      const off = map.subscribe(() => {
        throw new Error('a listener throws');
      });
      const response = leafOf(map, doomed.tag);
      response.entries.push({ key: 'Late', records: [stored('late')], tombstones: [] });
      await engine.orMapSyncHandler[handle](response);
      off();
      await settle(8);
      expect(map.isTombstoned(doomed.tag)).toBe(true);
      expect(map.get('Late')).toEqual(['late']);
      expect(tombstonesOf(disk)).toContain(doomed.tag);
      expectStoredAsShown(disk, map);
    },
  );

  test('a remove whose commit failed: no epoch until its tombstone is stored', async () => {
    errorLines();
    const { wire, storage, map, equalRoot, doomed, disk } = await connected();
    let isFull = true;
    storage.gate = (call) => {
      if (isFull && call.op === 'commit') throw new Error('the disk is full');
    };
    map.remove('K', 'doomed');
    await settle();
    // The walk of an earlier connection has handed the tombstone to the server.
    equalRoot(7);
    await settle();
    expect(tombstonesOf(disk)).not.toContain(doomed.tag);
    expect(acks(wire)).toEqual([]);
    isFull = false;
    map.add('Other', 'v');
    await settle(8);
    expectStoredAsShown(disk, map);
    expect(acks(wire)).toEqual([7]);
  });

  test('an epoch that waits is dropped with its connection', async () => {
    errorLines();
    const { wire, storage, map, equalRoot, doomed, disk } = await connected();
    let isFull = true;
    storage.gate = (call) => {
      if (isFull && isSetWrite(call)) throw new Error('the disk is full');
    };
    wire.event('OR_REMOVE', MAP, 'K', { orTag: doomed.tag });
    await settle();
    equalRoot(7);
    await settle();
    wire.lose();
    wire.admit();
    // The new connection has its held maps and its init is out, unanswered.
    await settle(8);
    expect(wire.inits()).toEqual([MAP, MAP]);
    isFull = false;
    map.add('Other', 'v');
    await settle(8);
    expect(tombstonesOf(disk)).toContain(doomed.tag);
    expect(acks(wire)).toEqual([]);
    equalRoot(8);
    await settle();
    expect(acks(wire)).toEqual([8]);
  });
});

describe('the sync init and the full resync', () => {
  const resync = (wire: Wire, coveringEpoch = 3) =>
    wire.say({
      type: 'ORMAP_SYNC_RESP_ROOT',
      payload: { mapName: MAP, rootHash: 99, coveringEpoch, fullResync: true },
    });

  test('the init follows the end of the load, and nothing of the load comes back after REPLACE', async () => {
    const { disk } = seeded();
    let hold!: ReturnType<Storage['hold']>;
    const { client, wire } = start(disk, (storage) => {
      hold = storage.hold((c) => c.op === 'get' && c.key === `${MAP}:K`);
    });
    const map = client.getORMap<string, string>(MAP);
    await settle();
    wire.onSend = (frame) => {
      // The server answers as soon as it is asked.
      if (frame.type === 'ORMAP_SYNC_INIT') setImmediate(() => resync(wire));
    };
    wire.admit();
    await settle(8);
    const early = wire.inits();
    hold.open();
    await settle(12);
    expect(wire.inits()).toEqual([MAP]);
    expect(allValues(map)).toEqual([]);
    expect([...disk.kv.keys()]).toEqual([]);
    expect(tombstonesOf(disk)).toEqual([]);
    expect(early).toEqual([]);
  });

  test('the init waits for the held-map snapshot of its connection, and the epoch of a quick equal root is confirmed', async () => {
    const { disk } = seeded();
    const { client, wire, storage } = start(disk);
    client.getMap('l');
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    const hold = storage.hold((c) => c.op === 'getAllMetaKeys');
    wire.onSend = (frame) => {
      if (frame.type !== 'ORMAP_SYNC_INIT') return;
      wire.say({
        type: 'ORMAP_SYNC_RESP_ROOT',
        payload: { mapName: MAP, rootHash: map.getMerkleTree().getRootHash(), coveringEpoch: 5 },
      });
    };
    wire.admit();
    await hold.reached;
    await settle();
    expect(wire.of('SYNC_INIT')).toHaveLength(1);
    const early = wire.inits();
    hold.open();
    await settle(8);
    expect(wire.inits()).toEqual([MAP]);
    expect(wire.of('CLIENT_APPLY_ACK').map((frame) => frame.cursor)).toEqual([5]);
    expect(early).toEqual([]);
  });

  test.each([false, true])(
    'REPLACE finds the lists in the store and leaves what is not the map: held set unknown %s',
    async (isUnknown) => {
      errorLines();
      const { disk } = seeded();
      const lwwRecord = { value: 'lww', timestamp: stored('x').timestamp };
      const longer = [stored('longer')];
      disk.kv.set(`${MAP}:record`, lwwRecord);
      disk.kv.set(`${MAP}:x:k`, longer);
      disk.meta.set(`__sys__:${MAP}:x:ormap`, 1);
      const { client, wire, storage } = start(disk);
      const map = client.getORMap<string, string>(MAP);
      await settle(8);
      // Stored since by another tab.
      disk.kv.set(`${MAP}:ghost`, [stored('ghost')]);
      let failOnce = isUnknown;
      storage.gate = (call) => {
        if (failOnce && call.op === 'getAllMetaKeys') {
          failOnce = false;
          throw new Error('no listing');
        }
      };
      wire.admit();
      await settle(8);
      expect(wire.inits()).toContain(MAP);
      resync(wire);
      await settle(8);
      expect(allValues(map)).toEqual([]);
      expect(Object.fromEntries(disk.kv)).toEqual({
        [`${MAP}:record`]: lwwRecord,
        [`${MAP}:x:k`]: longer,
      });
      // Now empty, the map pulls the snapshot.
      expect(wire.of('ORMAP_MERKLE_REQ_BUCKET').map((f) => f.payload)).toEqual([
        { mapName: MAP, path: '' },
      ]);
    },
  );

  test('a storage call of REPLACE that fails: memory stays whole, and disk equals it after the next run', async () => {
    errorLines();
    let aborted = 0;
    for (let failing = 0; failing < 9; failing++) {
      const { disk } = seeded();
      const { client, wire, storage } = start(disk);
      const map = client.getORMap<string, string>(MAP);
      await settle(8);
      wire.admit();
      await settle(8);
      const shown = allValues(map);
      const root = map.getMerkleTree().getRootHash();
      let calls = 0;
      let isFailing = true;
      storage.gate = (call) => {
        if (call.op === 'get' || call.key === 'lastSyncTimestamp') return;
        if (isFailing && calls++ === failing) throw new Error('the storage failed');
      };
      resync(wire);
      await settle(8);
      if (wire.of('ORMAP_MERKLE_REQ_BUCKET').length > 0) continue;
      aborted++;
      expect(allValues(map)).toEqual(shown);
      expect(map.getMerkleTree().getRootHash()).toBe(root);
      isFailing = false;
      map.add('Other', 'v');
      await settle(8);
      expectStoredAsShown(disk, map);
    }
    // Two listings, one bucket, two lists, the tombstone set.
    expect(aborted).toBe(6);
  });

  test('an entry unreadable at the load and readable at the reset is stored again; one still unreadable is left', async () => {
    errorLines();
    const { disk, last } = seeded();
    const unreadable = new Set([`${MAP}:K`, `${MAP}:Z`]);
    const { client, wire } = start(disk, (storage) => {
      storage.gate = (call) => {
        if (call.op === 'get' && unreadable.has(call.key)) throw new Error('unreadable');
      };
    });
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    wire.admit();
    await settle(8);
    expect(wire.inits()).toEqual([MAP]);
    unreadable.delete(`${MAP}:K`);
    resync(wire);
    await settle(8);
    expect(disk.kv.has(`${MAP}:K`)).toBe(false);
    map.add('K', 'new');
    map.add('Z', 'new');
    await settle(8);
    expect(listOf(disk, 'K')).toEqual(['new']);
    expect(disk.kv.get(`${MAP}:Z`)).toEqual([last]);
    expect(map.get('Z')).toEqual(['new']);
  });
});

describe('a full resync beside other storage calls', () => {
  const resync = (wire: Wire) =>
    wire.say({
      type: 'ORMAP_SYNC_RESP_ROOT',
      payload: { mapName: MAP, rootHash: 99, coveringEpoch: 3, fullResync: true },
    });

  test('it waits for a running payment, whose list its listing would miss', async () => {
    const { disk } = seeded();
    const { client, wire, storage, engine } = start(disk);
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    // Like an encryption that takes its time: the store has the call only afterwards.
    let encrypted!: () => void;
    const encrypting = new Promise<void>((next) => (encrypted = next));
    const put = storage.put;
    storage.put = async (key, value) => {
      await encrypting;
      return put(key, value);
    };
    void engine.applyServerEvent(MAP, 'OR_ADD', 'Late', undefined, served('late'));
    await settle();
    wire.admit();
    await settle(8);
    expect(wire.inits()).toEqual([MAP]);
    resync(wire);
    await settle(8);
    encrypted();
    await settle(8);
    expect(allValues(map)).toEqual([]);
    expect([...disk.kv.keys()]).toEqual([]);
  });

  test('a list it cannot read keeps the tombstones that suppress its records', async () => {
    errorLines();
    // A crash between the tombstone set and the list left the removed record listed.
    const { disk, doomed } = seeded();
    disk.meta.set(T_KEY, [...tombstonesOf(disk), doomed.tag]);
    let isUnreadable = false;
    const first = start(disk, (storage) => {
      storage.gate = (call) => {
        if (isUnreadable && call.op === 'get' && call.key === `${MAP}:K`) throw new Error('no');
      };
    });
    first.client.getORMap<string, string>(MAP);
    await settle(8);
    first.wire.admit();
    await settle(8);
    isUnreadable = true;
    resync(first.wire);
    await settle(8);
    expect(disk.kv.has(`${MAP}:Z`)).toBe(false);
    first.client.getORMap<string, string>(MAP).remove('K', 'old');
    await settle();
    await kill(first);

    const { client } = start(disk);
    const map = client.getORMap<string, string>(MAP);
    const seen = watch(map);
    await settle(8);
    expect(map.get('K')).toEqual(['old']);
    expect(seen).not.toContain('doomed');
  });
});

describe('a full resync and a pending add whose tombstone is stored', () => {
  /** The add of `x` was applied and its ack lost; the walk then brought its tombstone. */
  function pendingAndRemoved() {
    const { disk } = seeded();
    const orRecord = stored('x');
    const { timestamp } = orRecord;
    disk.rows.set(1, { id: 1, mapName: MAP, opType: 'OR_ADD', key: 'K', orRecord, timestamp });
    disk.nextId = 2;
    disk.meta.set(T_KEY, [...tombstonesOf(disk), orRecord.tag]);
    return { disk, tag: orRecord.tag };
  }
  const resync = (wire: Wire) =>
    wire.say({
      type: 'ORMAP_SYNC_RESP_ROOT',
      payload: { mapName: MAP, rootHash: 99, coveringEpoch: 3, fullResync: true },
    });

  test('the init waits for the op log, so that the resync knows the add: it stays removed', async () => {
    const { disk, tag } = pendingAndRemoved();
    let hold!: ReturnType<Storage['hold']>;
    const { client, wire } = start(disk, (storage) => {
      hold = storage.hold((c) => c.op === 'getPendingOps');
    });
    client.getMap('l');
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    wire.onSend = (frame) => {
      if (frame.type === 'ORMAP_SYNC_INIT') setImmediate(() => resync(wire));
    };
    wire.admit();
    await settle(8);
    expect(wire.of('SYNC_INIT')).toHaveLength(1);
    const early = wire.inits();
    hold.open();
    await settle(12);
    expect(wire.inits()).toEqual([MAP]);
    expect(allValues(map)).toEqual([]);
    expect(map.isTombstoned(tag)).toBe(true);
    expect(tombstonesOf(disk)).toEqual([tag]);
    expect(early).toEqual([]);
  });

  test('an op log that cannot be read does not keep the init back', async () => {
    errorLines();
    const { disk } = seeded();
    const { client, wire } = start(disk, (storage) => {
      storage.gate = (call) => {
        if (call.op === 'getPendingOps') throw new Error('unreadable');
      };
    });
    client.getORMap<string, string>(MAP);
    await settle(8);
    wire.admit();
    await settle(8);
    expect(wire.inits()).toEqual([MAP]);
  });

  test('a crash right after the resync wrote the tombstone set: the add stays removed', async () => {
    const { disk, tag } = pendingAndRemoved();
    const first = start(disk);
    first.client.getORMap<string, string>(MAP);
    await settle(8);
    first.wire.admit();
    await settle(8);
    let hasWritten = false;
    first.storage.gate = (call) => {
      if (hasWritten) first.storage.cut();
      if (call.op === 'setMeta' && call.key === T_KEY) hasWritten = true;
    };
    resync(first.wire);
    await settle(8);
    expect(hasWritten).toBe(true);
    expect(disk.kv.has(`${MAP}:K`)).toBe(false);
    await kill(first);

    const { client } = start(disk);
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    expect(allValues(map)).toEqual([]);
    expect(tombstonesOf(disk)).toEqual([tag]);
  });
});

describe('a value removed elsewhere, on a device that was never forgotten', () => {
  /** Serves every frame the client sends; `ops` says what happens to its batches. */
  function serving(model: ServerModel, wire: Wire) {
    let cursor = 0;
    let taken = 0;
    const pump = async (ops: 'answered' | 'ack lost' | 'refused') => {
      for (let idle = 0; idle < 3; idle++) {
        await settle(4);
        for (; taken < wire.sent.length; taken++, idle = 0) {
          const frame = wire.sent[taken];
          if (frame.type === 'OP_BATCH' && ops !== 'refused') {
            for (const op of frame.payload.ops) model.apply(op);
            const ids = frame.payload.ops.map((op: Frame) => op.id);
            if (ops === 'answered' && ids.length > 0) wire.accept(...ids);
          }
          if (frame.type === 'ORMAP_SYNC_INIT') {
            wire.say(model.init(frame, frame.claimedEpoch < cursor));
          }
          if (frame.type === 'ORMAP_MERKLE_REQ_BUCKET') {
            const answer = model.walk(frame);
            if (answer) wire.say(answer);
          }
          if (frame.type === 'ORMAP_PUSH_DIFF') model.push(frame);
          if (frame.type === 'CLIENT_APPLY_ACK') cursor = Math.max(cursor, frame.cursor);
          await settle();
        }
      }
    };
    return {
      connect: async (ops: 'answered' | 'ack lost' | 'refused') => {
        taken = wire.sent.length;
        model.newConnection();
        wire.admit();
        await pump(ops);
        wire.lose();
        await settle();
      },
      confirmed: () => cursor,
      resumeAt: (epoch: number) => (cursor = epoch),
    };
  }

  test.each<['ack lost' | 'refused', string]>([
    ['ack lost', 'its add was applied and the ack lost'],
    ['refused', 'a walk pushed it while its commit ran, and the op arrives after the prune'],
  ])('%s: it stays removed, here and on the server (%s)', async (firstTime) => {
    const model = new ServerModel();
    const disk = new Disk();
    const first = start(disk);
    const map = first.client.getORMap<string, string>(MAP);
    await settle(8);
    let tag = '';
    const add = () => void ({ tag } = map.add('K', 'x'));
    const commit = first.storage.hold(({ op }) => firstTime === 'refused' && op === 'commit');
    if (firstTime === 'ack lost') add();
    else {
      first.wire.onSend = ({ type }) => {
        if (type === 'ORMAP_SYNC_INIT' && !tag) add();
      };
    }
    await settle();
    const server = serving(model, first.wire);
    await server.connect(firstTime);
    commit.open();
    model.map(MAP).apply('K', model.record('other'));
    // Another device has the value, from the op or from the walk, and removes it.
    expect(model.map(MAP).get('K')).toContain('x');
    const epoch = model.tombstone(MAP, 'K', tag);
    await server.connect('refused');
    expect(map.get('K')).toEqual(['other']);
    expect(server.confirmed()).toBeGreaterThanOrEqual(epoch);
    model.prune(MAP, tag);
    await server.connect('refused');
    expect(disk.rows.size).toBe(1);
    await kill(first);

    const second = start(disk);
    const again = second.client.getORMap<string, string>(MAP);
    await settle(8);
    const seen = watch(again);
    const later = serving(model, second.wire);
    later.resumeAt(server.confirmed());
    await later.connect('answered');
    model.map(MAP).apply('K', model.record('later'));
    await later.connect('answered');
    await later.connect('answered');
    expect(values(again, 'K')).toEqual(['later', 'other']);
    expect(model.map(MAP).get('K').sort()).toEqual(['later', 'other']);
    expect(seen).not.toContain('x');
  });
});

describe('what a full resync keeps', () => {
  /** `m` as the server and the device have it, plus a value the server forgot. */
  function world() {
    const model = new ServerModel();
    const disk = new Disk();
    const known = [model.record('known'), model.record('doomed')];
    for (const record of known) model.map(MAP).apply('S', record);
    disk.seedMap(MAP, { S: known, Stale: [stored('stale')] }, { S: ['old-tag'] }, bucketKeyOf);
    return { model, disk };
  }

  /** Answers the walk; ops are left to the test. */
  const walks = (wire: Wire, model: ServerModel) => {
    wire.onSend = (frame) => {
      if (frame.type !== 'ORMAP_MERKLE_REQ_BUCKET') return;
      const answer = model.walk(frame);
      if (answer) setImmediate(() => wire.say(answer));
    };
  };

  // Before the root, and at each call of the reset: two listings, a bucket, two reads
  // and two removes of lists, the tombstone set.
  test.each([-1, 0, 1, 2, 3, 4, 5, 6, 7])(
    'whatever came after the init and every pending op, made at call %i of the reset',
    async (at) => {
      const { model, disk } = world();
      const { client, wire, storage, engine } = start(disk);
      const map = client.getORMap<string, string>(MAP);
      await settle(8);
      walks(wire, model);
      // Offline writes: C is applied after the snapshot, D is never answered.
      map.add('C', 'c-early');
      map.add('C2', 'c-late');
      map.add('D', 'offline');
      await settle();
      // Made before the init, and it waits for capacity until the resync is over.
      let releaseW!: () => void;
      jest
        .spyOn(engine.backpressureController, 'checkBackpressure')
        .mockReturnValueOnce(new Promise<void>((next) => (releaseW = next)));
      map.add('W', 'waits');
      await settle();

      wire.admit();
      await settle(8);
      const [init] = wire.of('ORMAP_SYNC_INIT');
      const root = model.init(init, true);
      const op = (key: string, opType = 'OR_ADD') =>
        wire.ops().find((sent) => sent.key === key && sent.opType === opType);
      const applyAndAccept = (sent: Frame) => {
        model.apply(sent);
        wire.accept(sent.id);
      };
      applyAndAccept(op('C'));
      await settle();

      const act = async () => {
        applyAndAccept(op('C2'));
        map.add('A', 'local');
        const [removed] = map.remove('S', 'doomed');
        expect(removed).toBeDefined();
        const event = model.record('event');
        model.map(MAP).apply('B', event);
        wire.event('OR_ADD', MAP, 'B', { orRecord: event });
        map.add('D2', 'pending');
        await settle();
      };
      let calls = 0;
      let reachedAt!: () => void;
      let goOn!: () => void;
      const reached = new Promise<void>((next) => (reachedAt = next));
      const held = new Promise<void>((next) => (goOn = next));
      if (at < 0) await act();
      else {
        const isOfReset = (c: StorageCall) =>
          c.op !== 'commit' && c.op !== 'deleteOps' && c.key !== 'lastSyncTimestamp';
        storage.gate = async (call) => {
          if (isOfReset(call) && calls++ === at) {
            reachedAt();
            await held;
          }
        };
      }
      wire.say(root);
      if (at >= 0) {
        await reached;
        // Not awaited to their commits: those wait behind the held call.
        await act();
        goOn();
        await settle(8);
      }
      // The server applies them now, after its snapshot, and says so.
      for (const sent of [op('A'), op('S', 'OR_REMOVE')]) if (sent) applyAndAccept(sent);
      await settle(12);
      releaseW();
      await settle(12);

      const expected = {
        A: ['local'],
        B: ['event'],
        C: ['c-early'],
        C2: ['c-late'],
        D: ['offline'],
        D2: ['pending'],
        S: ['known'],
        W: ['waits'],
      };
      expect(
        Object.fromEntries(
          map
            .allKeys()
            .sort()
            .map((key) => [key, map.get(key)]),
        ),
      ).toEqual(expected);
      expect(map.getTombstones()).not.toContain('old-tag');
      expectStoredAsShown(disk, map);
    },
  );

  test('an offline add stamped before the boundary whose first send the transport refuses is kept, sent and applied', async () => {
    const { model, disk } = world();
    const { client, wire } = start(disk);
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    const { tag, timestamp } = map.add('X', 'offline');
    await settle();
    walks(wire, model);
    const walk = wire.onSend;
    let refused = 0;
    wire.onSend = (frame) => {
      if (frame.type === 'OP_BATCH' && frame.payload.ops.length > 0 && refused++ === 0) {
        throw new Error('the buffer is full');
      }
      walk(frame);
    };
    wire.admit();
    await settle(8);
    expect(refused).toBe(1);
    const root = model.init(wire.of('ORMAP_SYNC_INIT')[0], true);
    expect(HLC.compare(timestamp, root.payload.timestamp)).toBeLessThan(0);
    wire.say(root);
    await settle(12);
    expect(map.get('X')).toEqual(['offline']);
    expect(map.get('Stale')).toEqual([]);
    expect([...disk.rows.values()].map((row) => row.key)).toEqual(['X']);
    expect(listOf(disk, 'X')).toEqual(['offline']);

    await jest.advanceTimersByTimeAsync(11_000);
    await settle();
    const [sent] = wire.ops();
    expect(sent.orRecord.tag).toBe(tag);
    model.apply(sent);
    wire.accept(sent.id);
    await settle();
    expect(model.map(MAP).get('X')).toEqual(['offline']);
    expect(map.get('X')).toEqual(['offline']);
    expect(disk.rows.size).toBe(0);
  });

  test.each(['over HTTP', 'after an init that could not be handed over'])(
    '%s, 1 000 writes leave no note',
    async (how) => {
      const { disk } = world();
      const { client, wire, engine } = start(disk, (_storage, w) => {
        if (how === 'over HTTP') w.transport = 'http';
        else {
          w.onSend = (frame) => {
            if (frame.type === 'ORMAP_SYNC_INIT') throw new Error('refused');
          };
        }
      });
      const map = client.getORMap<string, string>(MAP);
      await settle(8);
      wire.admit();
      await settle(8);
      for (let i = 0; i < 1_000; i++) map.add(`k${i}`, 'v');
      await settle();
      expect(disk.rows.size).toBe(1_000);
      expect(engine.orMapStorage.states.get(MAP).since).toBeUndefined();
    },
  );

  test('the note ends with a root that is no full resync, and with the connection', async () => {
    const { model, disk } = world();
    const { client, wire, engine } = start(disk);
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    const since = () => engine.orMapStorage.states.get(MAP).since;
    wire.admit();
    await settle(8);
    map.add('A', 'a');
    expect(since().size).toBe(1);
    wire.say(model.init(wire.of('ORMAP_SYNC_INIT')[0], false));
    await settle();
    expect(since()).toBeUndefined();
    wire.lose();
    wire.admit();
    await settle(8);
    expect(since().size).toBe(1); // the pending add
    wire.lose();
    expect(since()).toBeUndefined();
  });
});

describe('one instance, one load', () => {
  test('getORMap returns the instance the sync start opened, with what the server gave it', async () => {
    const { disk } = seeded();
    const { client, wire } = start(disk);
    await settle();
    wire.admit();
    await settle(8);
    wire.event('OR_ADD', MAP, 'K', { orRecord: served('served') });
    await settle();
    const map = client.getORMap<string, string>(MAP);
    expect(values(map, 'K')).toEqual(['doomed', 'old', 'served']);
    wire.event('OR_ADD', MAP, 'K', { orRecord: served('later') });
    await settle();
    expect(map.get('K')).toContain('later');
  });

  /** Rows of an earlier session, entries included unless told otherwise. */
  function seedOps(disk: Disk, name: string, records: Record<string, ORMapRecord<string>>): void {
    for (const [key, orRecord] of Object.entries(records)) {
      const id = disk.nextId++;
      const { timestamp } = orRecord;
      disk.rows.set(id, { id, mapName: name, opType: 'OR_ADD', key, orRecord, timestamp });
    }
  }

  test('loaded OR rows that name an open LWW map: it stays, its events apply, the rows are sent', async () => {
    const disk = new Disk();
    seedOps(disk, 'l', { k: stored('or') });
    const { client, wire, engine } = start(disk);
    const lww = client.getMap<string, string>('l');
    await settle();
    expect(engine.maps.get('l')).toBe(lww);
    wire.admit();
    await settle(8);
    wire.say({
      type: 'SERVER_EVENT',
      payload: { mapName: 'l', eventType: 'PUT', key: 'a', record: served('from the server') },
    });
    await settle();
    expect(engine.maps.get('l')).toBeInstanceOf(LWWMap);
    expect(lww.get('a')).toBe('from the server');
    expect(wire.ops().map((op) => op.key)).toEqual(['k']);
  });

  test('50 maps opened by loaded rows share one listing of each kind, and one that hangs holds up no other', async () => {
    const disk = new Disk();
    const names = Array.from({ length: 50 }, (_, i) => `map${i}`);
    for (const name of names) {
      disk.seedMap(name, { a: [stored('a')], b: [stored('b')] });
      seedOps(disk, name, { c: stored('c') });
    }
    const { client, storage } = start(disk, (s) => {
      s.hold((c) => c.op === 'get' && c.key === 'map0:a');
    });
    await settle(8);
    const count = (op: string) => storage.calls.filter((call) => call.op === op);
    expect(count('getAllKeys')).toHaveLength(1);
    expect(count('getAllMetaKeys')).toHaveLength(1);
    const reads = count('get').map((call) => call.key);
    expect(new Set(reads).size).toBe(reads.length);
    // Both keys of every map but the one that hangs at its first.
    expect(reads).toHaveLength(99);
    for (const name of names.slice(1)) {
      expect(allValues(client.getORMap<string, string>(name))).toEqual(['a', 'b', 'c']);
      expect(listOf(disk, 'c', name)).toEqual(['c']);
    }
  });
});

describe('what a write costs', () => {
  test('1 000 adds and 100 removes with nothing owed make one storage call each, with the entries of the write', async () => {
    const { disk } = seeded();
    const { client, storage } = start(disk, undefined, { backpressure: { maxPendingOps: 5_000 } });
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    const from = storage.calls.length;
    for (let i = 0; i < 1_000; i++) map.add(`k${i}`, 'v');
    await settle();
    for (let i = 0; i < 100; i++) map.remove(`k${i}`, 'v');
    await settle(8);
    const calls = storage.calls.slice(from);
    expect(calls.map((call) => call.op)).toEqual(Array(1_100).fill('commit'));
    const keysOf = (call: StorageCall) => (call.value as Array<{ key: string }>).map((m) => m.key);
    expect(keysOf(calls[0])).toEqual([`__sys__:${MAP}:ormap`, `${MAP}:k0`]);
    // The adds that were committed before the first returned bring the marker too.
    for (let i = 1; i < 1_000; i++) expect(keysOf(calls[i])).toContain(`${MAP}:k${i}`);
    for (let i = 0; i < 100; i++) {
      expect(keysOf(calls[1_000 + i])).toEqual([`${MAP}:k${i}`, T_KEY, bucketKeyOf(`k${i}`)]);
    }
    expectStoredAsShown(disk, map);
  });

  test('an add that waited for capacity while a server record of its key arrived stores both', async () => {
    const disk = new Disk();
    const { client, wire } = start(disk, undefined, {
      backpressure: { maxPendingOps: 1, strategy: 'pause' },
    });
    const map = client.getORMap<string, string>(MAP);
    await settle(8);
    wire.admit();
    await settle(8);
    map.add('First', 'v');
    await settle();
    map.add('K', 'mine');
    await settle();
    expect(disk.rows.size).toBe(1);
    wire.event('OR_ADD', MAP, 'K', { orRecord: served('served') });
    await settle();
    wire.accept(1);
    await settle();
    expect([...disk.rows.values()].map((row) => row.key)).toEqual(['K']);
    expect(listOf(disk, 'K')).toEqual(['mine', 'served']);
  });

  test('a start with 100 pending ops whose entries are stored writes nothing', async () => {
    const disk = new Disk();
    const first = start(disk);
    const map = first.client.getORMap<string, string>(MAP);
    await settle(8);
    for (let i = 0; i < 80; i++) map.add(`k${i}`, 'v');
    await settle();
    // Among them an add and a remove of one tag.
    for (let i = 0; i < 20; i++) map.remove(`k${i}`, 'v');
    await settle(8);
    await kill(first);
    expect(disk.rows.size).toBe(100);
    for (const order of ['the op log', 'the map']) {
      const later = order === 'the map' ? 'getPendingOps' : 'getAllKeys';
      let hold!: ReturnType<Storage['hold']>;
      const second = start(disk, (storage) => {
        hold = storage.hold((c) => c.op === later);
      });
      const again = second.client.getORMap<string, string>(MAP);
      await settle(8);
      hold.open();
      await settle(8);
      expect(allValues(again)).toHaveLength(60);
      expect(second.engine.getPendingOpsCount()).toBe(100);
      expect(second.storage.entryWrites()).toEqual([]);
      await kill(second);
    }
  });

  test("a second client whose read of a list is older than the first one's acknowledged add does not write that list", async () => {
    const disk = new Disk();
    const first = start(disk);
    const map = first.client.getORMap<string, string>(MAP);
    await settle(8);
    map.add('K', 'pending');
    await settle();
    let hold!: ReturnType<Storage['hold']>;
    const second = start(disk, (storage) => {
      hold = storage.hold((c) => c.op === 'get' && c.key === `${MAP}:K`);
    });
    await hold.reached;
    first.wire.admit();
    await settle();
    map.add('K', 'acknowledged');
    await settle();
    first.wire.accept(2);
    await settle();
    expect([...disk.rows.keys()]).toEqual([1]);
    hold.open();
    await settle(8);
    expect(values(second.client.getORMap<string, string>(MAP), 'K')).toEqual(['pending']);
    expect(second.storage.entryWrites()).toEqual([]);
    expect(listOf(disk, 'K')).toEqual(['acknowledged', 'pending']);
  });
});
