import type { Timestamp, WriteRejection } from '@topgunbuild/core';
import { SyncState } from './SyncState';

/**
 * Compare two HLC timestamps lexicographically on (millis, counter, nodeId).
 * Mirrors `compareTimestamps` from @topgunbuild/core but inlined here so this
 * module has no runtime dependency on core's serializer chain (which pulls
 * in msgpackr ESM and breaks downstream jest jsdom environments). Returns
 * negative if a < b, positive if a > b, 0 if equal.
 */
export function compareTimestamps(a: Timestamp, b: Timestamp): number {
  if (a.millis !== b.millis) return a.millis - b.millis;
  if (a.counter !== b.counter) return a.counter - b.counter;
  if (a.nodeId === b.nodeId) return 0;
  return a.nodeId < b.nodeId ? -1 : 1;
}

/**
 * Minimal structural shape the tracker reads from an opLog entry. Decoupled
 * from `SyncEngine.OpLogEntry` (in-memory) and `IStorageAdapter.OpLogEntry`
 * (storage layer) to keep this module independent of either concrete shape
 * — the tracker only needs (mapName, key, timestamp, synced) to project
 * its four-state rule.
 */
export interface TrackedOpLogEntry {
  mapName: string;
  key: string;
  timestamp: Timestamp;
  synced: boolean;
}

/**
 * Per-record sync-state tag exposed to applications via QueryHandle, useQuery,
 * useSyncState, and the *WithSyncState companion hooks.
 *
 * Distinct from the connection-level SyncState enum (which models the
 * SyncEngine FSM). RecordSyncState answers "has this specific record's write
 * hit the server?" rather than "is the connection alive?".
 *
 * State meanings:
 *   - `synced`     — server OP_ACK received (or no local write outstanding)
 *   - `pending`    — local write in opLog, transmission in flight (connection up)
 *   - `local-only` — local write in opLog, awaiting reconnect (connection down)
 *   - `conflicted` — the latest write of the key was **permanently refused**: by
 *                    the server (permission denied, schema violation, oversized
 *                    value) or, above about 2 MB, by the client before it is sent
 *
 * Ask `client.onWriteRejected(cb)` / `useWriteRejections()` when the application
 * needs the cause, the refused value, or the human-readable reason.
 *
 * A refusal is session-scoped: it is kept in memory only, so after a page reload
 * a refused record projects `'synced'` again while holding a value that was
 * refused. `'synced'` therefore does not by
 * itself guarantee the server accepted the write. The durable refused-writes
 * store that would close this gap is tracked as TODO-667.
 */
export type RecordSyncState = 'synced' | 'pending' | 'conflicted' | 'local-only';

/**
 * Internal observer interface invoked at SyncEngine's existing opLog mutation
 * sites. Avoids wrapping `this.opLog` in a Proxy (rejected for hot-path perf)
 * by spelling out the integration as explicit emit calls at each mutation
 * point.
 *
 * Synchronous on purpose — call sites are already on the hot path; adding a
 * microtask queue would only add latency without buying decoupling.
 *
 * Internal-only: not re-exported from `@topgunbuild/client`'s public surface.
 */
export interface OpLogObserver {
  /**
   * Called immediately after a new entry is pushed to opLog (synced=false).
   * Fires for both fresh appends in `recordOperation` and restored pending
   * ops in `loadOpLog`.
   */
  onAppend(entry: TrackedOpLogEntry): void;
  /**
   * Called when an entry's synced flag flips true (server OP_ACK received).
   * Fires per-entry inside the per-result and per-batch forEach loops in
   * `handleOpAck`.
   */
  onAcknowledge(entry: TrackedOpLogEntry): void;
}

/**
 * The set of connection states during which a `synced=false` opLog entry
 * projects to `pending` (as opposed to `local-only`). Anything outside this
 * set means we cannot currently reach the server, so the entry is local-only.
 */
const ONLINE_STATES: ReadonlySet<SyncState> = new Set([SyncState.CONNECTED, SyncState.SYNCING]);

