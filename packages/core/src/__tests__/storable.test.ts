/**
 * What a map stores of a value an app writes (TG-VAL-001): what JSON would store, as a
 * copy, and a TypeError where JSON would lose data.
 */
import { createContext, runInContext } from 'node:vm';
import { HLC } from '../HLC';
import { IndexedLWWMap } from '../IndexedLWWMap';
import { IndexedORMap } from '../IndexedORMap';
import { LWWMap, valuesEqual } from '../LWWMap';
import { ORMap } from '../ORMap';
import { CompoundIndex, simpleAttribute } from '../query';
import type { Query } from '../query';
import { deserialize, serialize } from '../serializer';
import { VirtualClock } from '../testing';

const DATE = new Date('2026-12-22T10:00:00.000Z');
const ISO = '2026-12-22T10:00:00.000Z';

const newHlc = () => new HLC('n', { clockSource: new VirtualClock(1_000) });

/** What a map holds after a write of `value`. */
function stored(value: unknown): unknown {
  const map = new LWWMap<string, unknown>(newHlc());
  const record = map.set('k', value);
  expect(map.get('k')).toBe(record.value);
  return record.value;
}

const other = createContext({});
const fromOtherRealm = (code: string): unknown => runInContext(code, other);

/** Objects within objects, `levels` of them counting the outermost. */
function nested(levels: number, innermost: Record<string, unknown> = {}): Record<string, unknown> {
  let value = innermost;
  for (let i = 1; i < levels; i++) value = { a: value };
  return value;
}

/** Every object, array and buffer in a value. */
function parts(value: unknown, found = new Set<unknown>()): Set<unknown> {
  if (value === null || typeof value !== 'object') return found;
  found.add(value);
  if (value instanceof Uint8Array) found.add(value.buffer);
  else Object.values(value).forEach((item) => parts(item, found));
  return found;
}

class Point {
  #secret = 1;
  constructor(
    public x: number,
    public at: Date,
  ) {}
  length() {
    return this.x + this.#secret;
  }
}

const endless = (): unknown =>
  new Proxy({ a: 1 } as Record<string, unknown>, {
    get: () => endless(),
  });

const cycle: Record<string, unknown> = { n: 1 };
cycle.list = [cycle];

const self = { toJSON: (): unknown => self };

