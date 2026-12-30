import { toStorable } from '@topgunbuild/core';
import type { LWWRecord, ORMapRecord } from '@topgunbuild/core';
import { IStorageAdapter, OpLogEntry, StorageMutation } from '@topgunbuild/client';
import { openDB } from 'idb';
import type { IDBPDatabase, IDBPTransaction } from 'idb';

/** The name the client opens its storage with. */
const CLIENT_DB_NAME = 'topgun_offline_db';

/**
 * A stored record or op as this version stores it (TG-VAL-001): an earlier one kept a Date
 * as a Date. What cannot be converted is given back as it is, because it is the only copy.
 */
function readable<T>(stored: T): T {
  try {
    return toStorable(stored);
  } catch {
    return stored;
  }
}

/**
 * Non-blocking IndexedDB adapter that allows immediate use before initialization completes.
 *
 * Writes made before the database is open are queued and issued, in order, once it is.
 * This enables true "memory-first" behavior where the UI can render immediately
 * without waiting for IndexedDB to initialize (which can take 50-500ms).
 */
export class IDBAdapter implements IStorageAdapter {
  private dbName?: string;
  /** The running or ended open of the database `dbName` names. */
  private opening?: Promise<IDBPDatabase>;
  private db?: IDBPDatabase;
  /** Why every call rejects until the next `initialize()`: the open failed, or `close()`. */
  private unavailable?: { error: unknown };
  /** The writes made before the database is open, oldest first. */
  private queuedWrites: Array<{
    issue: (db: IDBPDatabase) => void;
    reject: (error: unknown) => void;
  }> = [];
  private warnedOfName = false;
  private closing?: Promise<void>;
  private settleFirstOpen!: (opening: Promise<IDBPDatabase>) => void;
  /** Ends as the first open does, for a read made before `initialize()`. */
  private readonly firstOpen = new Promise<IDBPDatabase>((resolve) => {
    this.settleFirstOpen = resolve;
  });

  /**
   * Opens the database in the background and returns immediately; await
   * {@link waitForReady} to know that it is open.
   *
   * The first call decides the name. The client makes this call itself, so an
   * application that wants a name of its own calls it before it builds the client. A
   * call made while the database is open or opening has no effect; after `close()`, or
   * after an open that failed, the database is opened again. The client's own name,
   * `topgun_offline_db`, never replaces another one the adapter was given: it opens that
   * one again, so an application that wants the default database after all needs a new
   * adapter.
   */
  async initialize(dbName: string): Promise<void> {
    if (this.opening && !this.unavailable) {
      // The client asks for its default name whatever the application chose before.
      if (dbName !== this.dbName && dbName !== CLIENT_DB_NAME && !this.warnedOfName) {
        this.warnedOfName = true;
        // eslint-disable-next-line no-console -- this package has no logger, and the application would look for its data in the other database
        console.warn(
          `IDBAdapter: initialize("${dbName}") has no effect, the database "${this.dbName}" is in use. ` +
            'To choose the name, call initialize() before you create the client.',
        );
      }
      return;
    }
    this.dbName = dbName === CLIENT_DB_NAME ? (this.dbName ?? dbName) : dbName;
    this.db = undefined;
    this.unavailable = undefined;
    this.opening = this.open(this.dbName, this.queuedWrites);
    // Reported by whoever waits for the open.
    this.opening.catch(() => undefined);
    this.settleFirstOpen(this.opening);
    this.firstOpen.catch(() => undefined);
  }

