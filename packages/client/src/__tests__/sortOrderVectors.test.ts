/**
 * The order of query rows, against the vectors the server's order is tested
 * against too: a record decoded as it is off the wire, read back from a handle.
 */

import { readFileSync } from 'fs';
import { join } from 'path';

import { deserialize } from '@topgunbuild/core';

import { QueryHandle } from '../QueryHandle';
import { SyncEngine } from '../SyncEngine';

type Row = Record<string, unknown>;

interface VectorCase {
  name: string;
  sort: [string, 'asc' | 'desc'][];
  /** The key and the MsgPack of the record, as hex. */
  rows: [string, string][];
  order: string[];
}

const { cases } = JSON.parse(
  readFileSync(
    join(__dirname, '../../../core-rust/tests/fixtures/sort_order_vectors.json'),
    'utf8',
  ),
) as { cases: VectorCase[] };

const engine = {
  subscribeToQuery: jest.fn(),
  unsubscribeFromQuery: jest.fn(),
  runLocalQuery: jest.fn().mockResolvedValue([]),
  getRecordSyncStateTracker: () => ({ onChange: () => () => {}, get: () => 'synced' }),
} as unknown as SyncEngine;

describe('sort order vectors', () => {
  test('every case is read', () => {
    expect(cases).toHaveLength(26);
  });

  test.each(cases)('$name', ({ sort, rows, order }) => {
    const handle = new QueryHandle<Row>(engine, 'm', { sort: Object.fromEntries(sort) });
    handle.onResult(
      rows.map(([key, hex]) => ({ key, value: deserialize<Row>(Buffer.from(hex, 'hex')) })),
      'server',
    );
    expect(handle.getSnapshot().map((row) => row._key)).toEqual(order);
  });
});