describe('what is stored', () => {
  it('a Date arrives as its ISO text', () => {
    expect(deserialize(serialize({ at: new Date(0), n: 1 }))).toEqual({
      at: '1970-01-01T00:00:00.000Z',
      n: 1,
    });
  });

  const rows: [string, unknown, unknown][] = [
    ['a string', 'text', 'text'],
    ['a number', 1.5, 1.5],
    ['NaN', NaN, NaN],
    ['Infinity', -Infinity, -Infinity],
    ['a boolean', false, false],
    ['a small bigint', 5n, 5],
    ['the largest bigint a number holds', 2n ** 53n - 1n, Number.MAX_SAFE_INTEGER],
    ['bytes', new Uint8Array([1, 2]), new Uint8Array([1, 2])],
    ['a Buffer', Buffer.from([1, 2]), new Uint8Array([1, 2])],
    ['an ArrayBuffer', new Uint8Array([3]).buffer, new Uint8Array([3])],
    ['bytes of another realm', fromOtherRealm('new Uint8Array([4, 5])'), new Uint8Array([4, 5])],
    [
      'an ArrayBuffer of another realm',
      fromOtherRealm('new Uint8Array([6]).buffer'),
      new Uint8Array([6]),
    ],
    ['a Date', DATE, ISO],
    ['a Date of another realm', fromOtherRealm(`new Date('${ISO}')`), ISO],
    ['a URL', new URL('https://topgun.build/a'), 'https://topgun.build/a'],
    ['an object whose toJSON gives an object', { toJSON: () => ({ at: DATE }) }, { at: ISO }],
    ['an object whose toJSON gives a Date', { toJSON: () => DATE }, ISO],
    ['an array with undefined and a hole', [1, undefined, , DATE], [1, null, null, ISO]],
    ['a plain object', { a: { b: 'c' }, gone: undefined }, { a: { b: 'c' } }],
    ['an object without a prototype', Object.assign(Object.create(null), { a: 1 }), { a: 1 }],
    ['an object of another realm', fromOtherRealm('({ a: { b: [1] } })'), { a: { b: [1] } }],
    ['a class instance', new Point(3, DATE), { x: 3, at: ISO }],
    ['a proxy', new Proxy({ a: 1 }, {}), { a: 1 }],
  ];

  it.each(rows)('%s, alone, in an object and in an array', (_name, given, expected) => {
    expect(stored(given)).toStrictEqual(expected);
    expect(stored({ v: given })).toStrictEqual({ v: expected });
    expect(stored([given])).toStrictEqual([expected]);
    expect(stored({ a: [{ v: given }] })).toStrictEqual({ a: [{ v: expected }] });
  });

  it('null, and undefined as the whole value, stay as they are', () => {
    const map = new LWWMap<string, unknown>(newHlc());
    expect(map.set('k', null).value).toBeNull();
    expect(map.set('k', undefined).value).toBeUndefined();
    expect(stored({ n: null })).toStrictEqual({ n: null });
  });

  it('shares nothing with the given value and leaves that value as it was', () => {
    const make = () => ({
      title: 't',
      l2: { l3: [{ l5: { n: 1, bytes: new Uint8Array([1, 2, 3]) } }, 'x'] },
      buffer: new Uint8Array([9]).buffer,
    });
    const given = make();
    const kept = stored(given) as ReturnType<typeof make>;

    expect(kept).toStrictEqual({ ...make(), buffer: new Uint8Array([9]) });
    expect(given).toStrictEqual(make());
    const theirs = parts(given).add(given.buffer);
    const ours = [...parts(kept)];
    // Six objects and arrays, two byte arrays and their buffers.
    expect(ours).toHaveLength(9);
    expect(ours.filter((part) => theirs.has(part))).toEqual([]);
  });

  it('copies only the bytes of a view, not the buffer it looks into', () => {
    const view = new Uint8Array(new ArrayBuffer(1_000), 10, 2);
    const kept = stored(view) as Uint8Array;
    expect(kept.buffer.byteLength).toBe(2);
  });

  it('an object that stands in two places is copied in each', () => {
    const shared = { n: 1 };
    const kept = stored({ a: shared, b: shared }) as { a: object; b: object };
    expect(kept).toEqual({ a: { n: 1 }, b: { n: 1 } });
    expect(kept.a).not.toBe(kept.b);
  });

  it('a value of 200 levels', () => {
    expect(stored(nested(200, { n: 1 }))).toEqual(nested(200, { n: 1 }));
    expect(stored(nested(199, { at: DATE }))).toEqual(nested(199, { at: ISO }));
  });

  it('two values of 200 levels are compared to the end', () => {
    expect(valuesEqual(nested(200, { n: NaN }), nested(200, { n: NaN }))).toBe(true);
    expect(valuesEqual(nested(200, { n: 1 }), nested(200, { n: 2 }))).toBe(false);
  });

  it('OR-Maps store the same', () => {
    const map = new ORMap<string, unknown>(newHlc());
    const record = map.add('k', { at: DATE });
    expect(record.value).toEqual({ at: ISO });
    expect(map.get('k')[0]).toBe(record.value);
  });
});