  /** Opens a database and issues the writes in `queued`, or rejects them. */
  private async open(dbName: string, queued: IDBAdapter['queuedWrites']): Promise<IDBPDatabase> {
    // Closed meanwhile, and perhaps opened again: this open is not the adapter's any more.
    const isCurrent = () => queued === this.queuedWrites;
    try {
      if (!globalThis.indexedDB) {
        throw Object.assign(
          new Error('IDBAdapter needs IndexedDB, which only a browser has: nothing is stored here'),
          { name: 'NotSupportedError' },
        );
      }
      const db = await openDB(dbName, 2, {
        // Additive-only invariant: this upgrade MUST NOT drop, clear, or rewrite
        // existing kv_store/meta_store keys. The map-name → storage-key scheme is
        // kept injective for new data by forbidding ':' in map names at creation
        // (no destructive key migration); legacy colon-named record data
        // re-converges from the server, so an existing colon-free store simply
        // opens and restores all prior records with no data loss.
        upgrade(db) {
          if (!db.objectStoreNames.contains('kv_store')) {
            db.createObjectStore('kv_store', { keyPath: 'key' });
          }
          if (!db.objectStoreNames.contains('op_log')) {
            db.createObjectStore('op_log', { keyPath: 'id', autoIncrement: true });
          }
          if (!db.objectStoreNames.contains('meta_store')) {
            db.createObjectStore('meta_store', { keyPath: 'key' });
          }
        },
      });
      // One synchronous step: every queued write has created its transaction before
      // any later call can create one, and IndexedDB runs overlapping write
      // transactions in creation order (TG-SYNC-004 (f)). Nothing is awaited in
      // between, or a write made meanwhile would overtake the queued ones.
      if (isCurrent()) this.db = db;
      for (const { issue } of queued.splice(0)) issue(db);
      return db;
    } catch (error) {
      if (isCurrent()) this.unavailable = { error };
      for (const { reject } of queued.splice(0)) reject(error);
      throw error;
    }
  }

  /**
   * The database, once it is open: that of the open which runs now, not the one a close()
   * and a new initialize() put in its place. An application may open the storage any time
   * later. An answer until then would say that nothing is stored: the client would send new
   * writes before the stored ones, and an encrypted store would get a new salt over the one
   * its data was sealed with (TG-SYNC-004 (f)).
   */
  private async ready(): Promise<IDBPDatabase> {
    if (this.unavailable) throw this.unavailable.error;
    return this.opening ?? this.firstOpen;
  }

  /**
   * Waits for the database to be open, for ever if nobody calls `initialize()`. Rejects if
   * it could not be opened, or was closed.
   */
  async waitForReady(): Promise<void> {
    await this.ready();
  }

  /**
   * Issues a write at once, or queues it while the database is not open yet.
   */
  private queueOrExecute<T>(write: (db: IDBPDatabase) => Promise<T>): Promise<T> {
    if (this.unavailable) return Promise.reject(this.unavailable.error);
    if (this.db) return write(this.db);
    return new Promise<T>((resolve, reject) => {
      this.queuedWrites.push({
        issue: (db) => void write(db).then(resolve, reject),
        reject,
      });
    });
  }

  /**
   * Closes the database: from here on every call rejects until `initialize()` is called
   * again. Writes queued behind an open that still runs are issued first, so the promise
   * ends only after that open has, however long another connection blocks it. A second
   * call ends with the first.
   */
  async close(): Promise<void> {
    if (!this.unavailable) this.closing = this.closeOpen();
    await this.closing;
  }

  private async closeOpen(): Promise<void> {
    const error = new Error('IDBAdapter: the database is closed');
    this.unavailable = { error };
    const queued = this.queuedWrites;
    this.queuedWrites = [];
    if (this.opening) {
      const db = await this.opening.catch(() => undefined);
      db?.close();
      return;
    }
    for (const { reject } of queued) reject(error);
    this.settleFirstOpen(Promise.reject(error));
    this.firstOpen.catch(() => undefined);
  }

