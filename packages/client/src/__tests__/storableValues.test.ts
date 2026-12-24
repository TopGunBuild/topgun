/**
 * What a client does with a value an app writes (TG-VAL-001): the record, the screen, the
 * storage and the wire hold the same copy, or the write throws and leaves no trace. What
 * the copy looks like is `core/src/__tests__/storable.test.ts`.
 */
import { createContext, runInContext } from 'node:vm';
import { Predicates } from '@topgunbuild/core';
import type { IStorageAdapter, OpLogEntry, StorageMutation } from '../IStorageAdapter';
import type { ChangeEvent } from '../ChangeTracker';
import type { QueryFilter } from '../QueryHandle';
import { TopGunClient } from '../TopGunClient';
import { Wire, settle } from './helpers/orMapHarness';

jest.mock('../connection/NullConnectionProvider', () => ({
  get NullConnectionProvider() {
    return jest.requireActual('./helpers/orMapHarness').Wire;
  },
}));

type Row = Record<string, unknown>;
const MAP = 'm';

/** Keeps what it is given and copies nothing, so a shared object shows. */
class ReferenceStorage implements IStorageAdapter {
  readonly kv = new Map<string, unknown>();
  readonly meta = new Map<string, unknown>([['__sys__:ormapBackfillDone', true]]);
  readonly rows = new Map<number, OpLogEntry>();
  commits = 0;
  private lastId = 0;

  initialize = async () => undefined;
  close = async () => undefined;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- stored values have any shape
  get = async (key: string): Promise<any> => this.kv.get(key);
  put = async (key: string, value: unknown) => void this.kv.set(key, value);
  remove = async (key: string) => void this.kv.delete(key);
  getMeta = async (key: string) => this.meta.get(key);
  setMeta = async (key: string, value: unknown) => void this.meta.set(key, value);
  batchPut = async (entries: Map<string, unknown>) =>
    entries.forEach((value, key) => this.kv.set(key, value));
  getAllKeys = async () => [...this.kv.keys()];
  getAllMetaKeys = async () => [...this.meta.keys()];
  getPendingOps = async () => [...this.rows.values()];
  deleteOp = async (id: number) => void this.rows.delete(id);
  appendOpLog = (op: Omit<OpLogEntry, 'id'>) => this.commitWrite([], op);
  commitWrite = async (mutations: StorageMutation[], op: Omit<OpLogEntry, 'id'>) => {
    this.commits++;
    for (const m of mutations) {
      const target = m.store === 'meta' ? this.meta : this.kv;
      if (m.type === 'remove') target.delete(m.key);
      else target.set(m.key, m.value);
    }
    const id = ++this.lastId;
    this.rows.set(id, { ...op, id } as OpLogEntry);
    return id;
  };
}

const clients: TopGunClient[] = [];
afterEach(async () => {
  for (const client of clients.splice(0)) await client.close();
});

async function start() {
  const wire = new Wire();
  Wire.next = wire;
  const storage = new ReferenceStorage();
  const client = new TopGunClient({ nodeId: 'device', storage });
  clients.push(client);
  await settle();
  return { client, wire, storage };
}

