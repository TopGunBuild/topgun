/**
 * What a filter answers on the device (TG-PRED-001), `where` and `_key` included, and which
 * rows a sort and a limit leave of the local ones (TG-SORT-001), against the vectors the
 * server is tested against too.
 */

import { readFileSync } from 'fs';
import { join } from 'path';

import { deserialize, Predicates } from '@topgunbuild/core';

import { matchesFilter, QueryHandle } from '../QueryHandle';
import type { SyncEngine } from '../SyncEngine';
import { QueryManager } from '../sync/QueryManager';
import type { QueryManagerConfig } from '../sync/types';

const vectorsOf = <T>(name: string): T[] =>
  JSON.parse(
    readFileSync(join(__dirname, '../../../core-rust/tests/fixtures', `${name}.json`), 'utf8'),
  ).cases;
const fromHex = <T>(hex: string) => deserialize<T>(Buffer.from(hex, 'hex'));

/** A device that holds the rows, in the order given, and no server. */
function device(rows: [string, unknown][]): QueryManager {
  const stored = new Map(rows.map(([key, value]) => [`m:${key}`, { value }]));
  return new QueryManager({
    storageAdapter: {
      getAllKeys: async () => [...stored.keys()],
      get: async (key: string) => stored.get(key),
    },
    sendMessage: () => true,
    isAuthenticated: () => false,
  } as unknown as QueryManagerConfig);
}

const keysOf = (rows: { key: string }[]) => rows.map((row) => row.key);

const filters = vectorsOf<{
  name: string;
  recordHex: string;
  filterHex: string;
  expect: boolean;
}>('predicate_vectors');

test.each(filters)('$name', (c) => {
  expect(matchesFilter(fromHex(c.filterHex), 'k', fromHex(c.recordHex))).toBe(c.expect);
});

const orders = vectorsOf<{
  name: string;
  sort: [string, 'asc' | 'desc'][];
  rows: [string, string][];
  order: string[];
}>('sort_order_vectors');

test.each(orders)('the local rows of $name', async ({ sort, rows, order: all }) => {
  const stored = new Map(rows.map(([key, hex]) => [key, fromHex(hex)]));
  const manager = device([...stored]);
  // A null is what a remove leaves on the device.
  const order = all.filter((key) => stored.get(key) !== null);
  for (const limit of [undefined, Math.ceil(order.length / 2), 1]) {
    const filter = { sort: Object.fromEntries(sort), limit };
    const expected = order.slice(0, limit);
    expect(keysOf(await manager.runLocalQuery('m', filter))).toEqual(expected);
  }
});

test('without a sort the rows are in the order of their keys, before the limit', async () => {
  const manager = device([
    ['c', 0],
    ['a', ''],
    ['b', false],
    ['d', null],
  ]);
  for (const [limit, expected] of [
    [undefined, ['a', 'b', 'c']],
    [2, ['a', 'b']],
    [0, []],
  ] as const) {
    expect(keysOf(await manager.runLocalQuery('m', { limit }))).toEqual(expected);
  }
});

test('`_score` in a sort is a field of the record like any other', async () => {
  const manager = device([
    ['a', { _score: 2 }],
    ['b', {}],
    ['c', { _score: 9 }],
    ['d', { _score: 2 }],
  ]);
  const rows = await manager.runLocalQuery('m', { sort: { _score: 'desc' } });
  // A record without the field has the highest rank.
  expect(keysOf(rows)).toEqual(['b', 'c', 'a', 'd']);
});

test('the key of the row, not of another one, is asked for', async () => {
  const manager = device([
    ['a', { _key: 'b' }],
    ['b', { n: 1 }],
  ]);
  for (const filter of [
    { where: { _key: 'b' } },
    { predicate: Predicates.isIn('_key', ['b', 'x']) },
  ]) {
    expect(keysOf(await manager.runLocalQuery('m', filter))).toEqual(['b']);
  }
});

test('an own write is shown by the key it is made under', () => {
  const engine = { runLocalQuery: async () => [] } as unknown as SyncEngine;
  const handle = new QueryHandle<{ _key: string }>(engine, 'm', { where: { _key: 'b' } });
  for (const key of ['a', 'b']) handle.showOwnWrite({ mapName: 'm', key }, { _key: 'b' });
  expect(handle.getSnapshot().map((row) => row._key)).toEqual(['b']);
});