/** What the tracker reads of a refused write. */
type RejectedWrite = Pick<WriteRejection, 'mapName' | 'key' | 'timestamp'>;

/**
 * Per-`(mapName, key)` tracker entry. Stores only the latest observed
 * timestamp (single-slot, not history) — sufficient for the four-state
 * projection and bounds memory.
 */
interface TrackerEntry {
  /** Latest observed OpLogEntry.timestamp for this (mapName, key); null if no opLog entry observed yet. */
  latestOpTimestamp: Timestamp | null;
  /** True when the latest observed opLog entry's synced flag is true. */
  syncedFlag: boolean;
  /** Latest refused write seen for this (mapName, key); null if none. */
  rejection: RejectedWrite | null;
}

type ChangeListener = (snapshot: ReadonlyMap<string, RecordSyncState>) => void;

/**
 * Projects existing client-observable signals (OpLog mutations, connection
 * state and terminal server refusals) into a per-record `RecordSyncState` map
 * per map name.
 *
 * Owned by SyncEngine; SyncEngine.close() must call dispose() as part of its
 * teardown sequence.
 */
export class RecordSyncStateTracker {
  // mapName -> key -> TrackerEntry. Outer Map is created lazily per mapName.
  private readonly entries: Map<string, Map<string, TrackerEntry>> = new Map();
  // mapName -> set of change listeners. Inner emission only fires when the
  // map's projected snapshot actually changed.
  private readonly listeners: Map<string, Set<ChangeListener>> = new Map();
  // Cached snapshots per mapName. Identity changes only when contents change.
  private readonly snapshots: Map<string, ReadonlyMap<string, RecordSyncState>> = new Map();

  private connectionState: SyncState;
  private disposed = false;

  /** While `together` runs: the maps with changes nobody was told of. */
  private untold: Set<string> | null = null;

  // Subscriber teardowns wired in at construction.
  private readonly disposers: Array<() => void> = [];

  constructor(initialConnectionState: SyncState = SyncState.INITIAL) {
    this.connectionState = initialConnectionState;
  }

  /**
   * Register a teardown function to be invoked on dispose(). SyncEngine wires
   * the SyncStateMachine.onStateChange teardown in via this.
   */
  registerDisposer(fn: () => void): void {
    if (this.disposed) {
      try {
        fn();
      } catch {
        // Defensive: swallow teardown errors during disposed registration.
      }
      return;
    }
    this.disposers.push(fn);
  }

  /**
   * OpLogObserver — called when a new entry is appended to opLog (synced=false).
   * Covers both fresh writes (recordOperation) and restored pending ops
   * (loadOpLog).
   */
  onAppend(entry: TrackedOpLogEntry): void {
    if (this.disposed) return;
    const slot = this.ensureEntry(entry.mapName, entry.key);
    // Fresh append always supersedes prior single-slot timestamp for this key.
    slot.latestOpTimestamp = entry.timestamp;
    slot.syncedFlag = entry.synced === true;
    // Late-arrival case: a prior rejection's timestamp may now be strictly
    // less than this new write — the projection rule re-evaluates on demand,
    // so we do NOT clear `slot.rejection` here. The projection compares HLC
    // values at read time and will fall through to rule 2/3 when appropriate.
    this.notifyMapChange(entry.mapName);
  }

  /**
   * OpLogObserver — called when an existing opLog entry's synced flag flips
   * to true (server OP_ACK received). Fires per-entry inside the per-result
   * and per-batch forEach loops in handleOpAck.
   */
  onAcknowledge(entry: TrackedOpLogEntry): void {
    if (this.disposed) return;
    const inner = this.entries.get(entry.mapName);
    const slot = inner?.get(entry.key);
    if (!slot) {
      // No prior tracking — likely the ack predates the tracker's lifetime
      // (shouldn't normally happen since onAppend fires before onAcknowledge).
      // Create a slot reflecting the ack so future projections are correct.
      const created = this.ensureEntry(entry.mapName, entry.key);
      created.latestOpTimestamp = entry.timestamp;
      created.syncedFlag = true;
      this.notifyMapChange(entry.mapName);
      return;
    }
    // Only flip when this ack matches the tracker's latest observed timestamp
    // for the key. If a newer write has been pushed after this op, the slot
    // reflects that newer write — we don't downgrade it.
    if (
      slot.latestOpTimestamp &&
      compareTimestamps(entry.timestamp, slot.latestOpTimestamp) === 0
    ) {
      slot.syncedFlag = true;
      // A successful subsequent ack clears `conflicted` per spec §2:
      // "Conflicted state clears when a subsequent write for the same
      // (mapName, key) lands and is acknowledged."
      slot.rejection = null;
      this.notifyMapChange(entry.mapName);
    }
  }

