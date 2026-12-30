/**
 * What a client stores of an app's value on a real `IDBAdapter`, and what it reads of a
 * database an earlier version filled, which kept a Date as a Date (TG-VAL-001).
 */
import { IDBFactory } from 'fake-indexeddb';
import { openDB } from 'idb';
import { HLC, Predicates } from '@topgunbuild/core';
import { TopGunClient } from '@topgunbuild/client';
import type { OpLogEntry } from '@topgunbuild/client';
import { Wire } from '../../../client/src/__tests__/helpers/orMapHarness';
import { IDBAdapter } from '../IDBAdapter';
import { followWork } from './helpers/work';

jest.mock('../../../client/src/connection/SingleServerProvider', () => ({
  get SingleServerProvider() {
    return jest.requireActual('../../../client/src/__tests__/helpers/orMapHarness').Wire;
  },
}));

type Row = Record<string, unknown>;
const DB = 'topgun_offline_db';

/** Resolves when nothing uses the database any more. */
let quiet: () => Promise<void>;
const realIndexedDB = globalThis.indexedDB;
const setIndexedDB = (value: unknown) =>
  Object.defineProperty(globalThis, 'indexedDB', { value, configurable: true, writable: true });
const closing: Array<() => Promise<unknown>> = [];

beforeEach(() => {
  setIndexedDB(new IDBFactory());
  quiet = followWork();
});
afterEach(async () => {
  await quiet();
  for (const close of closing.splice(0)) await close();
  jest.restoreAllMocks();
  setIndexedDB(realIndexedDB);
});

async function openAdapter(): Promise<IDBAdapter> {
  const adapter = new IDBAdapter();
  await adapter.initialize(DB);
  await adapter.waitForReady();
  return adapter;
}

function start(nodeId: string) {
  const wire = new Wire();
  Wire.next = wire;
  const storage = new IDBAdapter();
  const client = new TopGunClient({ serverUrl: 'ws://wire', nodeId, storage });
  closing.push(async () => {
    await client.close();
    await storage.close();
  });
  return { client, wire };
}

/** The records and op rows as they are on disk, past the adapter. */
async function onDisk() {
  const db = await openDB(DB);
  const [records, ops] = [await db.getAll('kv_store'), await db.getAll('op_log')];
  db.close();
  return { records: records as { key: string; value: unknown }[], ops: ops as OpLogEntry[] };
}

const hour = (n: number) => new Date(Date.UTC(2026, 11, 22, n));
const iso = (n: number) => hour(n).toISOString();
const keysOf = (rows: { _key: string }[]) => rows.map((row) => row._key);

