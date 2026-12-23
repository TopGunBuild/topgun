import { serialize } from '@topgunbuild/core';
import type { OpLogEntry } from '../SyncEngine';
import { encodedSize, MAX_FRAME_BYTES, MAX_FRAME_OPS, orderSlot } from './opFrames';

/** How many frames of a cut backlog may be under way, so that its ops fit the server's budget. */
const MAX_OPEN_FRAMES = 2;
/** How long a frame without an answer takes one of these places: a 429 is over by then. */
const OPEN_FRAME_MS = 30_000;
/** What a frame holds beside its ops, encoded. */
const ENVELOPE_BYTES = 35;

/** Where an op of the op log stands; see {@link OutgoingOps}. */
type Standing = 'ready' | 'waiting' | 'framed' | 'over';

interface Entry {
  readonly op: OpLogEntry;
  readonly slot: string;
  /** Rises along the op log. */
  order: number;
  standing: Standing;
  /** When it was first handed over; outlives a lost connection and a reset. */
  firstAt?: number;
  frame?: OpenFrame;
}

/** A frame that takes a place until all its ops have an answer or its time is over. */
interface OpenFrame {
  at: number;
  left: number;
}

interface Slot {
  /** Its ops that are not over. */
  live: number;
  framed: number;
  setAside: boolean;
  /** Its last hand-over failed. */
  failed: boolean;
  waiting: Entry[];
}

export interface OutgoingFrame {
  ops: OpLogEntry[];
  /** The encoded frame of exactly these ops. */
  data: Uint8Array;
  /** Whether it takes everything that may go now. */
  whole: boolean;
}

/** The index of the first item whose order is not below `order`. */
function indexFrom<T>(items: T[], order: number, orderOf: (item: T) => number): number {
  let [low, high] = [0, items.length];
  while (low < high) {
    const middle = (low + high) >> 1;
    if (orderOf(items[middle]) < order) low = middle + 1;
    else high = middle;
  }
  return low;
}

/**
 * The op log in memory, and which of its ops may be sent next (TG-SYNC-004 (f)).
 *
 * All of it could be read off the op log and the sent frames, but a write or an answer
 * would then cost the more the longer the op log is. So it is kept, and changes only in
 * the methods below. What holds between two calls of them, for each op of `log`:
 *
 * - `over`: it has its final answer, and only its row is waited for;
 * - `framed`: it was handed over and has no final answer. Losing the connection changes
 *   nothing; `reset()` makes every such op `ready`;
 * - `waiting`: in the list of its slot, of which another op is framed or was set aside.
 *   Once there is none, all of them become `ready`;
 * - `ready`: in `ready`, which has the order of the op log. Its slot may have been taken
 *   since: `next()` finds that out and makes it wait.
 *
 * An entry whose standing changes is not taken out of `ready` or of its slot's list at
 * once; both are read by the standing. `Slot.live` and `Slot.framed` count the entries of these
 * standings, `OpenFrame.left` the framed entries that name it, and `openFrames` holds each
 * frame with some left, except those found older than their time.
 */
export class OutgoingOps {
  /** In the order in which the ops go. Read anywhere, changed here and by back-pressure. */
  readonly log: OpLogEntry[] = [];
  private readonly entries = new Map<string, Entry>();
  private readonly slots = new Map<string, Slot>();
  private readonly openFrames = new Set<OpenFrame>();
  private ready: Entry[] = [];
  /** The slots set aside: those the next flush tries again, and those only `retry()` does. */
  private triedOnce: Slot[] = [];
  private triedTwice: Slot[] = [];
  /** The ready ops are known not to fit one frame, so a new one need not look at them. */
  private needsCut = false;
  private lastOrder = 0;

  get(id: string): OpLogEntry | undefined {
    return this.entries.get(id)?.op;
  }

  /** Whether an op of the slot has no final answer. */
  isPending(slot: string): boolean {
    return this.slots.has(slot);
  }

  /** Whether an op was handed over, so that it is to be sent again when it is due. */
  wasSent(op: OpLogEntry): boolean {
    const standing = this.entries.get(op.id)?.standing;
    return standing === 'framed' || standing === 'over';
  }

  /** Whether something may have to go, or to be tried again. */
  hasUnsent(): boolean {
    return this.ready.length + this.triedOnce.length + this.triedTwice.length > 0;
  }

