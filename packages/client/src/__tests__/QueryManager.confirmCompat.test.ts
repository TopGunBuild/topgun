/**
 * Wire compatibility of the server's own-write confirm (TG-LIVE-008) with the
 * current client, which reads no QUERY_UPDATE stamp.
 *
 * The server confirms a connection's own LWW write on each of its live queries
 * with an ordinary stamped QUERY_UPDATE: a delta of the key, or, when the write
 * gives the query no delta of it, a `LEAVE` of the key with a nil value — the
 * confirm entry — which the stage may fold into an `UPDATE` when the key enters
 * the query before the pump. An own LWW REMOVE's `LEAVE` on the writer's
 * queries carries the stamp too. None of them is a new change type or message
 * type, so a client that ignores the stamp must end at the rows it holds.
 *
 * Every frame here is built byte for byte as `encode_query_update` writes it
 * (a five-field payload, `stamp` last), decoded with the client's msgpack
 * decoder, checked against the shared schema and routed as SyncEngine routes
 * a QUERY_UPDATE. The handles' change trackers are never reset.
 *
 * A live snapshot `QUERY_RESP` may also carry `watermark`, the stamp below
 * which it covers every write, and `ownStamps`, the connection's own writes it
 * captured; the current client reads neither, so a snapshot with them must
 * give the same rows and events as the same snapshot without them.
 */

import {
  deserialize,
  serialize,
  QueryRespMessageSchema,
  QueryUpdateMessageSchema,
} from '@topgunbuild/core';
import type { QueryRespPayload, QueryUpdatePayload } from '@topgunbuild/core';
import { QueryManager } from '../sync/QueryManager';
import type { IStorageAdapter } from '../IStorageAdapter';
import { QueryHandle } from '../QueryHandle';
import type { SyncEngine } from '../SyncEngine';

const syncEngine = {
  subscribeToQuery: jest.fn(),
  unsubscribeFromQuery: jest.fn(),
  runLocalQuery: jest.fn().mockResolvedValue([]),
} as unknown as SyncEngine;

function storageAdapter(): IStorageAdapter {
  return {
    initialize: jest.fn().mockResolvedValue(undefined),
    close: jest.fn().mockResolvedValue(undefined),
    get: jest.fn().mockResolvedValue(undefined),
    put: jest.fn().mockResolvedValue(undefined),
    remove: jest.fn().mockResolvedValue(undefined),
    getMeta: jest.fn().mockResolvedValue(undefined),
    setMeta: jest.fn().mockResolvedValue(undefined),
    batchPut: jest.fn().mockResolvedValue(undefined),
    appendOpLog: jest.fn().mockResolvedValue(1),
    getPendingOps: jest.fn().mockResolvedValue([]),
    markOpsSynced: jest.fn().mockResolvedValue(undefined),
    deleteOp: jest.fn().mockResolvedValue(undefined),
    commitWrite: jest.fn().mockResolvedValue(1),
    getAllKeys: jest.fn().mockResolvedValue([]),
    getAllMetaKeys: jest.fn().mockResolvedValue([]),
  };
}

// --- Frames as the server encodes them ---

/** A MessagePack string header and its UTF-8 bytes, as rmp writes it. */
function str(s: string): number[] {
  const bytes = [...Buffer.from(s, 'utf8')];
  if (bytes.length < 32) return [0xa0 | bytes.length, ...bytes];
  if (bytes.length < 256) return [0xd9, bytes.length, ...bytes];
  return [0xda, bytes.length >> 8, bytes.length & 0xff, ...bytes];
}

/** A MessagePack unsigned integer in its shortest form, as rmp writes it. */
function uint(n: number): number[] {
  if (n < 0x80) return [n];
  if (n <= 0xff) return [0xcc, n];
  if (n <= 0xffff) return [0xcd, n >> 8, n & 0xff];
  if (n <= 0xffffffff)
    return [0xce, (n >>> 24) & 0xff, (n >> 16) & 0xff, (n >> 8) & 0xff, n & 0xff];
  const big = BigInt(n);
  const out = [0xcf];
  for (let shift = 56n; shift >= 0n; shift -= 8n) out.push(Number((big >> shift) & 0xffn));
  return out;
}

