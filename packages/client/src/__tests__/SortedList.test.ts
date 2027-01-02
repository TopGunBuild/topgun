/** SortedList against a copy that is filtered and sorted afresh at every read. */
import { SortedList } from '../utils/SortedList';

type Item = { place: number; id: number };
// Two items can share a place and an id, as a row that moves away and back in one turn does.
const compare = (a: Item, b: Item) => a.place - b.place || a.id - b.id;

/** Deterministic PRNG, so every run applies the same changes. */
function mulberry32(seed: number): () => number {
  let a = seed;
  return () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

describe('SortedList', () => {
  afterEach(() => jest.restoreAllMocks());

  test('equals a sorted copy under random changes', () => {
    const wrong: string[] = [];
    for (let run = 0; run < 200; run++) {
      const random = mulberry32(run);
      const upTo = (n: number) => Math.floor(random() * n);
      const list = new SortedList<Item>(compare);
      const held = new Map<number, Item>();
      let nextId = 0;
      const put = (id: number, place: number) => {
        const item = { id, place };
        const old = held.get(id);
        if (old) list.remove(old);
        held.set(id, item);
        list.add(item);
      };
      for (let read = 0; read < 8; read++) {
        const changes = upTo(random() < 0.5 ? 40 : 900);
        for (let i = 0; i < changes; i++) {
          const id = upTo(nextId);
          const old = held.get(id);
          const kind = random();
          if (!old || kind < 0.3) put(nextId++, upTo(50));
          else if (kind < 0.5) {
            held.delete(id);
            list.remove(old);
          } else {
            put(id, upTo(50));
            // Away and back: two items of this turn compare equal, and one of them must go.
            if (kind < 0.7) put(id, old.place);
          }
        }
        const expected = [...held.values()].sort(compare);
        const actual = list.items();
        const same =
          actual.length === expected.length && expected.every((item, i) => item === actual[i]);
        if (!same) wrong.push(`run ${run}, read ${read}, ${changes} changes`);
      }
    }
    expect(wrong).toEqual([]);
  });

  test('removing an item that is not in the list changes nothing', () => {
    const list = new SortedList<Item>(compare);
    const items = [1, 2, 3].map((place) => ({ place, id: place }));
    for (const item of items) list.add(item);
    list.items();
    list.remove({ place: 2, id: 2 });
    list.remove({ place: 9, id: 9 });
    const after = list.items();
    expect(after).toHaveLength(3);
    items.forEach((item, i) => expect(after[i]).toBe(item));
  });

  test('sorts many changes in one go, and puts few in place', () => {
    const list = new SortedList<Item>(compare);
    for (let id = 0; id < 10_000; id++) list.add({ place: (id * 7_919) % 10_007, id });
    const splice = jest.spyOn(Array.prototype, 'splice');
    const first = list.items().length;
    const spliced = splice.mock.calls.length;
    list.add({ place: 5_000.5, id: 10_000 });
    const second = list.items().length;
    const splicedForOne = splice.mock.calls.length - spliced;
    splice.mockRestore();
    expect({ first, spliced, second, splicedForOne }).toEqual({
      first: 10_000,
      spliced: 0,
      second: 10_001,
      splicedForOne: 1,
    });
  });
});
