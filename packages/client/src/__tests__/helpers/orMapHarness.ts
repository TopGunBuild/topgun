/**
 * What the tests of the stored state of OR-Maps run a client on: a storage whose
 * calls a test can hold, fail or cut, a transport it scripts, and a server that
 * answers a map's sync from a snapshot it takes when it handles the sync init.
 *
 * The test file replaces `NullConnectionProvider` with `Wire`, so that the real
 * `TopGunClient` and the real engine run on it.
 */
import { HLC, ORMap, deserialize, serialize } from '@topgunbuild/core';
import type { ORMapRecord, Timestamp } from '@topgunbuild/core';
import type { IStorageAdapter, OpLogEntry, StorageMutation } from '../../IStorageAdapter';

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded frames are read field by field
export type Frame = any;

const realSetImmediate = setImmediate;
/** Lets everything run that waits for nothing but earlier steps. */
export const settle = async (rounds = 4): Promise<void> => {
  for (let i = 0; i < rounds; i++) await new Promise<void>((next) => realSetImmediate(next));
};

export interface StorageCall {
  op: string;
  /** The key read or written, the map key of an op row, or the row ids deleted. */
  key: string;
  value?: unknown;
}

/** What survives a crash. */
export class Disk {
  readonly kv = new Map<string, unknown>();
  readonly meta = new Map<string, unknown>([['__sys__:ormapBackfillDone', true]]);
  readonly rows = new Map<number, Record<string, unknown>>();
  nextId = 1;

  /** Everything stored, comparable; row ids and stamps included. */
  image(): unknown {
    const sorted = (map: Map<unknown, unknown>) =>
      [...map].sort(([a], [b]) => (String(a) < String(b) ? -1 : 1));
    return structuredClone([sorted(this.kv), sorted(this.meta), sorted(this.rows)]);
  }

  seedMap(
    name: string,
    lists: Record<string, ORMapRecord<unknown>[]>,
    tombstones: Record<string, string[]> = {},
    bucketKeyOf?: (key: string) => string,
  ): void {
    this.meta.set(`__sys__:${name}:ormap`, 1);
    for (const [key, records] of Object.entries(lists)) this.kv.set(`${name}:${key}`, records);
    const tags = Object.values(tombstones).flat();
    if (tags.length > 0) this.meta.set(`__sys__:${name}:tombstones`, tags);
    if (!bucketKeyOf) return;
    for (const [key, attributed] of Object.entries(tombstones)) {
      const bucketKey = bucketKeyOf(key);
      const pairs = (this.meta.get(bucketKey) as unknown[] | undefined) ?? [];
      this.meta.set(bucketKey, [...pairs, [key, attributed]]);
    }
  }
}

/**
 * One session's view of a `Disk`. Writes take effect in the order of the calls and
 * reads see the writes issued before them, as with IndexedDB. `gate` is awaited before
 * a call takes effect (a read: before it answers) and may reject. After `cut` nothing
 * takes effect and no call ends: the process is gone.
 */
export class Storage implements IStorageAdapter {
  readonly calls: StorageCall[] = [];
  gate: (call: StorageCall) => Promise<void> | void = () => undefined;
  private isCut = false;
  private turn: Promise<unknown> = Promise.resolve();

  constructor(readonly disk: Disk) {}

  cut(): void {
    this.isCut = true;
  }

  private async pass(call: StorageCall): Promise<void> {
    await this.gate(call);
    if (this.isCut) await new Promise<never>(() => undefined);
  }

  private read<T>(call: StorageCall, take: () => T): Promise<T> {
    this.calls.push(call);
    return (async () => {
      await this.turn;
      const value = structuredClone(take());
      await this.pass(call);
      return value;
    })();
  }

  private write<T>(call: StorageCall, apply: () => T): Promise<T> {
    this.calls.push(call);
    const earlier = this.turn;
    const done = (async () => {
      const passed = this.pass(call);
      passed.catch(() => undefined);
      await earlier;
      await passed;
      return apply();
    })();
    this.turn = done.catch(() => undefined);
    return done;
  }