const NIL = [0xc0];

interface Stamp {
  millis: number;
  counter: number;
  nodeId: string;
}

/**
 * `QUERY_UPDATE` as `encode_query_update` writes it: the tag, then a payload
 * of four fields, five with the stamp, which comes last.
 */
function queryUpdateFrame(
  queryId: string,
  key: string,
  value: number[],
  changeType: string,
  stamp?: Stamp,
): Uint8Array {
  const bytes: number[] = [0x82, ...str('type'), ...str('QUERY_UPDATE'), ...str('payload')];
  bytes.push(stamp ? 0x85 : 0x84);
  bytes.push(...str('queryId'), ...str(queryId));
  bytes.push(...str('key'), ...str(key));
  bytes.push(...str('value'), ...value);
  bytes.push(...str('changeType'), ...str(changeType));
  if (stamp) {
    bytes.push(...str('stamp'), 0x83);
    bytes.push(...str('millis'), ...uint(stamp.millis));
    bytes.push(...str('counter'), ...uint(stamp.counter));
    bytes.push(...str('nodeId'), ...str(stamp.nodeId));
  }
  return new Uint8Array(bytes);
}

/** The change type the server sends a confirm entry as: an ordinary `LEAVE`. */
const CONFIRM_CHANGE_TYPE = 'LEAVE';

/** A row of the handles here. */
type Row = { v: string };

const STAMP: Stamp = { millis: 1_766_181_600_123, counter: 7, nodeId: 'node-1' };

/** A confirm entry: a stamped `LEAVE` of the key with a nil value. */
function confirmFrame(queryId: string, key: string): Uint8Array {
  return queryUpdateFrame(queryId, key, NIL, CONFIRM_CHANGE_TYPE, STAMP);
}

/** A value's bytes as the server sends them: its MessagePack encoding. */
function valueBytes(value: unknown): number[] {
  return [...serialize(value)];
}

/** Decodes a frame and checks it against the shared schema. */
function decode(frame: Uint8Array): QueryUpdatePayload {
  const parsed = QueryUpdateMessageSchema.safeParse(deserialize(frame));
  expect(parsed.success).toBe(true);
  if (!parsed.success) throw parsed.error;
  return parsed.data.payload;
}

/** A MessagePack map or array header for fewer than 16 entries. */
function fix(base: number, n: number): number[] {
  if (n >= 16) throw new Error('a fixmap or fixarray holds at most 15 entries');
  return [base | n];
}

/** A stamp's three fields, as rmp writes a `Timestamp` or a `KeyStamp`'s. */
function stampFields(stamp: Stamp): number[] {
  return [
    ...str('millis'),
    ...uint(stamp.millis),
    ...str('counter'),
    ...uint(stamp.counter),
    ...str('nodeId'),
    ...str(stamp.nodeId),
  ];
}

/**
 * `QUERY_RESP` as the server writes a live snapshot: `queryId`, `results`, and
 * `watermark` and `ownStamps` last when given, in the order of the payload
 * struct, each `ownStamps` entry a flat `{key, millis, counter, nodeId}`.
 */
