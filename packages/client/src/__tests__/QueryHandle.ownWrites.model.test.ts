/**
 * Own writes in a live query against a small model of the server (TG-LIVE-008), over
 * thousands of seeded random schedules. A schedule interleaves own and foreign PUTs
 * and REMOVEs, the order the server applies them in, frames the server merges, acks
 * that come before or after their frames, refusals, replays, resubscribes, snapshots
 * that captured own writes, lost connections with the server's clock set back, and a
 * pre-load that scans storage at one moment and answers at another.
 *
 * After every step: while a key has an own write that was not refused, the query shows
 * the newest one, or what the server's log holds after it, and never anything older.
 * At the end: the server's rows, no write held, no op id remembered.
 *
 * Each seed is its own schedule, so a failure names the seed and prints its steps.
 */

import type { QueryRespPayload, QueryUpdatePayload, Timestamp } from '@topgunbuild/core';
import type { IStorageAdapter } from '../IStorageAdapter';
import { QueryHandle } from '../QueryHandle';
import { QueryManager } from '../sync/QueryManager';
import type { SyncEngine } from '../SyncEngine';

const SEEDS = 8_000;
const STEPS = 45;
const KEYS = ['a', 'b'];
/** How far the server's clock falls back when the connection is lost. */
const CLOCK_BACK = 40;

type Row = { id: string; open: boolean };
/** A value of the key, or its absence. Every PUT has its own id. */
type Value = Row | null;

interface Op {
  id: string;
  key: string;
  value: Value;
  /** On the wire of the current connection, not yet handled by the server. */
  sent: boolean;
  applied: boolean;
  /** The client was told of an answer. */
  answered: boolean;
  refused: boolean;
}

interface Snapshot {
  rows: Map<string, Row>;
  watermark: number;
  ownStamps: Map<string, number>;
}