  initialize = async () => undefined;
  close = async () => undefined;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- stored values have any shape
  get = (key: string): Promise<any> => this.read({ op: 'get', key }, () => this.disk.kv.get(key));
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- stored values have any shape
  getMeta = (key: string): Promise<any> =>
    this.read({ op: 'getMeta', key }, () => this.disk.meta.get(key));
  getAllKeys = () => this.read({ op: 'getAllKeys', key: '' }, () => [...this.disk.kv.keys()]);
  getAllMetaKeys = () =>
    this.read({ op: 'getAllMetaKeys', key: '' }, () => [...this.disk.meta.keys()]);
  getPendingOps = () =>
    this.read(
      { op: 'getPendingOps', key: '' },
      () => [...this.disk.rows.values()] as unknown as OpLogEntry[],
    );
  put = (key: string, value: unknown): Promise<void> => {
    const stored = structuredClone(value);
    return this.write({ op: 'put', key, value: stored }, () => void this.disk.kv.set(key, stored));
  };
  remove = (key: string): Promise<void> =>
    this.write({ op: 'remove', key }, () => void this.disk.kv.delete(key));
  setMeta = (key: string, value: unknown): Promise<void> => {
    const stored = structuredClone(value);
    return this.write(
      { op: 'setMeta', key, value: stored },
      () => void this.disk.meta.set(key, stored),
    );
  };
  batchPut = async (entries: Map<string, unknown>): Promise<void> => {
    for (const [key, value] of entries) await this.put(key, value);
  };
  commitWrite = (mutations: StorageMutation[], op: Omit<OpLogEntry, 'id'>): Promise<number> => {
    const stored = structuredClone(mutations);
    const row = structuredClone(op) as unknown as Record<string, unknown>;
    return this.write({ op: 'commit', key: op.key, value: stored }, () => {
      for (const m of stored) {
        const target = m.store === 'meta' ? this.disk.meta : this.disk.kv;
        if (m.type === 'remove') target.delete(m.key);
        else target.set(m.key, m.value);
      }
      const id = this.disk.nextId++;
      this.disk.rows.set(id, { ...row, id });
      return id;
    });
  };
  appendOpLog = (op: Omit<OpLogEntry, 'id'>): Promise<number> => this.commitWrite([], op);
  deleteOps = (ids: number[]): Promise<void> =>
    this.write({ op: 'deleteOps', key: ids.join() }, () => {
      for (const id of ids) this.disk.rows.delete(id);
    });
  deleteOp = (id: number): Promise<void> => this.deleteOps([id]);

  /** The storage writes since `from`, op rows and row deletes left out. */
  entryWrites(from = 0): StorageCall[] {
    return this.calls
      .slice(from)
      .filter(
        (call) =>
          ['put', 'remove', 'setMeta'].includes(call.op) && call.key !== 'lastSyncTimestamp',
      );
  }

  /**
   * Holds every call `matches` takes, from now on. `reached` resolves with the first one;
   * `open` lets all go; `fail` rejects those held and those to come.
   */
  hold(matches: (call: StorageCall) => boolean) {
    let open!: () => void;
    let fail!: (err: Error) => void;
    let reach!: (call: StorageCall) => void;
    const opened = new Promise<void>((resolve, reject) => {
      open = resolve;
      fail = reject;
    });
    opened.catch(() => undefined);
    const reached = new Promise<StorageCall>((resolve) => (reach = resolve));
    const held: StorageCall[] = [];
    const next = this.gate;
    this.gate = async (call) => {
      if (matches(call)) {
        held.push(call);
        reach(call);
        await opened;
      }
      await next(call);
    };
    return { open, fail, reached, held };
  }
}

/** The transport of one client, and the test's end of it. */
export class Wire {
  /** The wire the next client gets. */
  static next: Wire | undefined;

  readonly sent: Frame[] = [];
  transport: 'websocket' | 'http' = 'websocket';
  /** Called with each frame before it is handed over; a throw refuses it. */
  onSend: (frame: Frame) => void = () => undefined;
  private readonly handlers = new Map<string, Set<(...args: unknown[]) => void>>();
  private open = false;

