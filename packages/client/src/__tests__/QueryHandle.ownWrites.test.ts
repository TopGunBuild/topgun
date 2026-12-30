/**
 * Own LWW writes in the live queries of the client that made them (TG-LIVE-008):
 * shown at once, held against every older delivery, and resolved by the server's
 * own statement that the query's stream has passed them.
 *
 * The query manager and its handles run over scripted frames, each one a frame the
 * server may send. "Never shows X" is asserted over every emission, every change
 * event and the synchronous snapshot after every event, not only over the last one.
 */

import type { QueryRespPayload } from '@topgunbuild/core';
import { QueryHandle } from '../QueryHandle';
import type { OwnWrite, QueryFilter, QueryResultItem } from '../QueryHandle';
import type { ChangeEvent } from '../ChangeTracker';
import type { IStorageAdapter } from '../IStorageAdapter';
import { QueryManager } from '../sync/QueryManager';
import { SyncState } from '../SyncState';
import type { SyncEngine } from '../SyncEngine';
import { QueryOnceLocalError } from '../errors/QueryOnceError';
import { TopGunClient } from '../TopGunClient';

type Row = Record<string, unknown>;
type Rows = Record<string, Row>;
interface Stamp {
  millis: number;
  counter: number;
  nodeId: string;
}

const MAP = 'm';

/** The server's stamp number `n`. */
const at = (n: number): Stamp => ({ millis: 1_766_181_600_000 + n, counter: 0, nodeId: 'n1' });

const turn = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

/** A shown list as `{ key: row }` pairs in order, without the `_key` the handle adds. */
const listed = (rows: QueryResultItem<Row>[]): [string, Row][] =>
  rows.map(({ _key, ...row }) => [_key, row as Row]);

/** The query manager with a storage it reads and a connection the test scripts. */
class Scene {
  readonly kv = new Map<string, unknown>();
  /** Every storage read waits for it. */
  storageGate: Promise<void> = Promise.resolve();
  online = true;
  readonly manager: QueryManager;
  private readonly wireIds = new Map<QueryHandle<Row>, string>();
  private lastSub: QueryHandle<Row> | undefined;

  constructor() {
    this.manager = new QueryManager({
      storageAdapter: {
        getAllKeys: async () => {
          await this.storageGate;
          return [...this.kv.keys()];
        },
        get: async (key: string) => ({ value: this.kv.get(key) }),
      } as unknown as IStorageAdapter,
      isAuthenticated: () => this.online,
      sendMessage: (message: { type: string; payload: { queryId: string } }) => {
        if (message.type === 'QUERY_SUB') {
          this.lastSub = this.manager.handleOf(message.payload.queryId)!;
          this.wireIds.set(this.lastSub, message.payload.queryId);
        }
        return true;
      },
    });
  }

  /** The part of the engine a handle calls. */
  get engine(): SyncEngine {
    return {
      storage: { opened: Promise.resolve() },
      subscribeToQuery: (q: QueryHandle<Row>) => this.manager.subscribeToQuery(q),
      unsubscribeFromQuery: (id: string) => this.manager.unsubscribeFromQuery(id),
      runLocalQuery: (map: string, filter: QueryFilter) => this.manager.runLocalQuery(map, filter),
      getConnectionState: () => SyncState.CONNECTED,
    } as unknown as SyncEngine;
  }

  /** A live handle with one listener, and everything it ever showed. */
  view(filter: QueryFilter = {}): View {
    return new View(this, new QueryHandle<Row>(this.engine, MAP, filter));
  }

  /** The current QUERY_SUB's id of a handle. */
  wireId(handle: QueryHandle<Row>): string {
    const id = this.wireIds.get(handle);
    if (!id) throw new Error('no QUERY_SUB was sent for the handle');
    return id;
  }

  /**
   * The page `loadMore` asked for: its temporary handle subscribes in the same step.
   * `meanwhile` runs after the server read the page and before the page arrives.
   */
  async loadPage(view: View, rows: Rows, meanwhile = () => {}): Promise<void> {
    const loaded = view.handle.loadMore();
    const page = this.lastSub!;
    expect(page).not.toBe(view.handle);
    meanwhile();
    this.respond(page, rows, {});
    await loaded;
    view.note();
  }

  respond(handle: QueryHandle<Row>, rows: Rows, more: Partial<QueryRespPayload>): void {
    this.manager.handleQueryResp({
      queryId: this.wireId(handle),
      results: Object.entries(rows).map(([key, value]) => ({ key, value })),
      ...more,
    });
  }

