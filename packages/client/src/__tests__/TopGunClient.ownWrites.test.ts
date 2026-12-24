/**
 * Own LWW writes in live queries, through `TopGunClient` and the real sync engine
 * (TG-LIVE-008): what the engine tells the queries, and when. The rules of one
 * query are `QueryHandle.ownWrites.test.ts`.
 *
 * The server is scripted on the other end of a mock WebSocket and sends only frames
 * a server may send. "Never shows X" is asserted over every emission, every change
 * event and the synchronous rows after every frame, not only over the last one.
 */

import { deserialize, serialize } from '@topgunbuild/core';
import type { PredicateNode, QueryRespPayload } from '@topgunbuild/core';
import { BackpressureError } from '../errors/BackpressureError';
import type { ChangeEvent } from '../ChangeTracker';
import type { IStorageAdapter, OpLogEntry, StorageMutation } from '../IStorageAdapter';
import { QueryHandle } from '../QueryHandle';
import type { QueryFilter } from '../QueryHandle';
import type { SyncEngine } from '../SyncEngine';
import { TopGunClient } from '../TopGunClient';
import type { TopGunClientConfig } from '../TopGunClient';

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

const turns = async (count = 3) => {
  for (let i = 0; i < count; i++) await new Promise((resolve) => setTimeout(resolve, 0));
};

async function until(what: string, probe: () => boolean): Promise<void> {
  const deadline = Date.now() + 5_000;
  while (!probe()) {
    if (Date.now() > deadline) throw new Error(`${what}: not within 5 s`);
    await turns(1);
  }
}

/** The server's end of one connection. */
class Socket {
  static all: Socket[] = [];
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 3;

  readyState = Socket.CONNECTING;
  binaryType = 'blob';
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer }) => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  onerror: ((error: unknown) => void) | null = null;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded frames of every type
  readonly received: any[] = [];

  constructor(readonly url: string) {
    Socket.all.push(this);
    setTimeout(() => {
      if (this.readyState !== Socket.CONNECTING) return;
      this.readyState = Socket.OPEN;
      this.onopen?.();
    }, 0);
  }

  send(data: Uint8Array): void {
    this.received.push(deserialize(data));
  }

  close(): void {
    if (this.readyState === Socket.CLOSED) return;
    this.readyState = Socket.CLOSED;
    this.onclose?.({ code: 1006 });
  }

  /** Every op this connection carried, in the order it came. */
  ops(): { id: string; opType: string }[] {
    return this.received
      .filter((frame) => frame.type === 'OP_BATCH')
      .flatMap((frame) => frame.payload.ops);
  }
}

class MemoryStorage implements IStorageAdapter {
  readonly kv = new Map<string, unknown>();
  readonly rows = new Map<number, OpLogEntry>();
  lastId = 0;
  /** Awaited inside `commitWrite`; a rejection fails the commit. */
  commit: () => Promise<void> = async () => {};
  /** Held between the read of the pending ops and its answer. */
  loaded: Promise<void> = Promise.resolve();

  async initialize(): Promise<void> {}
  async close(): Promise<void> {}
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the adapter returns stored values of any shape
  async get(key: string): Promise<any> {
    return this.kv.get(key);
  }
  async put(key: string, value: unknown): Promise<void> {
    this.kv.set(key, value);
  }
  async remove(key: string): Promise<void> {
    this.kv.delete(key);
  }
  async getMeta(): Promise<undefined> {
    return undefined;
  }
  async setMeta(): Promise<void> {}
  async batchPut(entries: Map<string, unknown>): Promise<void> {
    for (const [key, value] of entries) this.kv.set(key, value);
  }
  async appendOpLog(op: Omit<OpLogEntry, 'id'>): Promise<number> {
    this.rows.set(++this.lastId, { ...op, id: this.lastId } as OpLogEntry);
    return this.lastId;
  }
  async getPendingOps(): Promise<OpLogEntry[]> {
    const rows = [...this.rows.values()];
    await this.loaded;
    return rows;
  }
  async deleteOp(id: number): Promise<void> {
    this.rows.delete(id);
  }
  async commitWrite(mutations: StorageMutation[], op: Omit<OpLogEntry, 'id'>): Promise<number> {
    await this.commit();
    for (const mutation of mutations) {
      if (mutation.store === 'kv' && mutation.type === 'put') {
        this.kv.set(mutation.key, mutation.value);
      }
    }
    return this.appendOpLog(op);
  }
  async getAllKeys(): Promise<string[]> {
    return [...this.kv.keys()];
  }
  async getAllMetaKeys(): Promise<string[]> {
    return [];
  }
}