  /** A write of this session is in the op log. */
  added(op: OpLogEntry): void {
    this.log.push(op);
    this.enter(op);
  }

  /** The stored ops were read: `log` is now `ops`, which holds every op it held. */
  loaded(ops: OpLogEntry[]): void {
    this.log.length = 0;
    this.ready = [];
    for (const op of ops) {
      this.log.push(op);
      const entry = this.entries.get(op.id);
      if (!entry) this.enter(op);
      else {
        entry.order = ++this.lastOrder;
        if (entry.standing === 'ready') this.ready.push(entry);
      }
    }
  }

  /**
   * The next frame of ops that were in none: the first ready ones that fit it. All of
   * them go at once when they fit one frame; else a frame needs a place.
   *
   * @param isCut an earlier frame of this flush was not `whole`
   */
  next(now: number, isCut: boolean): OutgoingFrame | undefined {
    if ((this.needsCut || isCut) && !this.hasPlace(now)) return undefined;
    const taken: Entry[] = [];
    let bytes = 0;
    let at = 0;
    for (; at < this.ready.length; at++) {
      const entry = this.ready[at];
      if (entry.standing !== 'ready') continue;
      const slot = this.slots.get(entry.slot)!;
      if (slot.framed > 0 || slot.setAside) {
        entry.standing = 'waiting';
        slot.waiting.push(entry);
        continue;
      }
      if (taken.length === MAX_FRAME_OPS) break;
      if (taken.length > 0) {
        // One op goes whatever its size, so it is not measured.
        bytes ||= ENVELOPE_BYTES + encodedSize(taken[0].op);
        bytes += encodedSize(entry.op);
        if (bytes > MAX_FRAME_BYTES) break;
      }
      taken.push(entry);
    }
    let whole = at === this.ready.length;
    this.ready.splice(0, at, ...taken);
    this.needsCut = !whole;
    let ops = taken.map(({ op }) => op);
    while (ops.length > 0) {
      if ((!whole || isCut) && !this.hasPlace(now)) return undefined;
      const data = serialize({ type: 'OP_BATCH', payload: { ops } });
      if (ops.length === 1 || data.length <= MAX_FRAME_BYTES) return { ops, data, whole };
      ops = ops.slice(0, Math.max(1, Math.floor((ops.length * MAX_FRAME_BYTES) / data.length)));
      whole = false;
      this.needsCut = true;
    }
    return undefined;
  }

  /** A frame of these ops was handed over. */
  sent(ids: string[], now: number): void {
    const frame: OpenFrame = { at: -Infinity, left: 0 };
    for (const id of ids) {
      const entry = this.entries.get(id);
      if (!entry || this.wasSent(entry.op)) continue;
      entry.firstAt ??= now;
      frame.at = Math.max(frame.at, entry.firstAt);
      frame.left += 1;
      entry.standing = 'framed';
      entry.frame = frame;
      const slot = this.slots.get(entry.slot)!;
      slot.framed += 1;
      slot.failed = false;
    }
    if (frame.left === 0) return;
    this.openFrames.add(frame);
    this.needsCut = false;
  }

  /**
   * The provider did not take these ops, those it reported as sent excepted. They stay
   * behind, and so do later ops of their slots, while the flush goes on with the others,
   * whose node may be there. The next flush tries them again; what fails twice waits for
   * the resend timer or a new connection, or each write would hand over all of it.
   */
  setAside(ops: OpLogEntry[]): void {
    for (const op of ops) {
      const entry = this.entries.get(op.id);
      if (entry?.standing !== 'ready') continue;
      const slot = this.slots.get(entry.slot)!;
      entry.standing = 'waiting';
      slot.waiting.push(entry);
      this.needsCut = false;
      if (slot.setAside) continue;
      (slot.failed ? this.triedTwice : this.triedOnce).push(slot);
      slot.setAside = true;
      slot.failed = true;
    }
  }

  /** Before a flush. `all`: also what failed twice. */
  retry(all: boolean): void {
    const slots = all ? [...this.triedOnce, ...this.triedTwice] : this.triedOnce;
    this.triedOnce = [];
    if (all) this.triedTwice = [];
    for (const slot of slots) {
      slot.setAside = false;
      if (all) slot.failed = false;
      this.release(slot);
    }
  }