describe('what is refused', () => {
  class Tagged {
    get [Symbol.toStringTag]() {
      return 'Money';
    }
  }

  /** The value, its type in the message, and a part of what to write instead. */
  const refused: [string, unknown, string, string][] = [
    ['a Map', new Map([['a', 1]]), 'a Map', 'a plain object or an array'],
    ['a Map of another realm', fromOtherRealm('new Map()'), 'a Map', 'a plain object or an array'],
    ['a proxy of a Map', new Proxy(new Map(), {}), 'a Map', 'a plain object or an array'],
    ['a Set', new Set([1]), 'a Set', 'Array.from(value)'],
    ['a RegExp', /a/, 'a RegExp', ''],
    ['an Error', new Error('x'), 'an Error', ''],
    ['a Float32Array', new Float32Array(2), 'a Float32Array', 'Array.from(value)'],
    ['an Int8Array', new Int8Array(2), 'an Int8Array', 'Uint8Array for bytes'],
    ['a DataView', new DataView(new ArrayBuffer(1)), 'a DataView', 'Uint8Array for bytes'],
    ['a Promise', Promise.resolve(1), 'a Promise', ''],
    ['a Blob', new Blob(['x']), 'a Blob', ''],
    ['a WeakMap', new WeakMap(), 'a WeakMap', ''],
    ['a boxed number', Object(1), 'a Number', ''],
    ['a function', () => 1, 'a Function', ''],
    ['a symbol', Symbol('s'), 'a Symbol', ''],
    ['a bigint of 2^53', 2n ** 53n, 'a BigInt', 'String(value)'],
    ['a bigint of 2^70', -(2n ** 70n), 'a BigInt', 'String(value)'],
    ['an invalid Date', new Date(NaN), 'an invalid Date', ''],
    ['a toJSON that gives null', { toJSON: () => null }, 'toJSON()', ''],
    ['a toJSON that gives undefined', { toJSON: () => undefined }, 'toJSON()', ''],
    ['a class with a tag of its own', new Tagged(), 'a Money', 'toJSON'],
  ];

  const newMaps = () => ({ lww: new LWWMap<string, unknown>(newHlc()), or: new ORMap(newHlc()) });
  function messageOf(write: () => unknown): string {
    let error: unknown;
    try {
      write();
    } catch (caught) {
      error = caught;
    }
    expect(error).toBeInstanceOf(TypeError);
    return (error as TypeError).message;
  }

  it.each(refused)('%s: the message names the field, the type and the way out', (_name, ...row) => {
    const [value, type, hint] = row;
    const { lww, or } = newMaps();
    const writes = [(v: unknown) => lww.set('k', v), (v: unknown) => or.add('k', v)];
    for (const write of writes) {
      const inField = messageOf(() => write({ profile: { tags: [value] } }));
      expect(inField).toContain('Cannot store ');
      expect(inField).toContain(type);
      expect(inField).toContain('at "profile.tags[0]".');
      expect(inField).toContain(hint);
      const whole = messageOf(() => write(value));
      expect(whole).toContain(type);
      expect(whole).toContain('as the value.');
    }
  });

  it('says it in one sentence and a way out', () => {
    expect(messageOf(() => stored({ profile: { tags: [new Map()] } }))).toBe(
      'Cannot store a Map at "profile.tags[0]". Use a plain object or an array.',
    );
  });

  it('a field named __proto__', () => {
    const value = JSON.parse('{"a":{"__proto__":{"x":1}}}');
    expect(messageOf(() => stored(value))).toContain('"a.__proto__"');
  });

  it('a function in a field of an instance', () => {
    class Doc {
      save = () => 1;
    }
    expect(messageOf(() => stored({ doc: new Doc() }))).toContain('a Function at "doc.save"');
  });

  it.each([
    ['201 levels', nested(201)],
    ['a Date in the 200th level', nested(200, { at: DATE })],
    ['a cycle', cycle],
    ['a proxy that makes a new proxy at every read', endless()],
    ['a toJSON that returns its own object', self],
  ])('%s, by a TypeError and not by a full stack', (_name, value) => {
    const message = messageOf(() => stored(value));
    expect(message).toContain('200 levels');
    expect(message).toContain('contain itself');
    expect(message.length).toBeLessThan(300);
  });

  it('changes nothing: no record, no leaf, no listener, no tick of the clock', () => {
    const { lww, or } = newMaps();
    lww.set('old', 1);
    or.add('old', 1);
    const state = () => [
      lww.size,
      lww.getMerkleTree().getRootHash(),
      or.size,
      or.getMerkleTree().getRootHash(),
    ];
    const before = state();
    const heard = jest.fn();
    lww.subscribe(heard);
    or.subscribe(heard);

    for (const value of [new Map(), { at: new Date(NaN) }, 2n ** 70n, cycle]) {
      expect(() => lww.set('k', value)).toThrow(TypeError);
      expect(() => lww.set('old', value)).toThrow(TypeError);
      expect(() => or.add('k', value)).toThrow(TypeError);
    }

    expect(state()).toEqual(before);
    expect(heard).not.toHaveBeenCalled();
    expect(lww.get('k')).toBeUndefined();
    expect(lww.get('old')).toBe(1);
    expect(or.get('k')).toEqual([]);
    expect(lww.set('k', 1).timestamp.counter).toBe(1);
    expect(or.add('k', 1).timestamp.counter).toBe(1);
  });
});

type Doc = Record<string, unknown>;
const at = simpleAttribute<Doc, string>('at', (doc) => doc.at as string);