  // ============================================
  // Read Operations - Wait for ready
  // ============================================

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- return type includes `any` to cover metadata keys that are not LWWRecord or ORMapRecord (e.g. raw meta values)
  async get<V>(key: string): Promise<LWWRecord<V> | ORMapRecord<V>[] | any | undefined> {
    const db = await this.ready();
    const value = (await db.get('kv_store', key))?.value;
    return Array.isArray(value) ? value.map(readable) : readable(value);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- meta values have no fixed schema; callers store arbitrary primitives (strings, numbers, booleans) under meta keys
  async getMeta(key: string): Promise<any> {
    const db = await this.ready();
    const result = await db.get('meta_store', key);
    return result?.value;
  }

  async getPendingOps(): Promise<OpLogEntry[]> {
    const db = await this.ready();
    const all = await db.getAll('op_log');
    // The published 2.0.0 kept acknowledged rows and marked them `synced: 1`. No load
    // returns such a row, so nothing else would ever delete it. This version writes only
    // `synced: 0`, so one load reclaims them all. The load does not wait for it and does
    // not fail with it: the next load tries again.
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- same untyped op_log rows as below
    const acked = all.filter((op: any) => op.synced === 1).map((op: any) => op.id as number);
    this.reclaim(db, acked).catch((err) => {
      // eslint-disable-next-line no-console -- this package has no logger, and nobody awaits the reclaim
      console.warn(
        'IDBAdapter: could not delete acknowledged op-log rows; retried at the next load',
        err,
      );
    });
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- IDB getAll returns untyped IDBValue; op_log entries are cast to OpLogEntry by the caller after this filter
    return all.filter((op: any) => op.synced === 0).map(readable);
  }

  // In steps, so a local write that waits for the op log runs between two of them.
  private async reclaim(db: IDBPDatabase, ids: number[]): Promise<void> {
    for (let i = 0; i < ids.length; i += 100) {
      await this.deleteOpsInternal(db, ids.slice(i, i + 100));
    }
  }

  async getAllKeys(): Promise<string[]> {
    const db = await this.ready();
    return (await db.getAllKeys('kv_store')) as string[];
  }

  async getAllMetaKeys(): Promise<string[]> {
    const db = await this.ready();
    return (await db.getAllKeys('meta_store')) as string[];
  }

  // ============================================
  // Write Operations - Queue if not ready
  // ============================================

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- IStorageAdapter.put accepts any serialisable value; the adapter is storage-layer agnostic about value schema
  async put(key: string, value: any): Promise<void> {
    return this.queueOrExecute((db) => this.putInternal(db, key, value));
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- internal put mirrors the public signature; IDB structured clone accepts any serialisable value
  private async putInternal(db: IDBPDatabase, key: string, value: any): Promise<void> {
    await db.put('kv_store', { key, value });
  }

  async remove(key: string): Promise<void> {
    return this.queueOrExecute((db) => this.removeInternal(db, key));
  }

  private async removeInternal(db: IDBPDatabase, key: string): Promise<void> {
    await db.delete('kv_store', key);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- meta values have no fixed schema; callers store arbitrary primitives (strings, numbers, booleans) under meta keys
  async setMeta(key: string, value: any): Promise<void> {
    return this.queueOrExecute((db) => this.setMetaInternal(db, key, value));
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- internal setMeta mirrors the public signature; meta values are arbitrary primitives stored by the sync engine
  private async setMetaInternal(db: IDBPDatabase, key: string, value: any): Promise<void> {
    await db.put('meta_store', { key, value });
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- as setMeta
  async setMetaIfAbsent(key: string, value: any): Promise<any> {
    return this.queueOrExecute(async (db) => {
      const [stored] = await this.atomically(db, ['meta_store'], (tx) => {
        const store = tx.objectStore('meta_store');
        const look = async () => {
          const present = (await store.get(key))?.value;
          if (present != null) return present;
          await store.put({ key, value });
          return value;
        };
        return [look()];
      });
      return stored;
    });
  }

  /**
   * Issues requests in one write transaction. All of them take effect or, when one cannot
   * be issued or fails, none, and the promise rejects with the first error.
   */
  private async atomically<T>(
    db: IDBPDatabase,
    stores: string[],
    issue: (tx: IDBPTransaction<unknown, string[], 'readwrite'>) => Array<Promise<T>>,
  ): Promise<T[]> {
    const tx = db.transaction(stores, 'readwrite');
    // It rejects beside the request that failed, and nobody else would handle that.
    tx.done.catch(() => undefined);
    try {
      const results = await Promise.all(issue(tx));
      await tx.done;
      return results;
    } catch (err) {
      try {
        // A value that cannot be stored throws and leaves the transaction to commit the rest.
        tx.abort();
      } catch {
        // It has ended by itself.
      }
      throw err;
    }
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- batch put accepts a mixed-value map; values are serialised by IDB structured clone regardless of shape
  async batchPut(entries: Map<string, any>): Promise<void> {
    await this.queueOrExecute((db) =>
      this.atomically(db, ['kv_store'], (tx) => {
        const store = tx.objectStore('kv_store');
        return Array.from(entries, ([key, value]) => store.put({ key, value }));
      }),
    );
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- op log entries arrive as OpLogEntry but IStorageAdapter.appendOpLog signature uses any to stay storage-backend agnostic
  async appendOpLog(entry: any): Promise<number> {
    return this.queueOrExecute((db) => this.appendOpLogInternal(db, entry));
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- internal appendOpLog mirrors public signature; IDB add returns the auto-incremented key
  private async appendOpLogInternal(db: IDBPDatabase, entry: any): Promise<number> {
    const entryToSave = { ...entry, synced: 0 };
    return (await db.add('op_log', entryToSave)) as number;
  }

  /**
   * @deprecated The engine deletes acknowledged rows by id ({@link deleteOps}). Kept for an
   * older client: it deletes every row up to `lastId`, another tab's unsent ones included.
   */
  async markOpsSynced(lastId: number): Promise<void> {
    return this.queueOrExecute((db) => this.markOpsSyncedInternal(db, lastId));
  }

  private async markOpsSyncedInternal(db: IDBPDatabase, lastId: number): Promise<void> {
    const tx = db.transaction('op_log', 'readwrite');
    await tx.store.delete(IDBKeyRange.upperBound(lastId));
    await tx.done;
  }

  async deleteOp(id: number): Promise<void> {
    return this.queueOrExecute((db) => this.deleteOpInternal(db, id));
  }

  private async deleteOpInternal(db: IDBPDatabase, id: number): Promise<void> {
    await db.delete('op_log', id);
  }

  async deleteOps(ids: number[]): Promise<void> {
    return this.queueOrExecute((db) => this.deleteOpsInternal(db, ids));
  }

  // One transaction for all ids: every row goes, or none does and the promise rejects.
  private async deleteOpsInternal(db: IDBPDatabase, ids: number[]): Promise<void> {
    if (ids.length === 0) return;
    await this.atomically(db, ['op_log'], (tx) => {
      const store = tx.objectStore('op_log');
      return ids.map((id) => store.delete(id));
    });
  }

  async commitWrite(mutations: StorageMutation[], op: Omit<OpLogEntry, 'id'>): Promise<number> {
    return this.queueOrExecute((db) => this.commitWriteInternal(db, mutations, op));
  }

  // Crash-consistent local write: apply every KV/meta mutation AND append the op log entry
  // in ONE readwrite transaction spanning all affected stores, so a record and its pending
  // op are never observable independently (no record-without-op, no op-without-record).
  private async commitWriteInternal(
    db: IDBPDatabase,
    mutations: StorageMutation[],
    op: Omit<OpLogEntry, 'id'>,
  ): Promise<number> {
    const storeOf = (m: StorageMutation) => (m.store === 'meta' ? 'meta_store' : 'kv_store');
    const results = await this.atomically<IDBValidKey | void>(
      db,
      [...new Set(['kv_store', ...mutations.map(storeOf), 'op_log'])],
      (tx) => [
        ...mutations.map((m) => {
          const store = tx.objectStore(storeOf(m));
          return m.type === 'remove'
            ? store.delete(m.key)
            : store.put({ key: m.key, value: m.value });
        }),
        tx.objectStore('op_log').add({ ...op, synced: 0 }),
      ],
    );
    // The op-log add is always the last request, so its id is the last result: do not
    // read `mutations.length` again after the await, where a caller could have changed it.
    return results[results.length - 1] as number;
  }
}
