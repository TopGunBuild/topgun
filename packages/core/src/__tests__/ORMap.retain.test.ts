/**
 * `retain` keeps what a map holds under the given tags and drops everything else, in
 * one step (TG-MRK-002: a full resync must not show listeners a map without the values
 * that stay). What is left has to be indistinguishable from a map built from it.
 */
import { HLC } from '../HLC';
import { IndexedORMap } from '../IndexedORMap';
import { ORMap } from '../ORMap';
import type { ORMapRecord } from '../ORMap';
import { simpleAttribute } from '../query/Attribute';

type Item = { color: string };
type Change = (map: ORMap<string, Item>) => void;

const hlc = new HLC('n1');
const record = (color: string): ORMapRecord<Item> => {
  const timestamp = hlc.now();
  return { value: { color }, timestamp, tag: HLC.toString(timestamp) };
};
const color = simpleAttribute<Item, string>('color', (item) => item.color);

const kinds: Array<[string, () => ORMap<string, Item>]> = [
  ['ORMap', () => new ORMap<string, Item>(hlc)],
  [
    'IndexedORMap',
    () => {
      const map = new IndexedORMap<string, Item>(hlc);
      map.addHashIndex(color);
      return map;
    },
  ],
];

/** Everything a map answers from, comparable. */
function stateOf(map: ORMap<string, Item>) {
  const { items, tombstones, keyTombstones } = map.getSnapshot();
  const sorted = <T>(entries: Iterable<T>) => [...entries].map((e) => JSON.stringify(e)).sort();
  return {
    items: sorted([...items].map(([key, records]) => [key, sorted(records.values())])),
    tombstones: sorted(tombstones),
    keyTombstones: sorted([...keyTombstones].map(([key, tags]) => [key, sorted(tags)])),
    root: map.getMerkleTree().getRootHash(),
    buckets: map.getMerkleTree().getBuckets(''),
    liveTags: sorted(map.getLiveTagIndex()),
    red:
      map instanceof IndexedORMap
        ? sorted(map.queryValues({ type: 'eq', attribute: 'color', value: 'red' }))
        : undefined,
    indexed:
      map instanceof IndexedORMap
        ? [...map.getIndexStats().values()].map((stats) => stats.totalEntries)
        : undefined,
  };
}

describe.each(kinds)('%s.retain', (_kind, create) => {
  const [keptA, dropA, keptB, dropB, removedKept, removedDrop] = [
    'red',
    'red',
    'blue',
    'red',
    'red',
    'red',
  ].map(record);
  const build = (...changes: Change[]) => {
    const map = create();
    for (const change of changes) change(map);
    return map;
  };
  const full = () =>
    build((map) => {
      map.apply('a', keptA);
      map.apply('a', dropA);
      map.apply('b', keptB);
      map.apply('c', dropB);
      map.apply('a', removedKept);
      map.applyTombstone(removedKept.tag, 'a');
      map.applyTombstone(removedDrop.tag, 'a');
      map.applyTombstone('kept-elsewhere', 'gone');
      map.applyTombstone('unattributed');
      map.applyTombstone('unattributed-dropped');
    });
  const kept = new Map([
    [keptA.tag, 'a'],
    [keptB.tag, 'b'],
    [removedKept.tag, 'a'],
    ['kept-elsewhere', 'gone'],
    // A tombstone whose key was not known until now.
    ['unattributed', 'u'],
    ['never seen', 'x'],
  ]);

  test('what is left equals a map built from the records, tombstones and attributions named', () => {
    const map = full();
    map.retain(kept);
    const rebuilt = build((other) => {
      other.apply('a', keptA);
      other.apply('b', keptB);
      other.applyTombstone(removedKept.tag, 'a');
      other.applyTombstone('kept-elsewhere', 'gone');
      other.applyTombstone('unattributed', 'u');
    });
    expect(stateOf(map)).toEqual(stateOf(rebuilt));

    // It goes on as an ordinary map: what was dropped may come again, what stayed
    // removed may not.
    expect(map.apply('a', removedKept)).toBe(false);
    expect(map.apply('a', dropA)).toBe(true);
    expect(rebuilt.apply('a', dropA)).toBe(true);
    expect(stateOf(map)).toEqual(stateOf(rebuilt));
  });

  test('a listener is called once, with every value that stays', () => {
    const map = full();
    const calls: Array<Array<[string, Item[]]>> = [];
    map.subscribe((entries) => calls.push(entries));
    map.retain(kept);
    expect(calls).toEqual([
      [
        ['a', [keptA.value]],
        ['b', [keptB.value]],
      ],
    ]);
  });

  test('nothing named leaves an empty map', () => {
    const map = full();
    map.retain(new Map());
    expect(stateOf(map)).toEqual(stateOf(create()));
  });
});