describe('a database that an earlier version filled', () => {
  const hlc = new HLC('earlier');
  const record = (value: unknown) => ({ value, timestamp: hlc.now() });
  const orRecord = (value: unknown) => {
    const timestamp = hlc.now();
    return { value, timestamp, tag: HLC.toString(timestamp) };
  };
  const withMap = { at: hour(9), tags: new Map([['a', 1]]) };

  beforeEach(async () => {
    const adapter = await openAdapter();
    // `c` is the first in time: an order by key is another one.
    const first = record({ at: hour(3) });
    await adapter.put('m:a', first);
    await adapter.put('m:b', record({ at: hour(2) }));
    await adapter.put('m:c', record({ at: hour(1) }));
    await adapter.put('other:odd', record(withMap));
    const listed = [orRecord({ at: hour(4) }), orRecord({ at: hour(5) })];
    await adapter.put('list:k', [...listed, orRecord(withMap)]);
    await adapter.setMeta('__sys__:list:ormap', 1);
    await adapter.setMeta('__sys__:ormapBackfillDone', true);
    const op = { key: 'a', op: 'PUT', record: first, timestamp: first.timestamp } as const;
    await adapter.appendOpLog({ ...op, mapName: 'm', synced: 0 });
    await adapter.appendOpLog({
      key: 'k',
      op: 'OR_ADD',
      orRecord: listed[0],
      timestamp: listed[0].timestamp,
      mapName: 'list',
      synced: 0,
    });
    await adapter.close();
  });

  it('is read as text, and nothing on disk is written by reading', async () => {
    const before = await onDisk();
    expect(before.records.find(({ key }) => key === 'm:a')).toMatchObject({
      value: { value: { at: hour(3) } },
    });
    const { client } = start('device');
    const map = client.getMap<string, Row>('m');
    const list = client.getORMap<string, Row>('list');
    await quiet();

    expect(map.get('a')).toEqual({ at: iso(3) });
    expect(list.get('k').slice(0, 2)).toEqual([{ at: iso(4) }, { at: iso(5) }]);

    const query = client.query<Row>('m', {
      predicate: Predicates.greaterThan('at', hour(1)),
      sort: { at: 'asc' },
    });
    const shown: string[][] = [];
    query.subscribe((rows) => shown.push(keysOf(rows)));
    const exact = client.query<Row>('m', { where: { at: hour(1) } });
    exact.subscribe(() => undefined);
    await quiet();
    expect(shown.pop()).toEqual(['b', 'a']);
    expect(keysOf(exact.getSnapshot())).toEqual(['c']);

    expect(await onDisk()).toStrictEqual(before);
  });

  it('gives back a record it cannot convert as it is', async () => {
    const { client } = start('device');
    const other = client.getMap<string, Row>('other');
    const list = client.getORMap<string, Row>('list');
    await quiet();
    for (const row of [other.get('odd')!, list.get('k')[2]]) {
      // The clone of Node makes them of another realm than Jest's, so no matcher takes them.
      expect(Object.prototype.toString.call(row.at)).toBe('[object Date]');
      expect((row.at as Date).getTime()).toBe(withMap.at.getTime());
      expect([...(row.tags as Map<string, number>)]).toEqual([['a', 1]]);
    }
  });

  it('gives its unsent ops as text, and they are sent', async () => {
    const adapter = await openAdapter();
    closing.push(() => adapter.close());
    const pending = await adapter.getPendingOps();
    expect(pending.map((op) => (op.record ?? op.orRecord)!.value)).toEqual([
      { at: iso(3) },
      { at: iso(4) },
    ]);

    const { wire } = start('device');
    await quiet();
    wire.admit();
    await quiet();
    expect(wire.ops().map((op) => (op.record ?? op.orRecord).value)).toEqual([
      { at: iso(3) },
      { at: iso(4) },
    ]);
  });
});

describe('a reactive object', () => {
  /** Wraps every object and array on reading, as Vue's and MobX's proxies do. */
  const reactive = <T extends object>(target: T): T =>
    new Proxy(target, {
      get(from, name, receiver) {
        const value = Reflect.get(from, name, receiver);
        return value !== null && typeof value === 'object' ? reactive(value) : value;
      },
    });
  const make = () => ({ title: 't', tags: ['a', { b: 1 }] });

  it('is refused by IndexedDB itself', async () => {
    const adapter = await openAdapter();
    closing.push(() => adapter.close());
    await expect(adapter.put('m:k', reactive(make()))).rejects.toMatchObject({
      name: 'DataCloneError',
    });
  });

  it('is stored, sent and read again as a plain one', async () => {
    const target = make();
    const { client, wire } = start('first');
    client.getMap<string, unknown>('m').set('k', reactive(target));
    client.getORMap<string, unknown>('list').add('k', reactive(target));
    await quiet();

    const { records, ops } = await onDisk();
    expect(records).toMatchObject([
      { key: 'list:k', value: [{ value: make() }] },
      { key: 'm:k', value: { value: make() } },
    ]);
    expect(ops.map((op) => (op.record ?? op.orRecord)!.value)).toEqual([make(), make()]);

    const second = start('second').client;
    const [map, list] = [second.getMap('m'), second.getORMap('list')];
    await quiet();
    expect(map.get('k')).toStrictEqual(make());
    expect(list.get('k')).toStrictEqual([make()]);

    wire.admit();
    await quiet();
    expect(wire.ops().map((op) => (op.record ?? op.orRecord).value)).toEqual([make(), make()]);
    expect(target).toStrictEqual(make());
  });
});