function queryRespFrame(
  queryId: string,
  rows: Record<string, unknown>,
  covered?: { watermark: Stamp; ownStamps: Array<{ key: string } & Stamp> },
): Uint8Array {
  const bytes: number[] = [0x82, ...str('type'), ...str('QUERY_RESP'), ...str('payload')];
  bytes.push(...fix(0x80, covered ? 4 : 2));
  bytes.push(...str('queryId'), ...str(queryId));
  const entries = Object.entries(rows);
  bytes.push(...str('results'), ...fix(0x90, entries.length));
  for (const [key, value] of entries) {
    bytes.push(0x82, ...str('key'), ...str(key), ...str('value'), ...valueBytes(value));
  }
  if (covered) {
    bytes.push(...str('watermark'), 0x83, ...stampFields(covered.watermark));
    bytes.push(...str('ownStamps'), ...fix(0x90, covered.ownStamps.length));
    for (const { key, ...stamp } of covered.ownStamps) {
      bytes.push(0x84, ...str('key'), ...str(key), ...stampFields(stamp));
    }
  }
  return new Uint8Array(bytes);
}

const WATERMARK: Stamp = { millis: 1_766_181_600_200, counter: 0, nodeId: 'node-1' };
const COVERED = { watermark: WATERMARK, ownStamps: [{ key: 'k', ...STAMP }] };