  /**
   * Tells the changes `enter` reports as one: a snapshot costs a pass over the map's
   * keys, so one per op makes a load or an acknowledgement quadratic. `enter` must
   * not run code of the application, nor nest. No listener is called before every map is up to
   * date, so one that reads another map, writes or closes the client finds it whole.
   */
  together<T>(enter: () => T): T {
    const untold = (this.untold = new Set<string>());
    try {
      return enter();
    } finally {
      this.untold = null;
      const changed = [...untold].map((name) => [name, this.refreshSnapshot(name)] as const);
      for (const [mapName, snapshot] of changed) this.tellListeners(mapName, snapshot);
    }
  }

  /**
   * Marks the (mapName, key) slot with a rejection; projection rule 1 decides
   * whether the late-arrival case (rejection older than latest local write)
   * suppresses the conflicted state.
   *
   * Fed by the terminal refusal path in SyncEngine.
   */
  onRejection(rejection: RejectedWrite): void {
    if (this.disposed) return;
    const slot = this.ensureEntry(rejection.mapName, rejection.key);
    slot.rejection = rejection;
    this.notifyMapChange(rejection.mapName);
  }

  /**
   * Subscribed by SyncEngine to SyncStateMachine.onStateChange. Re-projects
   * `pending` <-> `local-only` for all tracked keys whose underlying opLog
   * entry is still synced=false.
   */
  onConnectionStateChange(newState: SyncState): void {
    if (this.disposed) return;
    const wasOnline = ONLINE_STATES.has(this.connectionState);
    const nowOnline = ONLINE_STATES.has(newState);
    this.connectionState = newState;
    if (wasOnline === nowOnline) {
      // Projection unchanged — only `pending` <-> `local-only` toggle is
      // affected by online/offline transitions. Skip the snapshot rebuild.
      return;
    }
    // The projection of every map with at least one un-synced entry may
    // change. Re-emit per affected map.
    for (const mapName of this.entries.keys()) {
      this.notifyMapChange(mapName);
    }
  }

  /**
   * Project the four-state rule for a single (mapName, key). Returns
   * 'synced' as the default for unknown keys.
   */
  get(mapName: string, key: string): RecordSyncState {
    const slot = this.entries.get(mapName)?.get(key);
    if (!slot) return 'synced';
    // Rule 1: rejection wins on >= comparison vs latest opLog timestamp.
    // Late-arrival case: if a newer local write supersedes the rejection's
    // timestamp, the rejection is retained for diagnostics but does NOT mark
    // the entry conflicted — fall through to rules 2/3.
    if (slot.rejection) {
      if (slot.latestOpTimestamp == null) {
        // Rejection observed but no local opLog entry tracked — server is the
        // merge authority. Treat as conflicted.
        return 'conflicted';
      }
      const cmp = compareTimestamps(slot.rejection.timestamp, slot.latestOpTimestamp);
      if (cmp >= 0) {
        return 'conflicted';
      }
      // cmp < 0: rejection is older than the latest local write — fall through.
    }
    if (slot.latestOpTimestamp != null && slot.syncedFlag === false) {
      return ONLINE_STATES.has(this.connectionState) ? 'pending' : 'local-only';
    }
    // Either no opLog entry observed (rejection-only with cmp < 0 — rare) or
    // the latest opLog entry is synced=true.
    return 'synced';
  }