describe.each(['ORMap', 'IndexedORMap'])('remove of a value from an %s', (kind) => {
  function open() {
    const map: ORMap<string, unknown> =
      kind === 'ORMap'
        ? new ORMap<string, unknown>(newHlc())
        : new IndexedORMap<string, unknown>(newHlc());
    const index =
      map instanceof IndexedORMap
        ? map.addHashIndex(at as unknown as Parameters<typeof map.addHashIndex>[0])
        : undefined;
    /** How many records the index gives for a date, or what the map holds without one. */
    const indexed = (value: unknown) =>
      index
        ? index.retrieve({ type: 'equal', value } as never).toArray().length
        : map.get('k').filter((doc) => (doc as Doc).at === value).length;
    return { map, indexed };
  }

  it('finds a Date by another Date of the same moment', () => {
    const { map } = open();
    const { tag } = map.add('k', DATE);
    expect(map.remove('k', new Date(DATE.getTime()))).toEqual([tag]);
    expect(map.get('k')).toEqual([]);
    expect(map.isTombstoned(tag)).toBe(true);
  });

  it.each<[string, Doc]>([
    ['with a Date', { at: DATE, n: 1 }],
    ['with a NaN', { at: DATE, n: NaN }],
    ['of 200 levels', { at: DATE, deep: nested(199, { n: NaN }) }],
  ])("finds the app's own object %s", (_name, doc) => {
    const { map, indexed } = open();
    const { tag } = map.add('k', doc);
    expect(indexed(ISO)).toBe(1);
    expect(map.remove('k', doc)).toEqual([tag]);
    expect(map.get('k')).toEqual([]);
    expect(map.isTombstoned(tag)).toBe(true);
    expect(indexed(ISO)).toBe(0);
  });

  it('removes the one that get returned and not an equal one beside it', () => {
    const { map, indexed } = open();
    const doc = { at: DATE };
    const first = map.add('k', doc);
    const second = map.add('k', doc);
    const [shown] = map.get('k');
    expect(map.remove('k', shown)).toEqual([first.tag]);
    expect(map.getRecords('k').map(({ tag }) => tag)).toEqual([second.tag]);
    expect(indexed(ISO)).toBe(1);

    const third = map.add('k', doc);
    expect(map.remove('k', doc)).toEqual([second.tag, third.tag]);
    expect(map.get('k')).toEqual([]);
    expect(indexed(ISO)).toBe(0);
  });

  it('removes every equal primitive', () => {
    const { map } = open();
    map.add('k', 'a');
    map.add('k', 'b');
    map.add('k', 'a');
    expect(map.remove('k', 'a')).toHaveLength(2);
    expect(map.get('k')).toEqual(['b']);
  });

  it('finds a Map stored before by itself, and not by an empty object', () => {
    const { map } = open();
    const old = new Map([['a', 1]]);
    map.apply('k', { value: old, timestamp: { millis: 1, counter: 0, nodeId: 'm' }, tag: 't' });
    expect(map.remove('k', new Map([['a', 1]]))).toEqual([]);
    expect(map.remove('k', {})).toEqual([]);
    expect(map.remove('k', old)).toEqual(['t']);
    expect(map.get('k')).toEqual([]);
  });
});

it('an index entry of an expired record goes with the record', () => {
  const clock = new VirtualClock(1_000);
  const map = new IndexedORMap<string, Doc>(new HLC('n', { clockSource: clock }));
  const index = map.addHashIndex(at);
  const { value } = map.add('k', { at: DATE }, 10);
  clock.advance(100);
  expect(map.remove('k', value)).toHaveLength(1);
  expect(index.retrieve({ type: 'equal', value: ISO } as never).toArray()).toEqual([]);
});

it('a hash index of an IndexedLWWMap answers for the text of a date', () => {
  const map = new IndexedLWWMap<string, Doc>(newHlc());
  const index = map.addHashIndex(at);
  const keys = (value: unknown) => index.retrieve({ type: 'equal', value } as never).toArray();
  const doc = { at: DATE };
  map.set('k', doc);
  expect(keys(ISO)).toEqual(['k']);
  doc.at = new Date(0);
  map.set('k', doc);
  expect(keys(ISO)).toEqual([]);
  expect(keys(new Date(0).toISOString())).toEqual(['k']);
});