describe('own-write confirm and snapshot watermark frames on the current client (TG-LIVE-008)', () => {
  let manager: QueryManager;
  let wireIds: Map<string, QueryHandle<Row>>;

  beforeEach(() => {
    jest.useFakeTimers();
    wireIds = new Map();
    manager = new QueryManager({
      storageAdapter: storageAdapter(),
      sendMessage: jest.fn((message: { type: string; payload: { queryId: string } }) => {
        if (message.type === 'QUERY_SUB') {
          const owner = manager.handleOf(message.payload.queryId);
          if (owner) wireIds.set(message.payload.queryId, owner);
        }
        return true;
      }),
      isAuthenticated: () => true,
    });
  });

  afterEach(() => {
    jest.useRealTimers();
  });

  /** The wire id of the handle's last QUERY_SUB. */
  function wireIdOf(handle: QueryHandle<Row>): string {
    const ids = [...wireIds].filter(([, owner]) => owner === handle).map(([id]) => id);
    if (ids.length === 0) throw new Error(`no QUERY_SUB was sent for ${handle.id}`);
    return ids[ids.length - 1];
  }

  /**
   * A live handle that has received its snapshot `rows`, with every emission
   * of the snapshot delivered and its change events consumed; returns the
   * listeners that count what comes after.
   */
  function settled(rows: Record<string, { v: string }>) {
    const handle = new QueryHandle<Row>(syncEngine, 'm', {});
    manager.subscribeToQuery(handle);
    const wireId = wireIdOf(handle);
    const onDelta = jest.fn();
    const onResults = jest.fn();
    handle.onDelta(onDelta);
    handle.subscribe(onResults);
    manager.handleQueryResp({
      queryId: wireId,
      results: Object.entries(rows).map(([key, value]) => ({ key, value })),
    });
    jest.runAllTimers();
    handle.consumeChanges();
    onDelta.mockClear();
    onResults.mockClear();
    return { handle, wireId, onDelta, onResults };
  }

  function rowsOf(handle: QueryHandle<Row>): Record<string, unknown> {
    return Object.fromEntries(handle.getSnapshot().map((row) => [row._key, row.v]));
  }

  test('(a) a confirm LEAVE of a key the handle does not hold changes nothing', () => {
    const { handle, wireId, onDelta, onResults } = settled({ a: { v: '1' } });

    manager.handleQueryUpdate(decode(confirmFrame(wireId, 'k')));
    jest.runAllTimers();

    expect(rowsOf(handle)).toEqual({ a: '1' });
    expect(handle.getPendingChanges()).toEqual([]);
    expect(onDelta).not.toHaveBeenCalled();
    expect(onResults).not.toHaveBeenCalled();
  });

  test('(b) a confirm folded to UPDATE with a deep-equal value changes nothing', () => {
    const { handle, wireId, onDelta, onResults } = settled({ a: { v: '1' }, k: { v: 'x' } });

    const folded = queryUpdateFrame(wireId, 'k', valueBytes({ v: 'x' }), 'UPDATE', STAMP);
    manager.handleQueryUpdate(decode(folded));
    jest.runAllTimers();

    expect(rowsOf(handle)).toEqual({ a: '1', k: 'x' });
    expect(handle.getPendingChanges()).toEqual([]);
    expect(onDelta).not.toHaveBeenCalled();
    expect(onResults).not.toHaveBeenCalled();
  });

  test('(e) the schema accepts a confirm frame and an own stamped REMOVE frame', () => {
    const confirm = deserialize(confirmFrame('q-1', 'k'));
    const confirmParsed = QueryUpdateMessageSchema.safeParse(confirm);
    expect(confirmParsed.success).toBe(true);
    expect(confirmParsed.success && confirmParsed.data.payload).toMatchObject({
      queryId: 'q-1',
      key: 'k',
      value: null,
      changeType: 'LEAVE',
    });

    // An own REMOVE's LEAVE on the writer's query is the same frame, of a key
    // the query held: it removes the row as an unstamped LEAVE does.
    const { handle, wireId } = settled({ a: { v: '1' }, k: { v: 'x' } });
    const remove = decode(queryUpdateFrame(wireId, 'k', NIL, 'LEAVE', STAMP));
    expect(remove).toMatchObject({ key: 'k', value: null, changeType: 'LEAVE' });
    manager.handleQueryUpdate(remove);
    jest.runAllTimers();
    expect(rowsOf(handle)).toEqual({ a: '1' });
  });

  test('(c) a snapshot with watermark and ownStamps gives the rows and events of one without', () => {
    const outcome = (covered?: typeof COVERED) => {
      const { handle, wireId, onDelta, onResults } = settled({ a: { v: '1' }, b: { v: '2' } });
      const frame = queryRespFrame(wireId, { a: { v: '1' }, k: { v: 'x' } }, covered);
      // Routed as SyncEngine routes it: the decoded payload, fields and all.
      manager.handleQueryResp(deserialize<{ payload: QueryRespPayload }>(frame).payload);
      jest.runAllTimers();
      return {
        rows: rowsOf(handle),
        changes: handle.consumeChanges(),
        deltas: onDelta.mock.calls,
        results: onResults.mock.calls,
      };
    };

    const plain = outcome();
    expect(plain.rows).toEqual({ a: '1', k: 'x' });
    expect(plain.changes.length).toBeGreaterThan(0);
    expect(outcome(COVERED)).toEqual(plain);
  });

  test('(e) the schema accepts a snapshot with watermark and ownStamps', () => {
    const raw = deserialize<{ payload: Record<string, unknown> }>(
      queryRespFrame('q-1', { k: { v: 'x' } }, COVERED),
    );
    expect(raw.payload).toMatchObject({
      watermark: WATERMARK,
      ownStamps: [{ key: 'k', ...STAMP }],
    });
    const parsed = QueryRespMessageSchema.safeParse(raw);
    expect(parsed.success).toBe(true);
    expect(parsed.success && parsed.data.payload).toMatchObject({
      queryId: 'q-1',
      results: [{ key: 'k', value: { v: 'x' } }],
    });
    const plain = deserialize<{ payload: Record<string, unknown> }>(
      queryRespFrame('q-1', { k: { v: 'x' } }),
    );
    expect(raw.payload).toEqual({
      ...plain.payload,
      watermark: WATERMARK,
      ownStamps: [{ key: 'k', ...STAMP }],
    });
  });

  test('a stamped frame decodes to the payload of the same frame without its stamp', () => {
    const stamped = deserialize<{ payload: Record<string, unknown> }>(
      queryUpdateFrame('q-1', 'k', valueBytes({ v: 'x' }), 'UPDATE', STAMP),
    );
    const plain = deserialize<{ payload: Record<string, unknown> }>(
      queryUpdateFrame('q-1', 'k', valueBytes({ v: 'x' }), 'UPDATE'),
    );
    expect(stamped.payload).toEqual({ ...plain.payload, stamp: STAMP });
  });
});