  constructor() {
    const next = Wire.next;
    Wire.next = undefined;
    // The client gets the wire the test made.
    if (next) return next;
  }

  connect = async () => undefined;
  close = async () => undefined;
  getConnection = () => undefined;
  getAnyConnection = () => undefined;
  isConnected = () => this.open;
  getConnectedNodes = () => (this.open ? ['node'] : []);
  forceReconnect = () => undefined;
  off = () => undefined;
  on = (event: string, handler: (...args: unknown[]) => void) => {
    const all = this.handlers.get(event) ?? new Set();
    this.handlers.set(event, all.add(handler));
  };
  send = (data: Uint8Array) => {
    if (!this.open) throw new Error('not connected');
    const frame = deserialize(data) as Frame;
    this.onSend(frame);
    this.sent.push(frame);
  };

  private emit(event: string, ...args: unknown[]): void {
    this.handlers.get(event)?.forEach((handler) => handler(...args));
  }
  say(message: Frame): void {
    this.emit('message', 'node', new Uint8Array(serialize(message)).buffer);
  }
  /** Opens a socket and says nothing on it. */
  openSocket(): void {
    this.open = true;
    this.emit('connected', 'node');
  }
  /** Opens a socket and admits the client on it. */
  admit(): void {
    this.openSocket();
    if (this.transport === 'websocket') this.say({ type: 'DEVICE_ACK' });
  }
  lose(): void {
    this.open = false;
    this.emit('disconnected', 'node');
  }

  of = (type: string): Frame[] => this.sent.filter((frame) => frame.type === type);
  /** Every op sent, in order, resends included. */
  ops = (): Frame[] => this.of('OP_BATCH').flatMap((frame) => frame.payload.ops);
  /** The names of the OR-Maps an init was sent for, in order. */
  inits = (): string[] => this.of('ORMAP_SYNC_INIT').map((frame) => frame.mapName);
  accept(...ids: Array<string | number>): void {
    this.say({
      type: 'OP_ACK',
      payload: {
        lastId: String(ids[ids.length - 1]),
        results: ids.map((id) => ({
          opId: String(id),
          success: true,
          achievedLevel: 'APPLIED',
        })),
      },
    });
  }
  event(eventType: 'OR_ADD' | 'OR_REMOVE', mapName: string, key: string, rest: Frame): void {
    this.say({ type: 'SERVER_EVENT', payload: { mapName, eventType, key, ...rest } });
  }
}

interface Snapshot {
  map: ORMap<string, unknown>;
  epoch: number;
}

/**
 * The OR half of a server: per map its records and tombstones, one epoch per tombstone,
 * and per connection and map a snapshot taken when the sync init is handled, which the
 * whole walk is served from. It keeps a mark of every op it applied and acknowledges a
 * resend of one without applying it (TG-SYNC-005).
 */
export class ServerModel {
  readonly maps = new Map<string, ORMap<string, unknown>>();
  readonly tombstoneEpochs = new Map<string, { mapName: string; epoch: number }>();
  epoch = 1;
  private readonly marks = new Set<string>();
  private snapshots = new Map<string, Snapshot>();
  /** Adds acknowledged as replays, whose tag this server holds in no form any more. */
  readonly skippedPruned = new Set<string>();
  /** Adds applied for the first time after the tombstone of their tag was pruned. */
  readonly appliedLate = new Set<string>();
  private readonly pruned = new Set<string>();
  /**
   * Tags whose tombstone was pruned although the device never confirmed it, because the
   * device was forgotten.
   */
  readonly forgotten = new Set<string>();

  constructor(private readonly now: () => number = Date.now) {}

  private readonly hlc = new HLC('server', { clockSource: { now: () => this.now() } });

  map(name: string): ORMap<string, unknown> {
    let map = this.maps.get(name);
    if (!map) this.maps.set(name, (map = new ORMap<string, unknown>(this.hlc)));
    return map;
  }

  record(value: unknown): ORMapRecord<unknown> {
    const timestamp = this.hlc.now();
    return { value, timestamp, tag: HLC.toString(timestamp) };
  }