describe.each(['IndexedLWWMap', 'IndexedORMap'])('a date in a query of an %s', (kind) => {
  const day = (n: number) => new Date(Date.UTC(2026, 0, n));
  const group = simpleAttribute<Doc, string>('group', (doc) => doc.group as string);

  /** One row for each of five days, with an index of the kind. */
  function open(index: string) {
    const lww = new IndexedLWWMap<string, Doc>(newHlc());
    const or = new IndexedORMap<string, Doc>(newHlc());
    const map = kind === 'IndexedLWWMap' ? lww : or;
    if (index === 'hash') map.addHashIndex(at);
    if (index === 'navigable') map.addNavigableIndex(at);
    if (index === 'compound') map.addIndex(new CompoundIndex<string, Doc>([at, group]));
    const write = (key: string, doc: Doc) => (map === lww ? lww.set(key, doc) : or.add(key, doc));
    for (let n = 1; n <= 5; n++) write(`k${n}`, { at: day(n), group: n < 5 ? 'a' : 'b' });
    const keys = (query: Query) =>
      (map === lww ? [...lww.query(query)] : or.query(query).map(({ key }) => key)).sort();
    return { lww, map, write, keys };
  }

  // Not the middle day, which an index of the wrong type would meet by chance.
  const eq: Query = { type: 'eq', attribute: 'at', value: day(2) };
  const gt: Query = { type: 'gt', attribute: 'at', value: day(2) };
  const between: Query = { type: 'between', attribute: 'at', from: day(2), to: day(4) };
  const isIn: Query = { type: 'in', attribute: 'at', values: [day(1), day(4)] };
  const inGroup = (value: string): Query => ({ type: 'eq', attribute: 'group', value });

  // `in` and `between` are answered by an index only: a scan does not know them.
  it.each<[string, string, Query, string[]]>([
    ['no', 'eq', eq, ['k2']],
    ['no', 'gt', gt, ['k3', 'k4', 'k5']],
    ['a hash', 'eq', eq, ['k2']],
    ['a hash', 'gt', gt, ['k3', 'k4', 'k5']],
    ['a hash', 'in', isIn, ['k1', 'k4']],
    ['a navigable', 'eq', eq, ['k2']],
    ['a navigable', 'gt', gt, ['k3', 'k4', 'k5']],
    ['a navigable', 'between', between, ['k2', 'k3']],
    ['a navigable', 'in', isIn, ['k1', 'k4']],
    ['a compound', 'and', { type: 'and', children: [eq, inGroup('a')] }, ['k2']],
    ['a compound', 'and', { type: 'and', children: [eq, inGroup('b')] }, []],
    ['no', 'not', { type: 'not', child: gt }, ['k1', 'k2']],
  ])('%s index: %s', (index, _name, query, expected) => {
    const { lww, map, keys } = open(index.split(' ').pop()!);
    expect(keys(query)).toEqual(expected);
    expect(map.count(query)).toBe(expected.length);
    expect(map.queryValues(query)).toHaveLength(expected.length);
    if (map === lww) expect(lww.queryEntries(query)).toHaveLength(expected.length);
  });

  it('leaves the query of the app as it was, and explains the converted one', () => {
    const { map, keys } = open('no');
    const value = day(3);
    const query: Query = { type: 'gt', attribute: 'at', value };
    keys(query);
    expect(map.explainQuery(query).root).toEqual({
      type: 'full-scan',
      predicate: { ...query, value: value.toISOString() },
    });
    expect(query.value).toBe(value);
  });

  it('refuses a value no record can hold', () => {
    const { map } = open('no');
    const query: Query = { type: 'eq', attribute: 'at', value: new Map() };
    for (const ask of [() => map.query(query), () => map.count(query)]) {
      expect(ask).toThrow('Cannot use a Map in a query at "value".');
    }
  });

  it('undefined finds what has no such field, and not a null', () => {
    const { write, keys } = open('no');
    write('none', { group: 'a' });
    write('null', { at: null });
    expect(keys({ type: 'eq', attribute: 'at', value: undefined })).toEqual(['none']);
  });
});