  private nextId = 1;

  /** An own write that reached the op log; `value` undefined is a REMOVE. Returns its op id. */
  write(key: string, value?: Row): string {
    const opId = String(this.nextId++);
    this.manager.ownWriteLogged(this.manager.ownWriteMade(MAP, key, value), opId);
    return opId;
  }

  /** An own write whose commit has not returned yet. */
  uncommitted(key: string, value: Row): OwnWrite | undefined {
    return this.manager.ownWriteMade(MAP, key, value);
  }

  /** An OP_ACK as the engine reports it: its stamps, then the ids it accepts. */
  ack(opId: string, stamp?: Stamp, replay = false): void {
    if (stamp) this.manager.ownWriteStamped(opId, stamp, replay);
    this.manager.ownWriteAccepted(opId);
  }
}

class View {
  readonly emissions: [string, Row][][] = [];
  readonly deltas: ChangeEvent<Row>[] = [];
  /** The synchronous snapshot after each scripted event. */
  readonly snapshots: [string, Row][][] = [];
  unsubscribe: () => void;

  constructor(
    private readonly scene: Scene,
    readonly handle: QueryHandle<Row>,
  ) {
    this.handle.onDelta((changes) => this.deltas.push(...changes));
    this.unsubscribe = this.subscribe();
  }

  subscribe(): () => void {
    return this.handle.subscribe((rows) => this.emissions.push(listed(rows)));
  }

  /** The live query's answer. */
  snapshot(rows: Rows, more: Partial<QueryRespPayload> = {}): void {
    this.scene.respond(this.handle, rows, more);
    this.note();
  }

  /** A QUERY_UPDATE with a row. */
  frame(key: string, value: Row, stamp?: Stamp, changeType: 'ENTER' | 'UPDATE' = 'UPDATE'): void {
    this.scene.manager.handleQueryUpdate({
      queryId: this.scene.wireId(this.handle),
      key,
      value,
      changeType,
      stamp,
    });
    this.note();
  }

  leave(key: string, stamp?: Stamp): void {
    this.scene.manager.handleQueryUpdate({
      queryId: this.scene.wireId(this.handle),
      key,
      value: null,
      changeType: 'LEAVE',
      stamp,
    });
    this.note();
  }

  note(): void {
    this.snapshots.push(this.rows());
  }

  rows(): [string, Row][] {
    return listed(this.handle.getSnapshot());
  }

  /** The row of `key` now; undefined when it is not shown. */
  row(key: string): Row | undefined {
    return Object.fromEntries(this.rows())[key];
  }

  /** The different rows `key` is shown with from here on, in any list or change event. */
  watch(key: string): { everyRow(): (Row | undefined)[] } {
    this.snapshots.length = 0;
    const emissions = this.emissions.length;
    const deltas = this.deltas.length;
    return {
      everyRow: () => {
        this.note();
        const lists = [...this.snapshots, ...this.emissions.slice(emissions)];
        const shown = [
          ...lists.map((rows) => Object.fromEntries(rows)[key]),
          ...this.deltas
            .slice(deltas)
            .filter((change) => change.key === key)
            .map((change) => change.value),
        ];
        return [...new Map(shown.map((row) => [JSON.stringify(row), row])).values()];
      },
    };
  }

  /** The keys whose row the handle knows not to be the live stream's. */
  marked(): string[] {
    return [...(this.handle as unknown as { sources: Map<string, unknown> }).sources.keys()];
  }

  /** How many own writes the handle still holds. */
  held(): number {
    const { overlays } = this.handle as unknown as { overlays: Map<string, { ops: unknown[] }> };
    return [...overlays.values()].reduce((sum, { ops }) => sum + ops.length, 0);
  }
}

const V0 = { v: 'before' };
const W = { v: 'own' };
const F = { v: 'foreign' };