  tombstone(mapName: string, key: string, tag: string): number {
    if (!this.map(mapName).isTombstoned(tag)) {
      this.tombstoneEpochs.set(tag, { mapName, epoch: ++this.epoch });
    }
    this.map(mapName).applyTombstone(tag, key);
    return this.epoch;
  }

  /** Forgets a tombstone: no device it waits for is left. */
  prune(mapName: string, tag: string, isForgotten = false): void {
    const old = this.map(mapName);
    const pruned = new ORMap<string, unknown>(this.hlc);
    const { items, keyTombstones } = old.getSnapshot();
    for (const [k, records] of items) for (const r of records.values()) pruned.apply(k, r);
    for (const [k, tags] of keyTombstones) {
      for (const t of tags) if (t !== tag) pruned.applyTombstone(t, k);
    }
    this.maps.set(mapName, pruned);
    this.tombstoneEpochs.delete(tag);
    this.pruned.add(tag);
    if (isForgotten) this.forgotten.add(tag);
  }

  /** Applies an op once. */
  apply(op: Frame): void {
    const mark = `${op.opOrigin}/${op.id}`;
    const map = this.map(op.mapName);
    if (this.marks.has(mark)) {
      if (op.opType === 'OR_ADD') {
        const { tag } = op.orRecord;
        const isGone = !map.isTombstoned(tag) && !map.isLive(tag);
        if (isGone && this.forgotten.has(tag)) {
          this.skippedPruned.add(tag);
        }
      }
      return;
    }
    this.marks.add(mark);
    if (op.opType === 'OR_ADD') {
      if (this.pruned.has(op.orRecord.tag)) this.appliedLate.add(op.orRecord.tag);
      map.apply(op.key, op.orRecord);
    }
    if (op.opType === 'OR_REMOVE') this.tombstone(op.mapName, op.key, op.orTag);
  }

  newConnection(): void {
    this.snapshots = new Map();
  }

  /** Handles an init: the snapshot is as old as this step. Returns the root's frame. */
  init(frame: Frame, fullResync: boolean, timestamp?: Timestamp): Frame {
    const map = new ORMap<string, unknown>(this.hlc);
    const { items, keyTombstones } = this.map(frame.mapName).getSnapshot();
    for (const [key, records] of items) for (const r of records.values()) map.apply(key, r);
    for (const [key, tags] of keyTombstones) for (const tag of tags) map.applyTombstone(tag, key);
    this.snapshots.set(frame.mapName, { map, epoch: this.epoch });
    return {
      type: 'ORMAP_SYNC_RESP_ROOT',
      payload: {
        mapName: frame.mapName,
        rootHash: map.getMerkleTree().getRootHash(),
        coveringEpoch: this.epoch,
        ...(fullResync && { fullResync }),
        timestamp: timestamp ?? this.hlc.now(),
      },
    };
  }

  /** The answer to a request of a walk; nothing for a path the snapshot has no node for. */
  walk({ payload: { mapName, path } }: Frame): Frame | undefined {
    const snapshot = this.snapshots.get(mapName);
    const node = snapshot?.map.getMerkleTree().getNode(path);
    if (!snapshot || !node) return undefined;
    if (!node.entries) {
      const buckets = snapshot.map.getMerkleTree().getBuckets(path);
      if (path === '' && Object.keys(buckets).length === 0) return undefined;
      return { type: 'ORMAP_SYNC_RESP_BUCKETS', payload: { mapName, path, buckets } };
    }
    const entries = [...node.entries.keys()].map((key) => ({
      key,
      records: [...(snapshot.map.getRecordsMap(key)?.values() ?? [])],
      tombstones: [...snapshot.map.getKeyTombstones(key)],
    }));
    return {
      type: 'ORMAP_SYNC_RESP_LEAF',
      payload: { mapName, path, coveringEpoch: snapshot.epoch, entries },
    };
  }

  push({ payload: { mapName, entries } }: Frame): void {
    for (const { key, records, tombstones } of entries) {
      for (const tag of tombstones) this.tombstone(mapName, key, tag);
      for (const record of records) this.map(mapName).apply(key, record);
    }
  }
}