/** Deterministic PRNG, so a seed names one schedule. */
function mulberry32(seed: number): () => number {
  let a = seed;
  return () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const stampOf = (n: number): Timestamp => ({ millis: n, counter: 0, nodeId: 'n1' });
/** What the query `where: { open: true }` shows of a value. */
const shownOf = (value: Value | undefined): string | undefined =>
  value?.open ? value.id : undefined;

class Schedule {
  readonly trace: string[] = [];
  private readonly random: () => number;
  private nextId = 1;

  // --- the server ---
  private clock = 100_000;
  private readonly store = new Map<string, Value>();
  /** Per key, every value the server held, in its order, with the own op it came from. */
  private readonly log = new Map<string, { value: Value; op?: Op }[]>();
  private online = false;
  private capturing: Snapshot | null = null;
  /** The closed snapshot, then the frames staged behind it, one entry per key. */
  private snapshot: Snapshot | null = null;
  private readonly staged = new Map<string, { value: Value; stamp: number | undefined }>();
  private acks: { op: Op; stamp?: number; replay?: boolean }[] = [];

  // --- the client ---
  private readonly ops: Op[] = [];
  private readonly storage = new Map<string, Value>();
  private scanned: { key: string; value: Row }[] | null = null;
  private endScan: (rows: { key: string; value: Row }[]) => void = () => {};
  private preloading = true;
  private wireId = '';
  private readonly manager: QueryManager;
  private readonly handle: QueryHandle<Row>;

  constructor(seed: number) {
    this.random = mulberry32(seed);
    for (const key of KEYS) {
      // Storage may hold an older value than the server, or none.
      const values = [this.newValue(), this.newValue()];
      this.log.set(
        key,
        values.map((value) => ({ value })),
      );
      this.store.set(key, values[1]);
      this.storage.set(key, values[Math.floor(this.random() * 2)]);
    }
    this.manager = new QueryManager({
      storageAdapter: {} as IStorageAdapter,
      isAuthenticated: () => this.online,
      sendMessage: (message: { type: string; payload: { queryId: string } }) => {
        if (message.type === 'QUERY_SUB') this.onSubscribe(message.payload.queryId);
        return true;
      },
    });
    const engine = {
      subscribeToQuery: (q: QueryHandle<Row>) => this.manager.subscribeToQuery(q),
      runLocalQuery: () => new Promise((resolve) => (this.endScan = resolve)),
    } as unknown as SyncEngine;
    this.handle = new QueryHandle<Row>(engine, 'm', { where: { open: true } });
    this.online = this.random() < 0.5;
    this.handle.subscribe(() => {});
  }

  async run(): Promise<void> {
    for (let i = 0; i < STEPS; i++) await this.step();
    // Everything in flight arrives, and nothing new is made.
    if (this.preloading) await this.answerPreload();
    if (!this.online) this.connect();
    this.ops.filter((op) => op.sent).forEach((op) => this.apply(op));
    if (this.capturing) this.closeSnapshot();
    while (this.acks.length > 0) this.deliverAck();
    while (this.snapshot || this.staged.size > 0) this.deliverFrame();
    this.check();

    const shown = Object.fromEntries(this.handle.getSnapshot().map((row) => [row._key, row.id]));
    const rows = KEYS.map((key) => [key, shownOf(this.store.get(key))]).filter(([, id]) => id);
    const { overlays } = this.handle as unknown as { overlays: Map<string, unknown> };
    const { unansweredWrites } = this.manager as unknown as {
      unansweredWrites: Map<string, unknown>;
    };
    this.expectSame({ shown }, { shown: Object.fromEntries(rows) });
    this.expectSame({ held: overlays.size, opIds: unansweredWrites.size }, { held: 0, opIds: 0 });
  }

  private async step(): Promise<void> {
    const inFlight = this.ops.filter((op) => op.sent);
    const steps: [number, boolean, () => void | Promise<void>][] = [
      [5, true, () => this.ownWrite()],
      [3, true, () => this.foreignWrite()],
      [5, inFlight.length > 0, () => this.apply(this.pick(inFlight))],
      [1, inFlight.some((op) => !op.applied), () => this.refuse(inFlight)],
      [6, this.acks.length > 0, () => this.deliverAck()],
      [6, this.snapshot !== null || this.staged.size > 0, () => this.deliverFrame()],
      [4, this.capturing !== null, () => this.closeSnapshot()],
      [1, this.online, () => this.resubscribe()],
      [1, this.online, () => this.loseConnection()],
      [5, !this.online, () => this.connect()],
      [2, this.preloading && !this.scanned, () => this.scanStorage()],
      [2, this.preloading && this.scanned !== null, () => this.answerPreload()],
    ];
    const possible = steps.filter(([, can]) => can);
    let at = this.random() * possible.reduce((sum, [weight]) => sum + weight, 0);
    const chosen = possible.find(([weight]) => (at -= weight) < 0) ?? possible[0];
    await chosen[2]();
    this.check();
  }

  // ============== The client's steps ==============

  private ownWrite(): void {
    const key = this.pick(KEYS);
    const op: Op = {
      id: `op${this.nextId++}`,
      key,
      value: this.newValue(),
      sent: this.online,
      applied: false,
      answered: false,
      refused: false,
    };
    this.trace.push(`own ${op.id} ${key} := ${JSON.stringify(op.value)}`);
    const write = this.manager.ownWriteMade('m', key, op.value ?? undefined);
    if (this.random() < 0.05) {
      this.trace.push(`  its commit fails`);
      this.manager.ownWriteFailed(write);
      return;
    }
    this.manager.ownWriteLogged(write, op.id);
    this.storage.set(key, op.value);
    this.ops.push(op);
  }

  private scanStorage(): void {
    this.trace.push('storage is scanned');
    this.scanned = KEYS.map((key) => ({ key, value: this.storage.get(key) ?? null })).filter(
      (row): row is { key: string; value: Row } => row.value?.open === true,
    );
  }

  private async answerPreload(): Promise<void> {
    if (!this.scanned) this.scanStorage();
    this.trace.push('the pre-load answers');
    this.preloading = false;
    this.endScan(this.scanned!);
    // The handle takes the answer in a few microtasks.
    for (let i = 0; i < 6; i++) await Promise.resolve();
  }

  private connect(): void {
    this.trace.push('connected');
    this.online = true;
    // As the engine does: every unanswered op is sent again, also one the server applied.
    for (const op of this.ops) op.sent = !op.answered;
    this.manager.resubscribeAll();
  }

  private resubscribe(): void {
    this.trace.push('subscribed again');
    this.manager.subscribeToQuery(this.handle);
  }

  private loseConnection(): void {
    this.trace.push('connection lost');
    this.online = false;
    this.clock -= CLOCK_BACK;
    this.capturing = this.snapshot = null;
    this.staged.clear();
    this.acks = [];
    for (const op of this.ops) op.sent = false;
    this.manager.onConnectionLost();
  }

  // ============== The server's steps ==============

  private foreignWrite(): void {
    const key = this.pick(KEYS);
    const value = this.newValue();
    this.trace.push(`foreign ${key} := ${JSON.stringify(value)}`);
    const before = shownOf(this.store.get(key));
    this.put(key, value);
    // A write the query does not see before or after sends it nothing.
    if (before !== undefined || shownOf(value) !== undefined) this.stage(key, undefined);
  }

  /** Applies an op, or answers its second copy as a replay; its queries get one frame. */
  private apply(op: Op): void {
    op.sent = false;
    const replay = op.applied;
    if (!replay) this.put(op.key, op.value, op);
    op.applied = true;
    const stamp = ++this.clock;
    this.trace.push(`server ${replay ? 'covers the replay of' : 'applies'} ${op.id} at ${stamp}`);
    this.acks.push({ op, stamp, replay });
    this.stage(op.key, stamp);
  }

  private refuse(inFlight: Op[]): void {
    const op = this.pick(inFlight.filter((o) => !o.applied));
    this.trace.push(`server refuses ${op.id}`);
    op.sent = false;
    this.acks.push({ op });
  }

  private onSubscribe(wireId: string): void {
    this.wireId = wireId;
    this.staged.clear();
    this.snapshot = null;
    const rows = new Map<string, Row>();
    for (const [key, value] of this.store) if (value?.open) rows.set(key, value);
    this.capturing = { rows, watermark: ++this.clock, ownStamps: new Map() };
  }

  private closeSnapshot(): void {
    this.snapshot = this.capturing;
    this.capturing = null;
  }

  /** One frame of the key for the query: captured by its snapshot, else staged. */
  private stage(key: string, stamp: number | undefined): void {
    if (!this.online) return;
    const value = this.store.get(key) ?? null;
    if (this.capturing) {
      const { rows, ownStamps } = this.capturing;
      if (value?.open) rows.set(key, value);
      else rows.delete(key);
      if (stamp !== undefined) ownStamps.set(key, Math.max(stamp, ownStamps.get(key) ?? 0));
      return;
    }
    // Merged with a frame not sent yet: the last row, the highest stamp.
    const before = this.staged.get(key)?.stamp;
    this.staged.set(key, {
      value,
      stamp: stamp === undefined ? before : Math.max(stamp, before ?? 0),
    });
  }

  private deliverAck(): void {
    const { op, stamp, replay } = this.acks.shift()!;
    op.answered = true;
    if (stamp === undefined) {
      this.trace.push(`refusal of ${op.id} arrives`);
      op.refused = true;
      this.manager.ownWriteRefused(op.id);
      return;
    }
    this.trace.push(`ack of ${op.id} at ${stamp} arrives`);
    this.manager.ownWriteStamped(op.id, stampOf(stamp), replay === true);
    this.manager.ownWriteAccepted(op.id);
  }

  private deliverFrame(): void {
    // A small frame may overtake the snapshot queued ahead of it.
    if (this.snapshot && (this.staged.size === 0 || this.random() < 0.7)) {
      const { rows, watermark, ownStamps } = this.snapshot;
      this.snapshot = null;
      this.trace.push(`snapshot ${JSON.stringify([...rows.values()])} at ${watermark} arrives`);
      const payload: QueryRespPayload = {
        queryId: this.wireId,
        results: [...rows].map(([key, value]) => ({ key, value })),
        watermark: stampOf(watermark),
        ownStamps: [...ownStamps].map(([key, stamp]) => ({ key, ...stampOf(stamp) })),
      };
      this.manager.handleQueryResp(payload);
      return;
    }
    const [key, { value, stamp }] = [...this.staged][0];
    this.staged.delete(key);
    this.trace.push(`frame ${key} = ${JSON.stringify(value)} at ${stamp} arrives`);
    const payload: QueryUpdatePayload = {
      queryId: this.wireId,
      key,
      value: value?.open ? value : null,
      changeType: value?.open ? 'UPDATE' : 'LEAVE',
      ...(stamp === undefined ? {} : { stamp: stampOf(stamp) }),
    };
    this.manager.handleQueryUpdate(payload);
  }

  private put(key: string, value: Value, op?: Op): void {
    this.store.set(key, value);
    this.log.get(key)!.push({ value, op });
  }

  // ============== The oracle ==============

  private check(): void {
    const shown = new Map(this.handle.getSnapshot().map((row) => [row._key, row.id]));
    for (const key of KEYS) {
      const newest = this.ops.filter((op) => op.key === key && !op.refused).pop();
      if (!newest) continue;
      const log = this.log.get(key)!;
      const since = newest.applied ? log.slice(log.findIndex(({ op }) => op === newest)) : [];
      const allowed = [newest, ...since].map(({ value }) => shownOf(value));
      if (!allowed.includes(shown.get(key))) {
        this.fail(`${key} shows ${shown.get(key)}, allowed are ${allowed.join(', ')}`);
      }
    }
  }

  private expectSame(actual: object, expected: object): void {
    const [a, e] = [JSON.stringify(actual), JSON.stringify(expected)];
    if (a !== e) this.fail(`at the end ${a}, expected ${e}`);
  }

  private fail(message: string): never {
    throw new Error(message);
  }

  private pick<T>(from: readonly T[]): T {
    return from[Math.floor(this.random() * from.length)];
  }

  private newValue(): Value {
    if (this.random() < 0.2) return null;
    return { id: `v${this.nextId++}`, open: this.random() < 0.75 };
  }
}

test(`${SEEDS} random schedules show no older row and end on the server's rows`, async () => {
  jest.useFakeTimers();
  try {
    for (let seed = 1; seed <= SEEDS; seed++) {
      const schedule = new Schedule(seed);
      try {
        await schedule.run();
      } catch (err) {
        throw new Error(`seed ${seed}: ${(err as Error).message}\n${schedule.trace.join('\n')}`);
      }
      jest.clearAllTimers();
    }
  } finally {
    jest.useRealTimers();
  }
});