describe('a refused value', () => {
  const place = 'profile.tags[0]';
  /** The value, and its type in the message. */
  const refused: [string, unknown, string][] = [
    ['a Map', new Map([['a', 1]]), 'a Map'],
    ['a Map of another realm', runInContext('new Map()', createContext({})), 'a Map'],
    ['a Set', new Set([1]), 'a Set'],
    ['a RegExp', /a/, 'a RegExp'],
    ['an Error', new Error('x'), 'an Error'],
    ['a Float32Array', new Float32Array(2), 'a Float32Array'],
    ['a DataView', new DataView(new ArrayBuffer(1)), 'a DataView'],
    ['a Promise', Promise.resolve(1), 'a Promise'],
    ['a Blob', new Blob(['x']), 'a Blob'],
    ['a function', () => 1, 'a Function'],
    ['a symbol', Symbol('s'), 'a Symbol'],
    ['a bigint of 2^53', 2n ** 53n, 'a BigInt'],
    ['a bigint of 2^70', 2n ** 70n, 'a BigInt'],
    ['an invalid Date', new Date(NaN), 'an invalid Date'],
    ['a toJSON that gives null', { toJSON: () => null }, 'toJSON()'],
  ];

  const messageOf = async (call: () => unknown): Promise<string> => {
    let error: unknown;
    try {
      await call();
    } catch (caught) {
      error = caught;
    }
    expect(error).toBeInstanceOf(TypeError);
    return (error as TypeError).message;
  };

  it.each(refused)('%s: every way in names its place and type', async (_name, value, type) => {
    const { client, wire, storage } = await start();
    wire.admit();
    const map = client.getMap<string, unknown>(MAP);
    const list = client.getORMap<string, unknown>('list');
    await settle();
    const heard = jest.fn();
    map.subscribe(heard);
    list.subscribe(heard);
    const state = () => [
      map.size,
      map.getMerkleTree().getRootHash(),
      list.size,
      list.getMerkleTree().getRootHash(),
      storage.commits,
      client.getPendingOpsCount(),
      wire.sent.length,
    ];
    const before = state();
    const given = { profile: { tags: [value] } };
    const where = { profile: { tags: [value] } };

    for (const write of [
      () => map.set('k', given),
      () => list.add('k', given),
      () => client.topic('t').publish(given),
    ]) {
      // Thrown by the call itself, not by a promise it returns.
      expect(write).toThrow(TypeError);
      const message = await messageOf(write);
      expect(message).toContain(type);
      expect(message).toContain(`at "${place}"`);
    }
    expect(() => client.query(MAP, { where })).toThrow(TypeError);
    expect(() => client.hybridQuery(MAP, { where })).toThrow(TypeError);
    for (const query of [
      () => client.query(MAP, { where }),
      () => client.hybridQuery(MAP, { where }),
      () => client.queryOnce(MAP, { where }),
      () => client.queryOncePaged(MAP, { where }),
    ]) {
      const message = await messageOf(query);
      expect(message).toContain('Cannot use ');
      expect(message).toContain(type);
      expect(message).toContain(`in a query at "where.${place}"`);
    }

    await settle();
    expect(state()).toEqual(before);
    expect(heard).not.toHaveBeenCalled();
    expect(map.get('k')).toBeUndefined();
  });

  it('a value of a predicate is named by its place too', async () => {
    const { client } = await start();
    expect(() =>
      client.query(MAP, { predicate: Predicates.equal('tags', new Map()) as never }),
    ).toThrow('Cannot use a Map in a query at "predicate.value".');
  });

  it('a refused bigint does not keep a later write from being sent', async () => {
    const { client, wire } = await start();
    wire.admit();
    const map = client.getMap<string, unknown>(MAP);
    expect(() => map.set('big', { n: 2n ** 70n })).toThrow(TypeError);
    map.set('plain', { n: 1 });
    await settle();
    expect(wire.ops().map((op) => op.key)).toEqual(['plain']);
  });
});