interface Ack {
  stamps?: Record<string, Stamp>;
  replayStamps?: Record<string, Stamp>;
  /** An acknowledgement that lists the ops it accepts, instead of naming a sent batch. */
  results?: string[];
}

/** One client and the server it talks to. */
class Scene {
  readonly storage = new MemoryStorage();
  client!: TopGunClient;

  open(config: Partial<TopGunClientConfig> = {}): void {
    this.client = new TopGunClient({
      nodeId: 'device',
      storage: this.storage,
      backoff: { initialDelayMs: 20, maxDelayMs: 20 },
      ...config,
    });
  }

  /** A client on its first connection. */
  async online(config: Partial<TopGunClientConfig> = {}): Promise<void> {
    this.open({ serverUrl: 'ws://server', ...config });
    this.client.setAuthToken('token');
    await this.admitted(0);
  }

  get socket(): Socket {
    return Socket.all[Socket.all.length - 1];
  }

  /** Answers the handshake of the connection after the first `known`. */
  async admitted(known: number): Promise<void> {
    await until('a new connection', () => Socket.all.length > known);
    await until('its AUTH', () => this.socket.received.some((frame) => frame.type === 'AUTH'));
    this.say({ type: 'AUTH_ACK' });
    await turns();
  }

  /** The connection drops, and the next one is authenticated. */
  async reconnect(): Promise<void> {
    const known = Socket.all.length;
    this.socket.close();
    await this.admitted(known);
  }

  say(message: unknown): void {
    this.socket.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
  }

  get engine(): SyncEngine {
    return (this.client as unknown as { syncEngine: SyncEngine }).syncEngine;
  }

  view(filter: QueryFilter = {}, mapName = MAP): View {
    return new View(this, this.client.query<Row>(mapName, filter));
  }

  /** The id of the handle's current QUERY_SUB. */
  wireId(handle: QueryHandle<Row>): string {
    const { wireIds } = (
      this.engine as unknown as { queryManager: { wireIds: Map<string, string> } }
    ).queryManager;
    const id = wireIds.get(handle.id);
    if (!id) throw new Error('no QUERY_SUB was sent for the handle');
    return id;
  }

  /** Writes through the public map, commits, and returns the op's id. */
  async write(key: string, value?: Row): Promise<string> {
    const map = this.client.getMap<string, Row>(MAP);
    if (value === undefined) map.remove(key);
    else map.set(key, value);
    await turns();
    return String(this.storage.lastId);
  }

  ack(lastId: string, { stamps, replayStamps, results }: Ack = {}): void {
    const entries = (named: Record<string, Stamp>) =>
      Object.entries(named).map(([opId, stamp]) => ({ opId, ...stamp }));
    this.say({
      type: 'OP_ACK',
      payload: {
        lastId,
        achievedLevel: 'MEMORY',
        ...(stamps && { stamps: entries(stamps) }),
        ...(replayStamps && { replayStamps: entries(replayStamps) }),
        ...(results && {
          results: results.map((opId) => ({ opId, success: true, achievedLevel: 'MEMORY' })),
        }),
      },
    });
  }

  reject(opId: string, permanent: boolean): void {
    this.say({ type: 'OP_REJECTED', payload: { opId, reason: 'refused', code: 500, permanent } });
  }
}

class View {
  readonly emissions: Rows[] = [];
  readonly deltas: ChangeEvent<Row>[] = [];
  private readonly snapshots: Rows[] = [];

  constructor(
    private readonly scene: Scene,
    readonly handle: QueryHandle<Row>,
  ) {
    handle.onDelta((changes) => this.deltas.push(...changes));
    handle.subscribe((rows) => this.emissions.push(byKey(rows)));
  }

