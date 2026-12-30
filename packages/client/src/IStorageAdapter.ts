import type { LWWRecord, ORMapRecord } from '@topgunbuild/core';

export interface OpLogEntry {
  id?: number; // Auto-increment
  key: string;
  op: 'PUT' | 'REMOVE' | 'OR_ADD' | 'OR_REMOVE';
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- op log value type varies by map; the adapter stores it opaquely
  value?: any; // For LWW PUT
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- LWWRecord value type erased in the op log; maps use their own generic at runtime
  record?: LWWRecord<any>; // LWW Record
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- ORMapRecord value type erased in the op log
  orRecord?: ORMapRecord<any>; // ORMap Record
  orTag?: string; // ORMap Remove Tag
  hlc?: string; // Serialized timestamp
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- raw timestamp object shape varies (may be Timestamp or HLC object); stored opaquely in the op log
  timestamp?: any; // Raw timestamp object if needed
  synced: number; // 0 or 1
  mapName: string; // Added mapName for filtering
  /**
   * The origin of the engine that wrote the row (32 lowercase hex). Stored and
   * returned as given, like every field of the row: a resend carries the origin
   * of its row. An adapter that drops it costs nothing but de-duplication: the
   * op is sent without an origin.
   */
  opOrigin?: string;
}

/**
 * A single store-level mutation that participates in an atomic {@link IStorageAdapter.commitWrite}.
 * `put` writes `value` under `key`; `remove` deletes `key`. `store` selects the durable
 * namespace: `'kv'` for record/value entries, `'meta'` for ORMap tombstone lists and
 * sync watermarks.
 */
export interface StorageMutation {
  store: 'kv' | 'meta';
  type: 'put' | 'remove';
  key: string;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- mutation values are storage-schema agnostic (LWWRecord, ORMapRecord[], tombstone arrays); stored opaquely
  value?: any;
}

/**
 * Writes take effect in the order of the calls: of two calls that write one entry the
 * later one stays, and op rows get ascending ids in that order. Calls that append an op
 * also resolve in that order: the engine puts an op in its op log, and sends it, when its
 * call resolves. The engine issues a write without waiting for the one before it, so an
 * adapter that awaits anything before its store has the write (an encryption, a queue, a
 * worker) keeps the order itself (TG-SYNC-004 (f)).
 */
export interface IStorageAdapter {
  /**
   * Opens the store. The client calls it once, in its constructor. It may be called
   * again on a store that is open or opening, because the application may have opened it
   * first: that call opens nothing and ends as the first.
   *
   * Any other method may be called before the store is open. It waits for the open, for
   * ever if nobody calls `initialize`, and rejects if the open failed. It never answers
   * "nothing" for a store that was not asked (TG-SYNC-004 (f)).
   */
  initialize(dbName: string): Promise<void>;
  close(): Promise<void>;

  /**
   * Resolves once the store is open, and rejects if it cannot be opened. Needed when
   * `initialize` returns before that.
   */
  waitForReady?(): Promise<void>;

  // KV Operations
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- return includes `any` to cover metadata keys that are not LWWRecord or ORMapRecord; callers narrow the result
  get<V>(key: string): Promise<LWWRecord<V> | ORMapRecord<V>[] | any | undefined>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- storage adapter is value-schema agnostic; accepts any serialisable value from the caller
  put(key: string, value: any): Promise<void>;
  remove(key: string): Promise<void>;

  // Metadata / Special keys
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- meta values have no fixed schema; callers store arbitrary primitives (strings, numbers, booleans) under meta keys
  getMeta(key: string): Promise<any>;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- meta values have no fixed schema; callers store arbitrary primitives under meta keys
  setMeta(key: string, value: any): Promise<void>;
  /**
   * Stores the value if the key has none, and returns the one that is stored then. It is one
   * atomic step over all connections to the store, another tab's included; a stored `null`
   * or `undefined` counts as none. Optional: without it, two first uses of one encrypted
   * store at the same moment can each make a key, and what one of them stored is lost.
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- as setMeta
  setMetaIfAbsent?(key: string, value: any): Promise<any>;

  // Batch
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- batch put accepts a mixed-value map; values are stored by IDB structured clone regardless of shape
  batchPut(entries: Map<string, any>): Promise<void>;

  // OpLog
  /**
   * Appends an op and returns its row id. A row id is never issued twice in the life of
   * the store, deleted rows included: a late or retried delete of a row whose id was
   * issued again would remove another, unsent write. (SQLite needs `AUTOINCREMENT`.)
   *
   * A call may reject after its row was committed (a timeout on the JavaScript side, a
   * worker or bridge whose outcome is unknown): the engine does not rely on a rejected
   * call leaving no row, and reports no op origin floor that such a row could be below.
   */
  appendOpLog(entry: Omit<OpLogEntry, 'id'>): Promise<number>;
  /**
   * Returns the unsent ops in ascending row-id order: the engine sends them in the order
   * of the answer. It reads them once.
   */
  getPendingOps(): Promise<OpLogEntry[]>;
  /**
   * Deletes every op with `id <= lastId`.
   *
   * @deprecated The engine does not call it: a prefix of the op log can hold rows the
   * caller knows nothing about, another tab's unsent writes included. Acknowledged rows
   * are deleted by id, with {@link deleteOps} or {@link deleteOp}.
   */
  markOpsSynced?(lastId: number): Promise<void>;

  /**
   * Deletes the row of a single op by its numeric id. Deleting an absent row succeeds.
   * Callers holding a stringified id must coerce to a number at the boundary.
   */
  deleteOp(id: number): Promise<void>;

  /**
   * Deletes the rows with exactly these ids in one atomic step: all of them or, when it
   * rejects, none. An absent row is not an error. Optional: without it the engine calls
   * {@link deleteOp} once per row.
   */
  deleteOps?(ids: number[]): Promise<void>;

  /**
   * Atomically commits a set of KV/meta mutations together with the op-log entry that
   * records the mutation, in a **single** durable transaction, returning the appended op's
   * auto-increment id. This is the crash-consistent local-write primitive: a record and its
   * pending op are never observable independently (no record-without-op, no op-without-record).
   *
   * Adapters that cannot span stores in one transaction MUST still implement the method as
   * an awaited sequential best-effort commit (op appended last so a partial failure leaves a
   * record without an op rather than the reverse).
   *
   * As for {@link appendOpLog}, a call that rejects after its op row was committed is safe:
   * the engine reports no op origin floor that row could be below.
   */
  commitWrite(mutations: StorageMutation[], op: Omit<OpLogEntry, 'id'>): Promise<number>;

  // Iteration
  getAllKeys(): Promise<string[]>;

  /**
   * Every key currently in the meta store, including reserved `__sys__:`-prefixed
   * keys (e.g. `__sys__:{mapName}:tombstones`). Mirrors {@link getAllKeys} for the
   * `kv` namespace. Used to enumerate OR-Map stores a prior session persisted but
   * this process has not yet instantiated via `getORMap()` — the consistent
   * held-map snapshot the covering-epoch ACK min-barrier reads (see
   * `SyncEngine.computeHeldOrMapNames`). A held OR-Map this process never learns
   * about would otherwise be silently excluded from the barrier, reopening the
   * exact cross-map ACK-inflation gap the barrier exists to close.
   */
  getAllMetaKeys(): Promise<string[]>;
}