describe('a stored value', () => {
  const date = new Date('2026-12-22T10:00:00.000Z');
  const later = new Date('2026-12-22T11:00:00.000Z');
  const make = () => ({ at: date, list: [{ n: 1 }], bytes: new Uint8Array([1, 2]) });
  const kept = { at: date.toISOString(), list: [{ n: 1 }], bytes: new Uint8Array([1, 2]) };

  /** A frame decoded in Node holds bytes as a `Buffer`. */
  const received = (value: Row) => ({ ...value, bytes: new Uint8Array(value.bytes as Uint8Array) });

  it('is the same copy in the record, the listener, a live query, the storage and the op', async () => {
    const { client, wire, storage } = await start();
    const map = client.getMap<string, Row>(MAP);
    const query = client.query<Row>(MAP, {});
    const changes: ChangeEvent<Row>[] = [];
    query.subscribe(() => undefined);
    query.onDelta((all) => changes.push(...all));
    await settle();
    const heard: unknown[] = [];
    map.subscribe(() => heard.push(map.get('k')));
    const everywhere = () => [
      map.get('k'),
      (storage.kv.get(`${MAP}:k`) as { value: unknown }).value,
      ([...storage.rows.values()][0] as unknown as { record: { value: unknown } }).record.value,
    ];

    const given = make();
    const record = map.set('k', given);
    expect(record.value).toStrictEqual(kept);
    expect(heard).toEqual([record.value]);
    await settle();
    for (const value of everywhere()) expect(value).toStrictEqual(kept);
    expect(query.getSnapshot()).toEqual([{ ...kept, _key: 'k' }]);
    // One object between two writes: a memoised row of a list does not render again.
    expect(map.get('k')).toBe(map.get('k'));

    // The app goes on with its own object, and writes nothing.
    (given as Row).title = 'new';
    given.list[0].n = 99;
    given.bytes[0] = 99;
    for (const value of everywhere()) expect(value).toStrictEqual(kept);
    wire.admit();
    await settle();
    expect(wire.ops().map((op) => received(op.record.value))).toEqual([kept]);
    expect(query.getSnapshot()).toEqual([{ ...kept, _key: 'k' }]);

    await new Promise((resolve) => setTimeout(resolve, 20));
    changes.length = 0;
    map.set('k', { ...make(), at: later });
    // A live query tells its changes on a timer.
    for (let i = 0; i < 100 && changes.length === 0; i++) {
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    expect(changes).toMatchObject([
      { type: 'update', key: 'k', value: { at: later.toISOString() } },
    ]);
  });

  it('is the same copy for an OR-Map', async () => {
    const { client, wire, storage } = await start();
    const list = client.getORMap<string, Row>('list');
    await settle();
    const given = make();
    const record = list.add('k', given);
    expect(record.value).toStrictEqual(kept);
    await settle();
    given.list[0].n = 99;
    given.bytes[0] = 99;
    expect(list.get('k')).toStrictEqual([kept]);
    expect(list.get('k')[0]).toBe(list.get('k')[0]);
    expect(storage.kv.get('list:k')).toMatchObject([{ value: kept }]);
    expect([...storage.rows.values()]).toMatchObject([{ orRecord: { value: kept } }]);
    wire.admit();
    await settle();
    expect(wire.ops().map((op) => received(op.orRecord.value))).toEqual([kept]);
  });

  it('is what a topic sends', async () => {
    const { client, wire } = await start();
    const message = { at: date, n: 1 };
    client.topic('t').publish(message);
    // The message waits for the connection, and the app goes on with its object.
    message.n = 2;
    wire.admit();
    await settle();
    expect(wire.of('TOPIC_PUB').map((frame) => frame.payload.data)).toEqual([
      { at: kept.at, n: 1 },
    ]);
  });
});

describe('dates in a query', () => {
  const dates = [3, 1, 2].map((hour) => new Date(Date.UTC(2026, 11, 22, hour)));
  const [third, first, second] = dates;
  const same = (date: Date) => new Date(date);
  /** `c` is the first in time and `a` the last, so an order by key is another one. */
  const rows: [string, Date][] = [
    ['a', third],
    ['c', first],
    ['b', second],
  ];

  const filters: [string, QueryFilter, string[]][] = [
    ['where', { where: { at: same(second) } }, ['b']],
    ['greaterThan', { predicate: Predicates.greaterThan('at', same(first)) }, ['b', 'a']],
    ['between', { predicate: Predicates.between('at', same(first), same(second)) }, ['c', 'b']],
    ['isIn', { predicate: Predicates.isIn('at', [same(first), same(third)]) }, ['c', 'a']],
    ['only a sort', {}, ['c', 'b', 'a']],
  ];

  const keysOf = (results: { _key: string }[]) => results.map((row) => row._key);

  it.each(filters)('%s: rows of the storage, and own writes', async (_name, filter, expected) => {
    const { client } = await start();
    const map = client.getMap<string, Row>(MAP);
    const query = { ...filter, sort: { at: 'asc' as const } };
    const live = client.query<Row>(MAP, query);
    live.subscribe(() => undefined);
    await settle();
    for (const [key, at] of rows) map.set(key, { at });
    await settle();
    expect(keysOf(live.getSnapshot())).toEqual(expected);

    // Its first list is what the storage holds.
    const shown: string[][] = [];
    client.query<Row>(MAP, query).subscribe((results) => shown.push(keysOf(results)));
    await settle();
    expect(shown.pop()).toEqual(expected);
    // Without a server the rows come inside the error that says so.
    await expect(client.queryOnce(MAP, query, { allowLocal: true })).rejects.toMatchObject({
      localData: expected.map((_key) => ({ _key })),
    });

    const hybrid = client.hybridQuery<Row>(MAP, query);
    hybrid.subscribe(() => undefined);
    await settle();
    expect(keysOf(hybrid.getSnapshot())).toEqual(expected);
  });

  it('leaves the filter of the app as it was', async () => {
    const { client } = await start();
    const make = () => ({ where: { at: first }, limit: 2 });
    const filter = make();
    client.query(MAP, filter);
    client.hybridQuery(MAP, filter);
    expect(filter).toStrictEqual(make());
    expect(filter.where.at).toBe(first);
  });

  it('a field of `where` that is undefined matches no row', async () => {
    const { client } = await start();
    client.getMap<string, Row>(MAP).set('k', { owner: 'ada' });
    await settle();
    const filter = { where: { owner: undefined } };
    const live = client.query(MAP, filter);
    const hybrid = client.hybridQuery(MAP, filter);
    live.subscribe(() => undefined);
    hybrid.subscribe(() => undefined);
    await settle();
    client.getMap<string, Row>(MAP).set('own', { owner: 'bob' });
    await settle();
    expect(live.getSnapshot()).toEqual([]);
    expect(hybrid.getSnapshot()).toEqual([]);
    expect(live.getFilter()).toStrictEqual(filter);
  });

  it.each([undefined, null])('`where` with %s finds no row on the device', async (owner) => {
    const { client } = await start();
    const map = client.getMap<string, Row>(MAP);
    const write = () => {
      map.set('none', {});
      map.set('null', { owner: null });
      map.set('ada', { owner: 'ada' });
    };
    write();
    await settle();
    const live = client.query(MAP, { where: { owner } });
    const hybrid = client.hybridQuery(MAP, { where: { owner } });
    live.subscribe(() => undefined);
    hybrid.subscribe(() => undefined);
    await settle();
    write();
    await settle();
    expect([live.getSnapshot(), hybrid.getSnapshot()]).toEqual([[], []]);
  });

  it('a predicate finds a row whose whole value is 0, an empty text or false', async () => {
    const { client } = await start();
    const map = client.getMap<string, unknown>(MAP);
    for (const [key, value] of Object.entries({ zero: 0, empty: '', no: false })) {
      map.set(key, value);
    }
    map.set('gone', 1);
    map.remove('gone');
    await settle();
    const live = client.query(MAP, { predicate: Predicates.isNull('owner') });
    live.subscribe(() => undefined);
    await settle();
    expect(keysOf(live.getSnapshot() as never)).toEqual(['empty', 'no', 'zero']);
  });

  it('undefined in a list finds nothing, neither a missing field nor a null', async () => {
    const { client } = await start();
    client.getMap<string, Row>(MAP).set('none', {});
    client.getMap<string, Row>(MAP).set('null', { owner: null });
    await settle();
    const live = client.query(MAP, { predicate: Predicates.isIn('owner', [undefined]) });
    live.subscribe(() => undefined);
    await settle();
    expect(keysOf(live.getSnapshot())).toEqual([]);
  });
});