  /** The live query's answer. */
  snapshot(rows: Rows, more: Partial<QueryRespPayload> = {}): void {
    this.scene.say({
      type: 'QUERY_RESP',
      payload: {
        queryId: this.scene.wireId(this.handle),
        results: Object.entries(rows).map(([key, value]) => ({ key, value })),
        ...more,
      },
    });
    this.note();
  }

  /** A QUERY_UPDATE; without a value it is a LEAVE. */
  frame(key: string, value: Row | null, stamp?: Stamp): void {
    this.scene.say({
      type: 'QUERY_UPDATE',
      payload: {
        queryId: this.scene.wireId(this.handle),
        key,
        value,
        changeType: value ? 'UPDATE' : 'LEAVE',
        ...(stamp && { stamp }),
      },
    });
    this.note();
  }

  /** Marks the rows shown now as seen. */
  note(): void {
    this.snapshots.push(this.rows());
  }

  rows(): Rows {
    return byKey(this.handle.getSnapshot());
  }

  row(key: string): Row | undefined {
    return this.rows()[key];
  }

  /** Everything `key` is shown as from now on; `undefined` where a list lacks it. */
  watch(key: string): () => (Row | undefined)[] {
    this.note();
    const from = [this.snapshots.length - 1, this.emissions.length, this.deltas.length];
    return () => {
      this.note();
      const shown = [
        ...this.snapshots.slice(from[0]).map((rows) => rows[key]),
        ...this.emissions.slice(from[1]).map((rows) => rows[key]),
        ...this.deltas
          .slice(from[2])
          .filter((change) => change.key === key)
          .map((change) => change.value),
      ];
      return [...new Map(shown.map((row) => [JSON.stringify(row), row])).values()];
    };
  }

  /** How many own writes the handle still holds. */
  held(): number {
    const { overlays } = this.handle as unknown as { overlays: Map<string, { ops: unknown[] }> };
    return [...overlays.values()].reduce((sum, { ops }) => sum + ops.length, 0);
  }
}

function byKey(rows: (Row & { _key: string })[]): Rows {
  return Object.fromEntries(rows.map(({ _key, ...row }) => [_key, row]));
}

const V0 = { v: 'before' };
const W = { v: 'own' };
const F = { v: 'foreign' };