  /**
   * Snapshot of all tracked keys for a map name. Identity is stable across
   * calls until the projection for at least one key changes.
   */
  getMapSnapshot(mapName: string): ReadonlyMap<string, RecordSyncState> {
    const cached = this.snapshots.get(mapName);
    if (cached) return cached;
    const fresh = this.buildSnapshot(mapName);
    this.snapshots.set(mapName, fresh);
    return fresh;
  }

  /**
   * Subscribe to projection changes for a single map name. Listener is
   * invoked with a fresh ReadonlyMap snapshot whose identity differs from any
   * prior emission. Returns an unsubscribe function.
   */
  onChange(mapName: string, cb: ChangeListener): () => void {
    let bucket = this.listeners.get(mapName);
    if (!bucket) {
      bucket = new Set();
      this.listeners.set(mapName, bucket);
    }
    // What changed is found by comparing with the snapshot the listener starts from.
    if (bucket.size === 0) this.getMapSnapshot(mapName);
    bucket.add(cb);
    return () => {
      bucket?.delete(cb);
      if (bucket && bucket.size === 0) {
        this.listeners.delete(mapName);
      }
    };
  }

  /**
   * Tear down all subscriptions and clear internal state. Idempotent.
   */
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    for (const fn of this.disposers) {
      try {
        fn();
      } catch {
        // Defensive: continue tearing down other subscriptions even if one
        // teardown throws.
      }
    }
    this.disposers.length = 0;
    this.entries.clear();
    this.listeners.clear();
    this.snapshots.clear();
  }

  // --- Internal helpers -----------------------------------------------------

  private ensureEntry(mapName: string, key: string): TrackerEntry {
    let inner = this.entries.get(mapName);
    if (!inner) {
      inner = new Map();
      this.entries.set(mapName, inner);
    }
    let slot = inner.get(key);
    if (!slot) {
      slot = { latestOpTimestamp: null, syncedFlag: false, rejection: null };
      inner.set(key, slot);
    }
    return slot;
  }

  /** Tells the listeners of a map of a change, at once or at the end of `together`. */
  private notifyMapChange(mapName: string): void {
    if (this.untold) this.untold.add(mapName);
    else this.tellListeners(mapName, this.refreshSnapshot(mapName));
  }

  /**
   * Recomputes the snapshot of a map with listeners. Gives it if the projection of at
   * least one key changed, else `null`: there is nothing to tell them.
   */
  private refreshSnapshot(mapName: string): ReadonlyMap<string, RecordSyncState> | null {
    // A snapshot costs a pass over the map's keys, and nobody waits for this one.
    if (!this.listeners.has(mapName)) {
      this.snapshots.delete(mapName);
      return null;
    }
    const fresh = this.buildSnapshot(mapName);
    const prev = this.snapshots.get(mapName);
    if (prev && this.snapshotsEqual(prev, fresh)) return null;
    this.snapshots.set(mapName, fresh);
    return fresh;
  }

  private tellListeners(
    mapName: string,
    snapshot: ReadonlyMap<string, RecordSyncState> | null,
  ): void {
    if (!snapshot) return;
    // A copy: a listener that subscribes itself again would be met again without end.
    for (const listener of [...(this.listeners.get(mapName) ?? [])]) {
      // A listener before it closed the client, or made a change, and then all were told
      // of the newer snapshot.
      if (this.snapshots.get(mapName) !== snapshot) return;
      if (!this.listeners.get(mapName)?.has(listener)) continue;
      try {
        listener(snapshot);
      } catch {
        // Defensive: keep other listeners running.
      }
    }
  }

  private buildSnapshot(mapName: string): ReadonlyMap<string, RecordSyncState> {
    const out = new Map<string, RecordSyncState>();
    const inner = this.entries.get(mapName);
    if (!inner) return out;
    for (const [key] of inner) {
      out.set(key, this.get(mapName, key));
    }
    return out;
  }

  private snapshotsEqual(
    a: ReadonlyMap<string, RecordSyncState>,
    b: ReadonlyMap<string, RecordSyncState>,
  ): boolean {
    if (a.size !== b.size) return false;
    for (const [k, v] of a) {
      if (b.get(k) !== v) return false;
    }
    return true;
  }
}