describe('a live query of an IndexedLWWMap', () => {
  const open = () => {
    const map = new IndexedLWWMap<string, Doc>(newHlc());
    const watch = (query: Query) => {
      const seen: unknown[] = [];
      const stop = map.subscribeLiveQuery(query, (event) =>
        seen.push(event.type === 'initial' ? event.results : [event.change, event.key]),
      );
      return { seen, stop };
    };
    return { map, watch };
  };
  const later = (ms: number) => new Date(DATE.getTime() + ms);

  it.each<[string, Query]>([
    ['gt', { type: 'gt', attribute: 'at', value: DATE }],
    ['eq', { type: 'eq', attribute: 'at', value: later(1) }],
    ['in', { type: 'in', attribute: 'at', values: [later(1)] }],
    ['between', { type: 'between', attribute: 'at', from: later(1), to: later(2) }],
  ])('%s of a date: the first rows and a later one', (_name, query) => {
    const { map, watch } = open();
    map.set('old', { at: DATE });
    map.set('new', { at: later(1) });
    const { seen, stop } = watch(query);
    map.set('own', { at: later(1) });
    map.set('new', { at: DATE });
    expect(seen).toEqual([['new'], ['added', 'own'], ['removed', 'new']]);
    expect(map.getLiveQueryResults(query)).toEqual(['own']);
    stop();
    expect(map.hasLiveQuerySubscribers(query)).toBe(false);
  });

  it('is found again by a query whose value is converted', () => {
    const { map, watch } = open();
    map.set('k', { at: 6 });
    const query: Query = { type: 'gt', attribute: 'at', value: 5n };
    const { stop } = watch(query);
    expect(map.hasLiveQuerySubscribers(query)).toBe(true);
    expect(map.getLiveQueryResults(query)).toEqual(['k']);
    stop();
    expect(map.hasLiveQuerySubscribers(query)).toBe(false);
  });

  it('undefined in a list finds what has no such field, and not a null', () => {
    const { map, watch } = open();
    map.set('none', { group: 'a' });
    map.set('null', { at: null });
    const { seen } = watch({ type: 'in', attribute: 'at', values: [undefined] });
    expect(seen).toEqual([['none']]);
  });
});

describe('what toJSON is given', () => {
  const told = () => ({ toJSON: (key: unknown) => `${typeof key} ${String(key)}` });

  it.each<[string, () => unknown]>([
    ['the whole value', told],
    ['a field', () => ({ name: told() })],
    ['an item', () => [0, told()]],
    ['a field of an item of a field', () => ({ a: [{ b: told() }] })],
    ['a field of what a toJSON gives', () => ({ a: { toJSON: () => ({ b: told() }) } })],
  ])('%s: the key, as JSON.stringify gives it', (_name, make) => {
    const expected = JSON.parse(JSON.stringify(make()));
    expect(stored(make())).toEqual(expected);
    expect(deserialize(serialize(make()))).toEqual(expected);
  });

  it('the same key again for an object that a toJSON gives', () => {
    const value = { a: { toJSON: told } };
    expect(stored(value)).toEqual({ a: 'string a' });
    expect(deserialize(serialize(value))).toEqual({ a: 'string a' });
  });
});

describe('the encoding of plain data', () => {
  const hex = (value: unknown) => Buffer.from(serialize(value)).toString('hex');

  /** Recorded before `toJSON` was honoured. */
  it.each<[string, unknown, string]>([
    [
      'primitives',
      [1, -1, 1.5, 'é', true, null, undefined],
      '9701ffcb3ff8000000000000a2c3a9c3c0c0',
    ],
    [
      'an op',
      {
        type: 'OP_BATCH',
        payload: {
          ops: [
            {
              id: '1',
              mapName: 'm',
              opType: 'PUT',
              key: 'k',
              record: {
                value: { title: 't', tags: ['a', 'b'], gone: undefined, n: 2 ** 40 },
                timestamp: { millis: 1_766_181_600_000, counter: 0, nodeId: 'n' },
              },
            },
          ],
        },
      },
      'de0002a474797065a84f505f4241544348a77061796c6f6164de0001a36f707391de0005a26964a131a76d61704e616d65a16da66f7054797065a3505554a36b6579a16ba67265636f7264de0002a576616c7565de0003a57469746c65a174a47461677392a161a162a16ecb4270000000000000a974696d657374616d70de0003a66d696c6c6973cb4279b38a07b00000a7636f756e74657200a66e6f64654964a16e',
    ],
    [
      'bytes',
      { a: new Uint8Array([1, 2]), b: new Uint8Array([3]).buffer },
      'de0002a161c4020102a162c40103',
    ],
    ['an object that holds a Map', { m: new Map([['a', 1]]), n: 1 }, 'de0002a16dde0000a16e01'],
    ['an instance', { v: Object.assign(new (class A {})(), { x: 1 }) }, 'de0001a176de0001a17801'],
  ])('%s', (_name, value, expected) => {
    expect(hex(value)).toBe(expected);
  });

  it('honours toJSON, also one that gives nothing or its own object, and refuses nothing', () => {
    const own = { n: 1, toJSON: (): unknown => own };
    expect(
      deserialize(serialize({ a: { toJSON: () => DATE }, b: [new Date(NaN)], c: own })),
    ).toMatchObject({ a: ISO, b: [null], c: { n: 1 } });
    expect(deserialize(serialize(new Set([1])))).toEqual({});
  });
});