describe('own writes in a live query (TG-LIVE-008)', () => {
  let scene: Scene;
  beforeEach(() => {
    scene = new Scene();
  });

  /** A view whose first answer holds `rows`, taken at stamp 10. */
  function answered(rows: Rows, filter: QueryFilter = {}, more: Partial<QueryRespPayload> = {}) {
    const view = scene.view(filter);
    view.snapshot(rows, { watermark: at(10), ...more });
    return view;
  }

  describe('what a write shows', () => {
    test('a write enters a limited window only when its place is inside it', async () => {
      const window = () =>
        answered({ a: { n: 10 }, b: { n: 20 } }, { sort: { n: 'asc' }, limit: 2 });

      const first = window();
      scene.write('k', { n: 5 });
      await turn();
      expect(first.emissions.at(-1)?.map(([key]) => key)).toEqual(['k', 'a']);

      const last = window();
      last.deltas.length = 0;
      scene.write('z', { n: 30 });
      await turn();
      expect(last.deltas).toEqual([]);
      expect(last.rows().map(([key]) => key)).toEqual(['a', 'b']);
      expect(last.handle.getSnapshotMeta().hasEmitted).toBe(true);

      // The key's own old row does not count against its new place.
      const moved = window();
      scene.write('b', { n: 1 });
      await turn();
      expect(moved.emissions.at(-1)).toEqual([
        ['b', { n: 1 }],
        ['a', { n: 10 }],
      ]);
      const stays = window();
      scene.write('b', { n: 40 });
      expect(stays.rows().map(([key]) => key)).toEqual(['a', 'b']);
    });

    test('rows from storage and own rows hold only the projected fields', async () => {
      const stored = { title: 'stored', body: 'long' };
      scene.kv.set(`${MAP}:s`, stored);
      scene.online = false;
      const view = scene.view({ fields: ['title'], where: { body: 'long' } });
      await turn();
      await turn();
      expect(view.emissions.at(-1)).toEqual([['s', { title: 'stored' }]]);

      scene.write('k', { title: 'own', body: 'long' });
      await turn();
      expect(view.emissions.at(-1)).toEqual([
        ['k', { title: 'own' }],
        ['s', { title: 'stored' }],
      ]);

      // The client's own engine is replaced by the scene's before it is used.
      const unused = {
        initialize: async () => {},
        getMeta: async () => undefined,
        getPendingOps: async () => [],
        getAllMetaKeys: async () => [],
        getAllKeys: async () => [],
        close: async () => {},
      } as unknown as IStorageAdapter;
      const client = new TopGunClient({ storage: unused });
      (client as unknown as { syncEngine: SyncEngine }).syncEngine.close();
      (client as unknown as { syncEngine: SyncEngine }).syncEngine = scene.engine;
      const local = await client
        .queryOnce(MAP, { fields: ['title'] }, { allowLocal: true, timeoutMs: 20 })
        .catch((err: unknown) => err);
      expect(local).toBeInstanceOf(QueryOnceLocalError);
      expect((local as QueryOnceLocalError<Row>).localData).toEqual([
        { _key: 's', title: 'stored' },
      ]);
    });

    test('a caller that writes its object again after changing it in place makes a change', async () => {
      class Todo {
        n = 1;
        tags = ['x'];
        bytes = new Uint8Array([1]);
      }
      for (const value of [{ n: 1, tags: ['x'], bytes: new Uint8Array([1]) }, new Todo()]) {
        const view = answered({});
        view.deltas.length = 0;
        const asRow = value as unknown as Row;
        scene.write('k', asRow);
        value.n = 2;
        scene.write('k', asRow);
        value.tags.push('y');
        scene.write('k', asRow);
        value.bytes[0] = 2;
        scene.write('k', asRow);
        await turn();
        expect(view.deltas.map((change) => change.type)).toEqual([
          'add',
          'update',
          'update',
          'update',
        ]);
        expect(view.deltas[0].value).toMatchObject({ n: 1, tags: ['x'] });
      }
    });
  });

  describe('the frame that passes a write', () => {
    test('older frames never show while the write is unresolved; its own frame resolves it', async () => {
      const view = answered({ k: V0 });
      const shown = view.watch('k');
      const op = scene.write('k', W);
      view.frame('k', { v: 'own, earlier' }, at(11));
      await turn();
      view.frame('k', F, at(12));
      await turn();
      scene.ack(op, at(20));
      view.frame('k', { v: 'foreign, older' }, at(19));
      await turn();
      expect(shown.everyRow()).toEqual([W]);

      view.frame('k', W, at(20));
      expect(view.held()).toBe(0);
      view.frame('k', F, at(21));
      expect(view.row('k')).toEqual(F);
      await turn();
      expect(view.emissions.at(-1)).toEqual([['k', F]]);
    });

    test('the frame before its ack: the ack resolves the write', () => {
      const view = answered({ k: V0 });
      const op = scene.write('k', W);
      view.frame('k', W, at(20));
      expect(view.held()).toBe(1);
      scene.ack(op, at(20));
      expect(view.held()).toBe(0);
      expect(view.row('k')).toEqual(W);
    });

    test('a foreign frame above the stamp before the ack shows at the ack', () => {
      const view = answered({ k: V0 });
      const op = scene.write('k', W);
      view.frame('k', F, at(21));
      expect(view.row('k')).toEqual(W);
      scene.ack(op, at(20));
      expect(view.row('k')).toEqual(F);
    });

    test('a merged LEAVE above the stamp before the ack takes the row out at the ack', () => {
      const view = answered({});
      const op = scene.write('k', W);
      view.leave('k', at(21));
      expect(view.row('k')).toEqual(W);
      scene.ack(op, at(20));
      expect(view.row('k')).toBeUndefined();
      expect(view.held()).toBe(0);
    });

    test('the confirm LEAVE of a write the filter rejects, before or after its ack', () => {
      for (const early of [true, false]) {
        const view = answered({ k: { done: false } }, { where: { done: false } });
        const op = scene.write('k', { done: true });
        expect(view.row('k')).toBeUndefined();
        if (early) view.leave('k', at(20));
        scene.ack(op, at(20));
        if (!early) view.leave('k', at(20));
        expect(view.held()).toBe(0);
        expect(view.row('k')).toBeUndefined();
        view.unsubscribe();
      }
    });
  });

  describe('the snapshot that passes a write', () => {
    /** A write acknowledged at 20 on a view that is subscribed again on the same connection. */
    function acked() {
      const view = answered({ k: V0 });
      const shown = view.watch('k');
      scene.ack(scene.write('k', W), at(20));
      scene.manager.subscribeToQuery(view.handle);
      return { view, shown };
    }

    test('a frame at exactly the stamp passes, one just below does not', () => {
      const { view } = acked();
      view.snapshot({ k: V0 }, { watermark: at(15) });
      view.frame('k', V0, at(19));
      expect(view.held()).toBe(1);
      view.frame('k', F, at(20));
      expect(view.row('k')).toEqual(F);
    });

    test('ownStamps of the key passes, below the watermark or not, on the snapshot row', () => {
      const { view, shown } = acked();
      view.snapshot({ k: F }, { watermark: at(15), ownStamps: [{ key: 'k', ...at(20) }] });
      expect(view.held()).toBe(0);
      expect(view.row('k')).toEqual(F);
      expect(shown.everyRow()).not.toContainEqual(V0);
    });

    test('a watermark above the stamp passes, one at the stamp does not', () => {
      const { view } = acked();
      view.snapshot({ k: V0 }, { watermark: at(20) });
      expect(view.held()).toBe(1);
      expect(view.row('k')).toEqual(W);
      scene.manager.subscribeToQuery(view.handle);
      view.snapshot({ k: W }, { watermark: at(21) });
      expect(view.held()).toBe(0);
      expect(view.row('k')).toEqual(W);
    });

    test('a snapshot scanned before the write never shows its row', async () => {
      const { view, shown } = acked();
      view.snapshot({ k: V0, other: F }, { watermark: at(19) });
      await turn();
      expect(view.held()).toBe(1);
      expect(view.row('other')).toEqual(F);
      expect(shown.everyRow()).toEqual([W]);
    });

    test('an answer without a watermark and an overflow that resubscribes pass nothing', async () => {
      const { view, shown } = acked();
      view.snapshot({ k: V0 });
      expect(view.held()).toBe(1);
      view.snapshot({}, { code: 'QUERY_SNAPSHOT_OVERFLOW', error: 'too many changes' });
      await turn();
      expect(view.held()).toBe(1);
      expect(view.handle.getError()).toBeNull();
      expect(shown.everyRow()).toEqual([W]);
      scene.manager.close();
    });

    test('a limited answer that covers the write and lacks the key takes the row out', () => {
      const { view } = acked();
      view.snapshot({ a: F }, { watermark: at(30), hasMore: true });
      expect(view.held()).toBe(0);
      expect(view.rows()).toEqual([['a', F]]);
    });
  });

  describe('several own writes of one key', () => {
    test('the LEAVE of an earlier write never takes out the row a later one put back', () => {
      const open = { done: false, by: 'server' };
      const view = answered({ k: open }, { where: { done: false } });
      const first = scene.write('k', { done: true });
      expect(view.row('k')).toBeUndefined();
      const second = scene.write('k', { done: false, by: 'own' });
      const shown = view.watch('k');
      scene.ack(first, at(20));
      scene.ack(second, at(21));
      view.leave('k', at(20));
      expect(view.held()).toBe(1);
      view.frame('k', { done: false, by: 'own' }, at(21), 'ENTER');
      expect(view.held()).toBe(0);
      expect(shown.everyRow()).toEqual([{ done: false, by: 'own' }]);
    });

    test('a passed write takes the unanswered ones before it', () => {
      const view = answered({ k: V0 });
      scene.write('k', { v: 'first' });
      scene.ack(scene.write('k', { v: 'second' }), at(21));
      view.frame('k', { v: 'second' }, at(21));
      expect(view.held()).toBe(0);
      view.frame('k', F, at(22));
      expect(view.row('k')).toEqual(F);
    });

    test('the server applied them in the other order: the last applied one ends up shown', () => {
      const view = answered({ k: V0 });
      const first = scene.write('k', { v: 'first' });
      const second = scene.write('k', { v: 'second' });
      scene.ack(second, at(20));
      scene.ack(first, at(21));
      view.frame('k', { v: 'second' }, at(20));
      expect(view.held()).toBe(0);
      expect(view.row('k')).toEqual({ v: 'second' });
      view.frame('k', { v: 'first' }, at(21));
      expect(view.row('k')).toEqual({ v: 'first' });
    });
  });

  describe('an own edit of a loaded row', () => {
    const paged: QueryFilter = { sort: { n: 'asc' }, limit: 2 };

    /** Page one holds `a` and `b`, page two `c` and `d`; the server's window is page one. */
    async function twoPages() {
      const view = answered({ a: { n: 1 }, b: { n: 2 } }, paged, {
        hasMore: true,
        nextCursor: 'page-2',
      });
      await scene.loadPage(view, { c: { n: 3 }, d: { n: 4 } });
      expect(view.rows().map(([key]) => key)).toEqual(['a', 'b', 'c', 'd']);
      return view;
    }

    test('its confirm LEAVE keeps the row, again after a second edit; a REMOVE takes it out', async () => {
      const view = await twoPages();
      const shown = view.watch('c');
      scene.ack(scene.write('c', { n: 3, v: 'edit' }), at(20));
      view.leave('c', at(20));
      expect(view.held()).toBe(0);
      expect(view.row('c')).toEqual({ n: 3, v: 'edit' });

      // This time the confirm beats the ack.
      const second = scene.write('c', { n: 3, v: 'again' });
      view.leave('c', at(21));
      scene.ack(second, at(21));
      expect(view.held()).toBe(0);
      expect(view.row('c')).toEqual({ n: 3, v: 'again' });
      await turn();
      expect(shown.everyRow()).not.toContain(undefined);

      scene.ack(scene.write('c'), at(22));
      view.leave('c', at(22));
      expect(view.held()).toBe(0);
      expect(view.row('c')).toBeUndefined();
    });

    test('it entered the first page and another client removed it: the row leaves', async () => {
      const view = await twoPages();
      const op = scene.write('c', { n: 0 });
      view.frame('c', { n: 0 }, at(20));
      view.leave('c');
      scene.ack(op, at(20));
      expect(view.held()).toBe(0);
      expect(view.row('c')).toBeUndefined();
    });

    test('a first-page key whose own update merged with its removal leaves', async () => {
      for (const early of [true, false]) {
        const view = await twoPages();
        const op = scene.write('a', { n: 1, v: 'edit' });
        if (early) view.leave('a', at(20));
        scene.ack(op, at(20));
        if (!early) view.leave('a', at(20));
        expect(view.held()).toBe(0);
        expect(view.row('a')).toBeUndefined();
        view.unsubscribe();
      }
    });

    test('a snapshot that captured the write and lacks the key: the row leaves', async () => {
      const view = await twoPages();
      const op = scene.write('c', { n: 3, v: 'edit' });
      scene.manager.subscribeToQuery(view.handle);
      view.snapshot(
        { a: { n: 1 }, b: { n: 2 } },
        { watermark: at(30), ownStamps: [{ key: 'c', ...at(20) }] },
      );
      scene.ack(op, at(20));
      expect(view.held()).toBe(0);
      expect(view.row('c')).toBeUndefined();
    });

    test("a replay's LEAVE says only what the query holds now: the row leaves", async () => {
      const view = await twoPages();
      const op = scene.write('c', { n: 3, v: 'edit' });
      scene.ack(op, at(20), true);
      view.leave('c', at(20));
      expect(view.held()).toBe(0);
      expect(view.row('c')).toBeUndefined();
    });
  });

  describe('a page that arrives late', () => {
    const window: QueryFilter = { sort: { n: 'asc' }, limit: 2 };
    const first = { a: { n: 1 }, b: { n: 2 } };
    const stale = { n: 3, v: 'stale' };
    const live = { n: 0, v: 'live' };

    test('replaces no row the live stream gave after the page was read', async () => {
      const view = answered(first, window, { hasMore: true, nextCursor: 'page-2' });
      await scene.loadPage(view, { c: stale, d: { n: 4 } }, () => {
        view.frame('c', live, at(20), 'ENTER');
      });
      expect(view.rows()).toEqual([
        ['c', live],
        ['a', { n: 1 }],
        ['b', { n: 2 }],
        ['d', { n: 4 }],
      ]);
      // Nor does it make the row a loaded one: the window's LEAVE still takes it out.
      scene.ack(scene.write('c', { n: 5 }), at(21));
      view.leave('c', at(21));
      expect(view.row('c')).toBeUndefined();
    });

    test('nor the one below an own write that is resolved after the page', async () => {
      const view = answered(first, window, { hasMore: true, nextCursor: 'page-2' });
      let op = '';
      await scene.loadPage(view, { c: stale }, () => {
        op = scene.write('c', live);
        view.frame('c', live, at(20), 'ENTER');
      });
      scene.ack(op, at(20));
      expect(view.held()).toBe(0);
      expect(view.row('c')).toEqual(live);
    });

    test('a loaded row that was removed is no loaded row when its key is written again', async () => {
      const view = answered(first, window, { hasMore: true, nextCursor: 'page-2' });
      await scene.loadPage(view, { c: { n: 3 } });
      scene.ack(scene.write('c'), at(20));
      view.leave('c', at(20));
      expect(view.marked()).toEqual([]);
      scene.ack(scene.write('c', { n: 9 }), at(21));
      view.leave('c', at(21));
      expect(view.row('c')).toBeUndefined();
    });
  });

  describe('the pre-load from storage', () => {
    test('the first emission holds the stored rows and the own write, not its stored value', async () => {
      scene.online = false;
      scene.kv.set(`${MAP}:a`, F).set(`${MAP}:k`, V0);
      let release = () => {};
      scene.storageGate = new Promise((resolve) => (release = resolve));
      const view = scene.view();
      const write = scene.uncommitted('k', W);
      await turn();
      await turn();
      expect(view.emissions).toEqual([]);
      expect(view.handle.getSnapshotMeta().hasEmitted).toBe(false);
      expect(view.row('k')).toEqual(W);
      release();
      await turn();
      expect(view.emissions).toEqual([
        [
          ['a', F],
          ['k', W],
        ],
      ]);
      expect(view.deltas).toHaveLength(2);

      scene.manager.ownWriteFailed(write);
      await turn();
      expect(view.emissions.at(-1)).toEqual([
        ['a', F],
        ['k', V0],
      ]);
    });

    test('a pre-load that fails ends the wait', async () => {
      scene.online = false;
      scene.storageGate = Promise.reject(new Error('storage is broken'));
      scene.storageGate.catch(() => {});
      const view = scene.view();
      scene.write('k', W);
      await turn();
      await turn();
      expect(view.emissions).toEqual([[['k', W]]]);
    });

    test.each([
      ['by a server that confirms no write', false],
      ['on a query the server refused', true],
    ])('a scan older than an own write accepted %s does not undo it', async (_, refused) => {
      scene.kv.set(`${MAP}:a`, F).set(`${MAP}:k`, V0).set(`${MAP}:removed`, V0);
      let release = () => {};
      scene.storageGate = new Promise((resolve) => (release = resolve));
      const view = scene.view();
      if (refused) view.snapshot({}, { code: 'QUERY_FAILED', error: 'not allowed' });
      const stamp = refused ? at(20) : undefined;
      scene.ack(scene.write('k', W), stamp);
      scene.ack(scene.write('removed'), stamp);
      expect(view.held()).toBe(0);
      release();
      await turn();
      const rows = [
        ['a', F],
        ['k', W],
      ];
      expect(view.emissions).toEqual([rows]);
      // The REMOVE leaves nothing behind once no scan can bring its row back.
      expect(view.marked()).toEqual(['k', 'a']);
      scene.kv.delete(`${MAP}:removed`);
      view.subscribe();
      await turn();
      expect(view.rows()).toEqual(rows);
    });

    test('a second listener waits for the first list too', async () => {
      scene.online = false;
      scene.kv.set(`${MAP}:a`, F);
      const view = scene.view();
      scene.write('k', W);
      const second: string[][] = [];
      view.handle.subscribe((rows) => second.push(rows.map((row) => row._key)));
      expect(second).toEqual([]);
      await turn();
      expect(second.length).toBeGreaterThan(0);
      for (const keys of [...second, ...view.emissions.map((rows) => rows.map(([key]) => key))]) {
        expect(keys).toEqual(['a', 'k']);
      }
    });

    test('a write that fails after the last listener left is gone when one comes back', async () => {
      scene.online = false;
      scene.kv.set(`${MAP}:k`, V0);
      const view = scene.view();
      await turn();
      const write = scene.uncommitted('k', W);
      expect(view.row('k')).toEqual(W);
      view.unsubscribe();
      scene.manager.ownWriteFailed(write);
      view.subscribe();
      await turn();
      expect(view.emissions.at(-1)).toEqual([['k', V0]]);
    });

    test.each([
      ['with older rows in storage', false],
      ['when storage cannot be read', true],
    ])('a listener that comes back offline is given the retained rows, %s', async (_, broken) => {
      const view = answered({ k: { v: 'server' } });
      await turn();
      view.unsubscribe();
      scene.online = false;
      scene.kv.set(`${MAP}:k`, V0);
      if (broken) {
        scene.storageGate = Promise.reject(new Error('storage is broken'));
        scene.storageGate.catch(() => {});
      }
      const before = view.emissions.length;
      view.subscribe();
      await turn();
      await turn();
      expect(view.emissions.slice(before)).toEqual([[['k', { v: 'server' }]]]);
    });

    test("the server's answer ends the wait and the pre-load after it", async () => {
      scene.kv.set(`${MAP}:deleted`, V0);
      let release = () => {};
      scene.storageGate = new Promise((resolve) => (release = resolve));
      const view = scene.view();
      scene.write('k', W);
      view.snapshot({}, { watermark: at(10) });
      expect(view.emissions).toEqual([[['k', W]]]);
      release();
      await turn();
      expect(view.rows()).toEqual([['k', W]]);
    });

    test('a handle answered with no rows and subscribed again offline shows the stored rows', async () => {
      const view = answered({});
      await turn();
      view.unsubscribe();
      scene.online = false;
      scene.kv.set(`${MAP}:a`, F);
      view.subscribe();
      await turn();
      expect(view.emissions.at(-1)).toEqual([['a', F]]);
    });

    test('older stored rows replace no row the server gave, and bring no deleted one back', async () => {
      const view = answered({ k: V0 });
      view.frame('k', { v: 'second' }, at(11));
      await turn();
      view.unsubscribe();
      scene.online = false;
      scene.kv.set(`${MAP}:k`, V0).set(`${MAP}:deleted`, F);
      const shown = view.watch('k');
      view.subscribe();
      await turn();
      await turn();
      expect(shown.everyRow()).toEqual([{ v: 'second' }]);
      expect(view.rows()).toEqual([['k', { v: 'second' }]]);

      // Nor with an own write over it: the server's row is still the one below.
      const write = scene.uncommitted('k', W);
      view.subscribe();
      await turn();
      scene.manager.ownWriteFailed(write);
      expect(view.rows()).toEqual([['k', { v: 'second' }]]);
    });
  });

  describe('a query the server does not serve', () => {
    const keys = Array.from({ length: 20 }, (_, i) => `k${i}`);

    /** Writes each key and acknowledges it: shown, and nothing held for it. */
    function writeAll(view: View): void {
      keys.forEach((key, i) => {
        const op = scene.write(key, W);
        expect(view.row(key)).toEqual(W);
        scene.ack(op, at(100 + i));
        expect(view.held()).toBe(0);
        expect(view.row(key)).toEqual(W);
      });
    }

    test('after a refusal every acknowledged write stays shown and none is held', async () => {
      const view = scene.view();
      const early = scene.write('early', W);
      const pending = scene.write('pending', W);
      scene.ack(early, at(20));
      expect(view.held()).toBe(2);
      view.snapshot({}, { code: 'QUERY_FAILED', error: 'not allowed' });
      expect(view.handle.getError()).not.toBeNull();
      expect(view.held()).toBe(1);
      scene.ack(pending, at(21));
      expect(view.held()).toBe(0);
      writeAll(view);
      expect(view.rows()).toHaveLength(keys.length + 2);
      await turn();
      expect(view.emissions.at(-1)).toHaveLength(keys.length + 2);
    });

    test('the same once the overflow resubscribes run out, and not before', async () => {
      jest.useFakeTimers();
      try {
        const view = answered({ k: V0 });
        scene.ack(scene.write('k', W), at(20));
        const overflow = async () => {
          // The pair of an overflow: its snapshot, then the answer that voids it.
          view.snapshot({ k: V0 });
          view.snapshot({}, { code: 'QUERY_SNAPSHOT_OVERFLOW', error: 'too many changes' });
        };
        for (let resubscribes = 3; resubscribes > 0; resubscribes--) {
          await overflow();
          expect(view.held()).toBe(1);
          expect(view.row('k')).toEqual(W);
          await jest.advanceTimersByTimeAsync(5_000);
        }
        await overflow();
        expect(view.handle.getError()).not.toBeNull();
        expect(view.held()).toBe(0);
        expect(view.row('k')).toEqual(W);
        writeAll(view);
      } finally {
        jest.useRealTimers();
      }
    });
  });

  test('own rows made and removed on a server that confirms no write leave no trace', async () => {
    const view = answered({});
    for (let i = 0; i < 100; i++) {
      scene.ack(scene.write(`k${i}`, W));
      scene.ack(scene.write(`k${i}`));
    }
    await turn();
    expect(view.rows()).toEqual([]);
    expect(view.marked()).toEqual([]);
  });

  describe('a lost connection', () => {
    test('the next snapshot resolves an accepted write whatever its stamps, and no other', () => {
      const view = answered({ k: V0 }, {}, { watermark: at(100) });
      const accepted = scene.write('k', W);
      scene.ack(accepted, at(200));
      const unanswered = scene.write('u', W);
      view.frame('u', V0, at(150));
      const shown = [view.watch('k'), view.watch('u')];

      scene.manager.onConnectionLost();
      scene.manager.resubscribeAll();
      // The restarted server's clock is behind: this ack is below the old watermark
      // and below the old frame.
      scene.ack(unanswered, at(50));
      expect(view.held()).toBe(2);
      view.snapshot({ k: W, u: V0 }, { watermark: at(40) });
      expect(view.held()).toBe(1);
      view.frame('u', W, at(50));
      expect(view.held()).toBe(0);
      expect(shown.map((s) => s.everyRow())).toEqual([[W], [W]]);
    });
  });

  describe('events that must not resolve or replace', () => {
    test('a handle that lost its last listener keeps no write and no watermark', async () => {
      const view = answered({ k: V0 }, {}, { watermark: at(100) });
      scene.write('k', { v: 'first' });
      await turn();
      expect(view.held()).toBe(1);
      view.unsubscribe();
      expect(view.held()).toBe(0);

      // Meanwhile the server restarted with a clock behind.
      view.subscribe();
      const op = scene.write('k', W);
      const shown = view.watch('k');
      scene.ack(op, at(50));
      expect(view.held()).toBe(1);
      view.snapshot({ k: W }, { watermark: at(60) });
      await turn();
      expect(view.held()).toBe(0);
      expect(shown.everyRow()).toEqual([W]);
    });

    test('a loaded page moves only the row below an own write', async () => {
      const view = answered({ a: F }, {}, { hasMore: true, nextCursor: 'page-2' });
      const op = scene.write('k', W);
      await scene.loadPage(view, { k: V0, z: F });
      expect(view.row('k')).toEqual(W);
      expect(view.row('z')).toEqual(F);
      scene.manager.ownWriteRefused(op);
      expect(view.row('k')).toEqual(V0);
    });

    test('a second stamp does not replace the first', () => {
      const view = answered({ k: V0 });
      const op = scene.write('k', W);
      scene.ack(op, at(20));
      scene.ack(op, at(30), true);
      expect(view.held()).toBe(1);
      view.frame('k', W, at(20));
      expect(view.held()).toBe(0);
    });

    test('a refusal of a write that was already accepted changes nothing', () => {
      const view = answered({ k: V0 });
      const op = scene.write('k', W);
      scene.ack(op, at(20));
      scene.manager.ownWriteRefused(op);
      expect(view.held()).toBe(1);
      expect(view.row('k')).toEqual(W);
    });
  });
});
