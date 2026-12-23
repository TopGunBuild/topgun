/**
 * The op origins of one engine and the floor of each (TG-SYNC-004 (e)).
 *
 * An origin names one engine incarnation: every op row the engine writes carries
 * the engine's current origin, and a resend reads it from the row. For each
 * origin this engine minted it computes a floor: every op of that origin whose id
 * is below it was accepted on an ack this engine received, and its row deleted.
 * A server may treat a resend under that origin below the floor as already
 * applied, so a floor must never pass an op that was not accepted.
 *
 * Pure bookkeeping: no I/O, no timers, no logging (an origin is never logged).
 */

/** Origins tracked at once; minting one more forgets the oldest non-current one. */
export const MAX_TRACKED_ORIGINS = 64;

/**
 * 16 bytes from `crypto.getRandomValues`, as 32 lowercase hex characters, or
 * `undefined` when that source is absent or throws. There is deliberately no
 * other source: a predictable origin lets two engines collide, and a collision
 * would make one engine's floor cover the other's unaccepted ops.
 */
function mintOrigin(): string | undefined {
  try {
    const source = (globalThis as { crypto?: { getRandomValues?: unknown } }).crypto;
    if (!source || typeof source.getRandomValues !== 'function') return undefined;
    const bytes = new Uint8Array(16);
    (source as Crypto).getRandomValues(bytes);
    let hex = '';
    for (const byte of bytes) hex += byte.toString(16).padStart(2, '0');
    return hex;
  } catch {
    return undefined;
  }
}

/** The row id as a number, when it is the decimal text of a non-negative safe integer. */
function decimalId(id: string): number | undefined {
  const n = Number(id);
  return Number.isSafeInteger(n) && n >= 0 && String(n) === id ? n : undefined;
}

interface OriginState {
  /** Issued ids not settled (U). */
  unsettled: Set<number>;
  /** Issued ids an ack of this engine flipped, whose delete has not resolved. */
  acked: Set<number>;
  /** Issued ids retired without an acceptance: they never settle. */
  pinned: Set<number>;
  /** The largest issued id, or -1. */
  maxIssued: number;
  /** Every id was issued after a smaller one, so `unsettled` is in their order. */
  isAscending: boolean;
  /** An issued id that is not a decimal id: the origin is never reported. */
  undecimal: boolean;
  /** Unreturned commits, oldest first, each with M₀ at its start (undefined: no id yet). */
  inFlight: Map<CommitHandle, number | undefined>;
  /** A commit of this origin rejected: the floor stops changing for good. */
  frozen: boolean;
  floor: number | undefined;
}

/** One commit of an op row, from its start to its return or rejection. */
export interface CommitHandle {
  readonly origin: string;
}

export class OpOrigins {
  private readonly origins = new Map<string, OriginState>();
  /** Issued, not yet settled ids → their origin. */
  private readonly issuedBy = new Map<string, string>();
  private currentOrigin: string | undefined;
  /** Until `takeMinted`: every origin minted. */
  private minted: Set<string> | undefined = new Set();
  /** The largest decimal id issued to this engine under any origin, or undefined. */
  private engineMax: number | undefined;
  /** The randomness source was absent or threw once: no origin is minted again. */
  private sourceFailed = false;

  /** @param onRise called after a reported floor rose */
  constructor(private readonly onRise: () => void = () => undefined) {
    this.mint();
  }

  /** The origin new rows carry, or undefined (no randomness source). */
  get current(): string | undefined {
    return this.currentOrigin;
  }

  /**
   * A commit of a row carrying `origin` starts. Call in the synchronous step that
   * issues the adapter call. Returns undefined for a row without an own origin.
   */
  commitStarted(origin: string | undefined): CommitHandle | undefined {
    const state = origin === undefined ? undefined : this.origins.get(origin);
    if (origin === undefined || !state) return undefined;
    const handle: CommitHandle = { origin };
    state.inFlight.set(handle, this.engineMax);
    return handle;
  }

  /** The commit returned the row id `id`: the id is issued to its origin. */
  commitReturned(handle: CommitHandle | undefined, id: string): void {
    if (!handle) return;
    const state = this.origins.get(handle.origin);
    if (!state) return;
    state.inFlight.delete(handle);
    const n = decimalId(id);
    if (n === undefined) {
      state.undecimal = true;
      return;
    }
    if (this.engineMax === undefined || n > this.engineMax) this.engineMax = n;
    if (n > state.maxIssued) state.maxIssued = n;
    else state.isAscending = false;
    state.unsettled.add(n);
    this.issuedBy.set(id, handle.origin);
    this.recompute(state);
  }