  /** A sent op that no sent frame names any more is as one never sent. */
  unframed(op: OpLogEntry): void {
    const entry = this.entries.get(op.id);
    if (entry?.standing !== 'framed') return;
    const slot = this.leaveFrame(entry);
    this.makeReady(entry);
    this.release(slot);
  }

  /** The op has its final answer: accepted, refused, or dropped. */
  ended(op: OpLogEntry): void {
    const entry = this.entries.get(op.id);
    if (!entry || entry.standing === 'over') return;
    const slot = this.slots.get(entry.slot)!;
    if (entry.standing === 'framed') this.leaveFrame(entry);
    if (entry.standing === 'ready') this.needsCut = false;
    entry.standing = 'over';
    if (--slot.live === 0) this.slots.delete(entry.slot);
    else this.release(slot);
  }

  /** The ops leave the log. */
  removed(ops: OpLogEntry[]): void {
    const orderOf = (op: OpLogEntry) => this.entries.get(op.id)!.order;
    const at = ops.map((op) => indexFrom(this.log, orderOf(op), orderOf)).sort((a, b) => a - b);
    // From the last, so that the indexes stay right; neighbours go in one step.
    for (let last = at.length - 1; last >= 0; last--) {
      const end = at[last];
      while (last > 0 && at[last - 1] === at[last] - 1) last--;
      this.log.splice(at[last], end - at[last] + 1);
    }
    for (const op of ops) this.forget(op);
  }

  /** Back-pressure took the op, the oldest, out of `log`. */
  dropped(op: OpLogEntry): void {
    this.forget(op);
    // Without a connection nothing else takes it out of `ready`, and it holds its value.
    // It was the oldest op, so only the front can hold such entries.
    let gone = 0;
    while (gone < this.ready.length && this.ready[gone].standing !== 'ready') gone++;
    this.ready.splice(0, gone);
  }

  /** The record of the sent frames was emptied: every op is in no frame. */
  reset(): void {
    this.openFrames.clear();
    this.triedOnce = [];
    this.triedTwice = [];
    this.needsCut = false;
    this.ready = [];
    for (const slot of this.slots.values()) {
      slot.framed = 0;
      slot.setAside = false;
      slot.failed = false;
      slot.waiting = [];
    }
    for (const op of this.log) {
      const entry = this.entries.get(op.id);
      if (!entry || entry.standing === 'over') continue;
      entry.standing = 'ready';
      entry.frame = undefined;
      this.ready.push(entry);
    }
  }

  private enter(op: OpLogEntry): void {
    const slotName = orderSlot(op);
    const entry: Entry = { op, slot: slotName, order: ++this.lastOrder, standing: 'ready' };
    this.entries.set(op.id, entry);
    const slot = this.slots.get(slotName);
    if (slot) slot.live += 1;
    else
      this.slots.set(slotName, { live: 1, framed: 0, setAside: false, failed: false, waiting: [] });
    this.ready.push(entry);
  }

  private forget(op: OpLogEntry): void {
    this.ended(op);
    this.entries.delete(op.id);
  }

  private leaveFrame(entry: Entry): Slot {
    const slot = this.slots.get(entry.slot)!;
    slot.framed -= 1;
    if (entry.frame && --entry.frame.left === 0) this.openFrames.delete(entry.frame);
    entry.frame = undefined;
    return slot;
  }

  private release(slot: Slot): void {
    if (slot.framed > 0 || slot.setAside) return;
    const waiting = slot.waiting;
    slot.waiting = [];
    for (const entry of waiting) if (entry.standing === 'waiting') this.makeReady(entry);
  }

  private makeReady(entry: Entry): void {
    entry.standing = 'ready';
    const at = indexFrom(this.ready, entry.order, ({ order }) => order);
    if (this.ready[at] !== entry) this.ready.splice(at, 0, entry);
  }

  /** A frame is open for a time from the first hand-over of its ops, over all connections. */
  private hasPlace(now: number): boolean {
    let open = 0;
    for (const frame of this.openFrames) {
      if (now - frame.at >= OPEN_FRAME_MS) this.openFrames.delete(frame);
      else if (++open === MAX_OPEN_FRAMES) return false;
    }
    return true;
  }
}