describe('own writes in live queries, through the client (TG-LIVE-008)', () => {
  let scene: Scene;
  const realWebSocket = global.WebSocket;

  beforeAll(() => {
    global.WebSocket = Socket as unknown as typeof WebSocket;
  });
  afterAll(() => {
    global.WebSocket = realWebSocket;
  });
  beforeEach(() => {
    Socket.all = [];
    scene = new Scene();
  });
  afterEach(async () => {
    await scene.client.close();
  });

  /** An answered view of a connected client, over a snapshot taken at stamp 10. */
  function answered(rows: Rows, filter: QueryFilter = {}): View {
    const view = scene.view(filter);
    view.snapshot(rows, { watermark: at(10) });
    return view;
  }

  describe('what a write shows', () => {
    test('a client that never connected shows each write at once, before it is committed', async () => {
      scene.open();
      const view = scene.view({ where: { done: false } });
      await turns();
      expect(view.emissions).toEqual([{}]);

      const map = scene.client.getMap<string, Row>(MAP);
      // A commit that never returns: nothing may wait for it.
      scene.storage.commit = () => new Promise(() => {});
      map.set('k', { done: false, n: 1 });
      expect(view.rows()).toEqual({ k: { done: false, n: 1 } });
      await turns(1);
      expect(view.emissions).toEqual([{}, { k: { done: false, n: 1 } }]);

      map.set('k', { done: true, n: 1 });
      await turns(1);
      expect(view.emissions.at(-1)).toEqual({});

      for (const n of [2, 3, 4]) {
        map.set('k', { done: false, n });
        await turns(1);
        expect(view.emissions.at(-1)).toEqual({ k: { done: false, n } });
      }

      map.remove('k');
      await turns(1);
      expect(view.emissions).toHaveLength(7);
      expect(view.emissions.at(-1)).toEqual({});
    });

    test('an object changed in place and written again makes a second change', async () => {
      scene.open();
      const view = scene.view();
      await turns();

      const map = scene.client.getMap<string, Row>(MAP);
      const mine = { n: 1 };
      map.set('k', mine);
      mine.n = 2;
      map.set('k', mine);
      await turns(1);
      expect(view.deltas.map(({ type, value }) => [type, value])).toEqual([
        ['add', { n: 1 }],
        ['update', { n: 2 }],
      ]);
      expect(view.emissions.at(-1)).toEqual({ k: { n: 2 } });
    });
  });

  describe('which queries a write reaches', () => {
    test('every live query of the map shows and resolves it by its own rules', async () => {
      await scene.online();
      const rows = { a: { t: 'x', n: 10 }, b: { t: 'x', n: 20 } };
      const all = answered(rows);
      const top = answered(rows, { sort: { n: 'asc' }, limit: 2 });
      const cursor = scene.view({ cursor: 'page-2' });
      cursor.snapshot({ z: { t: 'x', n: 90 } });
      const once = new View(
        scene,
        new QueryHandle<Row>(scene.engine, MAP, {}, { snapshotOnly: true }),
      );
      once.snapshot({ z: { t: 'x', n: 90 } });

      const last = { t: 'x', n: 30 };
      const id = await scene.write('k', last);
      expect(all.row('k')).toEqual(last);
      expect(top.rows()).toEqual(rows);
      scene.ack(id, { stamps: { [id]: at(20) } });
      all.frame('k', last, at(20));
      expect([all.held(), top.held()]).toEqual([0, 1]);
      top.frame('k', null, at(20));
      expect([all.held(), top.held()]).toEqual([0, 0]);

      const first = { t: 'x', n: 1 };
      await scene.write('k', first);
      expect(all.row('k')).toEqual(first);
      expect(top.rows()).toEqual({ k: first, a: rows.a });

      for (const view of [cursor, once]) {
        expect(view.rows()).toEqual({ z: { t: 'x', n: 90 } });
        expect(view.held()).toBe(0);
      }
    });

    test('OR writes open nothing and change no row', async () => {
      await scene.online();
      const view = scene.view({}, 'tags');
      view.snapshot({ k: V0 }, { watermark: at(10) });
      const shown = view.watch('k');

      const tags = scene.client.getORMap<string, string>('tags');
      tags.add('k', 'red');
      expect(view.held()).toBe(0);
      tags.remove('k', 'red');
      expect(view.held()).toBe(0);
      await turns();
      expect(scene.socket.ops().map((op) => op.opType)).toEqual(['OR_ADD']);
      // A tag's remove follows the answer to its add.
      scene.ack(scene.socket.ops()[0].id);
      expect(scene.socket.ops().map((op) => op.opType)).toEqual(['OR_ADD', 'OR_REMOVE']);
      expect(shown()).toEqual([V0]);
    });

    test('a query whose filter throws on the value fails neither the write nor another query', async () => {
      await scene.online();
      const predicate: PredicateNode = { op: 'regex', attribute: 'v', value: '(' };
      const broken = scene.view({ predicate });
      broken.snapshot({}, { watermark: at(10) });
      const view = answered({ k: V0 });

      const id = await scene.write('k', W);
      expect(view.emissions.at(-1)).toEqual({ k: W });
      expect(broken.rows()).toEqual({});
      expect(scene.socket.ops().map((op) => op.id)).toEqual([id]);
      expect(scene.client.getPendingOpsCount()).toBe(1);
    });
  });

  // The device cannot read every pattern the server can. What it cannot read it throws on.
  test('a query whose filter throws shows what the server sends, and breaks nothing', async () => {
    const unhandled: unknown[] = [];
    const note = (error: unknown) => unhandled.push(error);
    process.on('unhandledRejection', note);
    try {
      await scene.online();
      await scene.write('stored', { v: 'жук' });
      const predicate: PredicateNode = { op: 'regex', attribute: 'v', value: '^\\p{Cyrillic}+$' };
      const broken = scene.view({ predicate });
      const hybrid: unknown[] = [];
      scene.client.hybridQuery(MAP, { predicate }).subscribe((rows) => hybrid.push(rows));
      await turns();
      // The first list: none from the device, and the failed read is told to whoever asks.
      expect(broken.emissions).toEqual([]);
      await expect(broken.handle.whenLocalRead()).rejects.toThrow(SyntaxError);

      broken.snapshot({ k: V0 }, { watermark: at(10) });
      expect(broken.rows()).toEqual({ k: V0 });
      broken.frame('k', F, at(15));
      expect(broken.rows()).toEqual({ k: F });

      expect(scene.client.getMap<string, Row>(MAP).set('k', W)).toBeDefined();
      await turns();
      expect(scene.client.getMap(MAP).get('k')).toEqual(W);
      expect(scene.socket.ops()).toHaveLength(2);
      expect(broken.rows()).toEqual({ k: F });
      broken.frame('k', W, at(20));
      expect(broken.rows()).toEqual({ k: W });
      expect(unhandled).toEqual([]);
    } finally {
      process.off('unhandledRejection', note);
    }
  });

  describe('a write that is refused', () => {
    test('the only one gives way to the stream row, with what arrived meanwhile', async () => {
      await scene.online();
      const view = answered({ k: V0 });
      const id = await scene.write('k', W);
      const shown = view.watch('k');
      view.frame('k', F, at(15));
      expect(view.row('k')).toEqual(W);

      scene.reject(id, true);
      await turns();
      expect(view.held()).toBe(0);
      expect(view.emissions.at(-1)).toEqual({ k: F });
      expect(shown()).toEqual([W, F]);
      // The refused value is the application's to deal with: the map keeps it.
      expect(scene.client.getMap(MAP).get('k')).toEqual(W);
    });

    test('the newest gives way to an older one in flight, with its own value', async () => {
      await scene.online();
      const view = answered({ k: V0 });
      const first = await scene.write('k', { v: 'first' });
      const second = await scene.write('k', { v: 'second' });
      scene.reject(second, true);
      await turns();
      expect(view.emissions.at(-1)).toEqual({ k: { v: 'first' } });
      expect(scene.client.getMap(MAP).get('k')).toEqual({ v: 'second' });

      scene.ack(first, { stamps: { [first]: at(20) } });
      view.frame('k', { v: 'first' }, at(20));
      expect(view.held()).toBe(0);
    });

    test('the newest gives way to the stream row when the older one was passed', async () => {
      await scene.online();
      const view = answered({ k: V0 });
      const first = await scene.write('k', { v: 'first' });
      const second = await scene.write('k', { v: 'second' });
      scene.ack(first, { stamps: { [first]: at(20) } });
      view.frame('k', { v: 'first' }, at(20));
      view.frame('k', F, at(21));
      expect(view.row('k')).toEqual({ v: 'second' });

      scene.reject(second, true);
      await turns();
      expect(view.emissions.at(-1)).toEqual({ k: F });
      expect(view.held()).toBe(0);
    });

    test('an older one changes nothing', async () => {
      await scene.online();
      const view = answered({ k: V0 });
      const first = await scene.write('k', { v: 'first' });
      const second = await scene.write('k', { v: 'second' });
      const shown = view.watch('k');
      scene.reject(first, true);
      expect(view.held()).toBe(1);

      scene.ack(second, { stamps: { [second]: at(20) } });
      view.frame('k', { v: 'second' }, at(20));
      await turns();
      expect(view.held()).toBe(0);
      expect(shown()).toEqual([{ v: 'second' }]);
    });

    test('one that back-pressure drops gives way too', async () => {
      await scene.online({ backpressure: { strategy: 'drop-oldest', maxPendingOps: 1 } });
      const view = answered({ k: V0 });
      await scene.write('k', W);
      expect(view.rows()).toEqual({ k: W });
      await scene.write('j', W);
      expect(view.emissions.at(-1)).toEqual({ k: V0, j: W });
      expect(view.held()).toBe(1);
    });

    test('one that never reaches the op log gives way when it fails', async () => {
      await scene.online({ backpressure: { strategy: 'throw', maxPendingOps: 1 } });
      const view = answered({ k: V0 });
      const map = scene.client.getMap<string, Row>(MAP);

      scene.storage.commit = async () => {
        throw new Error('disk full');
      };
      map.set('k', W);
      expect(view.row('k')).toEqual(W);
      await turns();
      expect(view.emissions.at(-1)).toEqual({ k: V0 });
      expect(view.held()).toBe(0);

      scene.storage.commit = async () => {};
      await scene.write('j', W);
      const thrown = jest.spyOn(scene.engine, 'recordOperation');
      map.set('k', W);
      expect(view.row('k')).toEqual(W);
      await expect(thrown.mock.results[0].value).rejects.toBeInstanceOf(BackpressureError);
      await turns();
      expect(view.emissions.at(-1)).toEqual({ k: V0, j: W });
      expect(view.held()).toBe(1);
    });

    test('a transient refusal changes nothing, however often, until the write is accepted', async () => {
      await scene.online();
      const view = answered({ k: V0 });
      const id = await scene.write('k', W);
      const shown = view.watch('k');
      for (const n of [30, 31, 32]) {
        scene.reject(id, false);
        view.snapshot({ k: F }, { watermark: at(n) });
        await turns(1);
      }
      expect(view.held()).toBe(1);

      scene.ack(id, { stamps: { [id]: at(40) } });
      expect(view.held()).toBe(1);
      view.frame('k', W, at(40));
      expect(view.held()).toBe(0);
      await turns();
      expect(shown()).toEqual([W]);
      view.frame('k', F, at(41));
      expect(view.row('k')).toEqual(F);
    });
  });

  describe('a write the server had already applied', () => {
    /** `W` is applied, the connection drops before the ack, and the replay is acked at 40. */
    async function replayed() {
      await scene.online();
      const view = answered({ k: V0 });
      const id = await scene.write('k', W);
      const mine = scene.client.getMap(MAP).getRecord('k')!.timestamp;
      const shown = view.watch('k');
      await scene.reconnect();
      expect(scene.socket.ops().map((op) => op.id)).toEqual([id]);
      scene.ack(id, { replayStamps: { [id]: at(40) } });
      expect(view.held()).toBe(1);
      return { view, shown, mine };
    }
    const recordStamp = () => scene.client.getMap(MAP).getRecord('k')!.timestamp;

    test('is passed by the frame at its cover stamp, not by an earlier snapshot', async () => {
      const { view, shown, mine } = await replayed();
      view.snapshot({ k: V0 }, { watermark: at(39) });
      expect(view.held()).toBe(1);
      view.frame('k', W, at(40));
      expect(view.held()).toBe(0);
      await turns();
      expect(shown()).toEqual([W]);
      expect(recordStamp()).toEqual(mine);
    });

    test('is passed by a snapshot above its cover stamp', async () => {
      const { view, shown, mine } = await replayed();
      view.snapshot({ k: W }, { watermark: at(41) });
      expect(view.held()).toBe(0);
      await turns();
      expect(shown()).toEqual([W]);
      expect(recordStamp()).toEqual(mine);
    });

    test('ends on the newer value its frame carries', async () => {
      const { view, shown, mine } = await replayed();
      view.snapshot({ k: V0 }, { watermark: at(39) });
      view.frame('k', F, at(40));
      expect(view.held()).toBe(0);
      await turns();
      expect(shown()).toEqual([W, F]);
      expect(recordStamp()).toEqual(mine);
    });
  });

  describe('a write accepted with no stamp', () => {
    test('stays shown, and the next change from the server applies at once', async () => {
      await scene.online();
      const view = answered({ k: V0 });
      const id = await scene.write('k', W);
      const shown = view.watch('k');
      scene.ack(id);
      expect(view.held()).toBe(0);
      await turns();
      view.frame('k', F, at(30));
      await turns();
      expect(shown()).toEqual([W, F]);
    });

    test('is every write in cluster mode, where a stamp is no sign of the query', async () => {
      await scene.online();
      const provider = scene.engine as unknown as {
        webSocketManager: { getConnectionProvider(): { sendBatch?: unknown } };
      };
      provider.webSocketManager.getConnectionProvider().sendBatch = (
        ops: { key: string; message: OpLogEntry }[],
        onBatchSent: (opIds: string[]) => void,
      ) => {
        onBatchSent(ops.map(({ message }) => String(message.id)));
        return new Map(ops.map(({ key }) => [key, true]));
      };
      const view = answered({ k: V0 });
      const id = await scene.write('k', W);
      const shown = view.watch('k');
      scene.ack(id, { stamps: { [id]: at(50) } });
      expect(view.held()).toBe(0);
      await turns();
      // Another node's clock may be behind the one that stamped the write.
      view.frame('k', F, at(30));
      await turns();
      expect(shown()).toEqual([W, F]);
    });

    test('is a write made while the stored ops are read: shown at once, sent once after them', async () => {
      const timestamp = at(1);
      scene.storage.rows.set(1, {
        id: 1,
        mapName: MAP,
        opType: 'PUT',
        key: 'k',
        record: { value: F, timestamp },
        timestamp,
        synced: 0,
      } as unknown as OpLogEntry);
      scene.storage.lastId = 1;
      let answer!: () => void;
      scene.storage.loaded = new Promise((resolve) => (answer = resolve));
      await scene.online();
      const view = answered({ k: V0 });
      const shown = view.watch('k');
      const id = await scene.write('k', W);
      expect(view.row('k')).toEqual(W);
      expect(scene.socket.ops()).toEqual([]);
      expect(view.held()).toBe(1);

      answer();
      await turns();
      expect(scene.socket.ops().map((op) => op.id)).toEqual(['1', id]);
      expect(scene.client.getPendingOpsCount()).toBe(2);
      expect(view.held()).toBe(1);
      scene.ack(id);
      expect(view.held()).toBe(0);
      expect(scene.client.getPendingOpsCount()).toBe(0);
      await turns();
      expect(shown()).toEqual([V0, W]);
      expect(scene.socket.ops()).toHaveLength(2);
    });
  });

  describe('a lost connection', () => {
    test('an accepted write ends on the next snapshot, whatever the stamps say', async () => {
      await scene.online();
      const view = answered({ k: V0, lost: V0 });
      const ids = [await scene.write('k', W), await scene.write('lost', W)];
      const unanswered = await scene.write('open', W);
      scene.ack(ids[1], { stamps: { [ids[0]]: at(100), [ids[1]]: at(101) }, results: ids });
      expect(view.held()).toBe(3);

      await scene.reconnect();
      expect(view.rows()).toEqual({ k: W, lost: W, open: W });
      // The restarted server's clock is behind both stamps, and it lost one write.
      view.snapshot({ k: { v: 'server' } }, { watermark: at(50) });
      expect(view.rows()).toEqual({ k: { v: 'server' }, open: W });
      expect(view.held()).toBe(1);

      scene.ack(unanswered, { stamps: { [unanswered]: at(51) } });
      view.frame('open', W, at(51));
      expect(view.held()).toBe(0);
    });

    test('no stamp of the old connection passes a write of the new one', async () => {
      await scene.online();
      const view = scene.view();
      view.snapshot({ byWatermark: V0, bySeen: V0 }, { watermark: at(100) });
      const first = await scene.write('byWatermark', W);
      const second = await scene.write('bySeen', W);
      const shown = [view.watch('byWatermark'), view.watch('bySeen')];
      view.frame('bySeen', F, at(200));

      await scene.reconnect();
      expect(scene.socket.ops().map((op) => op.id)).toEqual([first, second]);
      // The pending ops go out before the queries, so their ack can come first.
      scene.ack(second, { stamps: { [first]: at(50), [second]: at(150) } });
      expect(view.held()).toBe(2);
      view.snapshot({ byWatermark: W, bySeen: W }, { watermark: at(151) });
      expect(view.held()).toBe(0);
      await turns();
      expect(shown.map((rows) => rows())).toEqual([[W], [W]]);
    });

    test('nor does one after resetConnection(), which reports no disconnect', async () => {
      await scene.online();
      const view = scene.view();
      view.snapshot({ k: V0 }, { watermark: at(100) });
      const known = Socket.all.length;
      scene.client.resetConnection();
      const id = await scene.write('k', W);
      const shown = view.watch('k');
      await scene.admitted(known);
      scene.ack(id, { stamps: { [id]: at(50) } });
      expect(view.held()).toBe(1);
      view.snapshot({ k: W }, { watermark: at(51) });
      expect(view.held()).toBe(0);
      await turns();
      expect(shown()).toEqual([W]);
    });
  });
});