  /**
   * The commit rejected. Its row may exist all the same (an adapter that rejects
   * after its store committed), so the origin's floor never moves again, and a
   * current origin is replaced.
   */
  commitRejected(handle: CommitHandle | undefined): void {
    if (!handle) return;
    const state = this.origins.get(handle.origin);
    if (!state) return;
    state.inFlight.delete(handle);
    state.frozen = true;
    if (handle.origin === this.currentOrigin) this.mint();
  }

  /** An ack this engine received flipped these ops to synced. */
  accepted(ids: Iterable<string>): void {
    for (const id of ids) {
      const state = this.stateOf(id);
      const n = decimalId(id);
      if (!state || n === undefined || state.pinned.has(n)) continue;
      state.acked.add(n);
    }
  }

  /** The adapter call that deleted these rows resolved. */
  deleted(ids: Iterable<string>): void {
    const touched = new Set<OriginState>();
    for (const id of ids) {
      const state = this.stateOf(id);
      const n = decimalId(id);
      if (!state || n === undefined || !state.acked.has(n)) continue;
      state.acked.delete(n);
      state.unsettled.delete(n);
      this.issuedBy.delete(id);
      touched.add(state);
    }
    for (const state of touched) this.recompute(state);
  }

  /**
   * The op was retired without an acceptance (refused or dropped). Its
   * id never settles; if it belongs to the current origin, the origin is
   * replaced, so later floors are not held at it.
   */
  notAccepted(id: string): void {
    const state = this.stateOf(id);
    const n = decimalId(id);
    if (!state || n === undefined) return;
    state.acked.delete(n);
    state.pinned.add(n);
    if (this.issuedBy.get(id) === this.currentOrigin) this.mint();
  }

  /**
   * Every origin minted so far, those no longer tracked included, for the one
   * reader that needs them: the end of the op-log load, which tells this engine's
   * rows from the others by it. Nothing is remembered for it afterwards.
   */
  takeMinted(): ReadonlySet<string> {
    const minted = this.minted ?? new Set<string>();
    this.minted = undefined;
    return minted;
  }

  /** Every tracked own origin that has a floor, mapped to it. */
  floors(): Record<string, number> {
    const out: Record<string, number> = {};
    for (const [origin, state] of this.origins) {
      if (state.floor !== undefined && !state.undecimal) out[origin] = state.floor;
    }
    return out;
  }

  private stateOf(id: string): OriginState | undefined {
    const origin = this.issuedBy.get(id);
    return origin === undefined ? undefined : this.origins.get(origin);
  }

  /**
   * Replace the current origin. Once the source has failed there is no current
   * origin any more; the floors of earlier origins are still reported.
   */
  private mint(): void {
    const origin = this.sourceFailed ? undefined : mintOrigin();
    this.currentOrigin = origin;
    if (origin === undefined) {
      this.sourceFailed = true;
      return;
    }
    this.minted?.add(origin);
    this.origins.set(origin, {
      unsettled: new Set(),
      acked: new Set(),
      pinned: new Set(),
      maxIssued: -1,
      isAscending: true,
      undecimal: false,
      inFlight: new Map(),
      frozen: false,
      floor: undefined,
    });
    if (this.origins.size > MAX_TRACKED_ORIGINS) {
      for (const old of this.origins.keys()) {
        if (old === origin) continue;
        this.forget(old);
        break;
      }
    }
  }

  private forget(origin: string): void {
    this.origins.delete(origin);
    for (const [id, owner] of this.issuedBy) {
      if (owner === origin) this.issuedBy.delete(id);
    }
  }

  /**
   * floor = min(U), or max issued + 1 when U is empty; while a commit of the
   * origin is unreturned it is also held at M₀ + 1, M₀ the largest id issued to
   * this engine before the oldest such commit started: under increasing row ids
   * that commit returns an id above M₀. With no such M₀ the value stands.
   */
  private recompute(state: OriginState): void {
    if (state.frozen || state.undecimal || state.maxIssued < 0) return;
    let candidate = state.maxIssued + 1;
    if (state.inFlight.size > 0) {
      const m0 = state.inFlight.values().next().value;
      if (m0 === undefined) return;
      candidate = Math.min(candidate, m0 + 1);
    }
    // A loop, not a spread: an origin may hold more unsettled ids than a call takes arguments.
    for (const n of state.unsettled) {
      if (n < candidate) candidate = n;
      // The first is the smallest, however many wait behind it.
      if (state.isAscending) break;
    }
    // A reported floor never decreases; under increasing row ids nothing above
    // computes a lower one, so this only guards against an adapter that breaks it.
    if (state.floor !== undefined && candidate <= state.floor) return;
    state.floor = candidate;
    this.onRise();
  }
}
