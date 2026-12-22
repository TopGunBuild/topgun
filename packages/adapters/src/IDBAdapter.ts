import type { LWWRecord, ORMapRecord } from '@topgunbuild/core';
import { IStorageAdapter, OpLogEntry, StorageMutation } from '@topgunbuild/client';
import { openDB } from 'idb';
import type { IDBPDatabase } from 'idb';

/**
 * Non-blocking IndexedDB adapter that allows immediate use before initialization completes.
 *
 * Writes made before the database is open are queued and issued, in order, once it is.
 * This enables true "memory-first" behavior where the UI can render immediately
 * without waiting for IndexedDB to initialize (which can take 50-500ms).
 */
export class IDBAdapter implements IStorageAdapter {
  private dbPromise?: Promise<IDBPDatabase>;
  private db?: IDBPDatabase;
  private isReady = false;
  /** The writes made before the database is open, oldest first. */
  private queuedWrites: Array<() => void> = [];
  private initPromise?: Promise<void>;
  private markInitialized!: () => void;
  /** Resolves when `initialize()` is called, not when the database is open. */
  private readonly initialized = new Promise<void>((resolve) => (this.markInitialized = resolve));

  /**
   * Initializes IndexedDB in the background.
   * Returns immediately - does NOT block on IndexedDB being ready.
   * Use waitForReady() if you need to ensure initialization is complete.
   */
  async initialize(dbName: string): Promise<void> {
    // Start initialization but don't await it — non-blocking by design
    this.initPromise = this.initializeInternal(dbName);
    this.markInitialized();
    // Return immediately
  }

  /**
   * Internal initialization that actually opens IndexedDB.
   */
  private async initializeInternal(dbName: string): Promise<void> {
    this.dbPromise = openDB(dbName, 2, {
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

    this.db = await this.dbPromise;
    // One synchronous step: every queued write has created its transaction before
    // any later call can create one, and IndexedDB runs overlapping write
    // transactions in creation order (TG-SYNC-004 (f)). Nothing is awaited in
    // between, or a write made meanwhile would overtake the queued ones.
    this.isReady = true;
    for (const issue of this.queuedWrites.splice(0)) issue();
  }

  /**
   * Waits for IndexedDB to be fully initialized.
   * Call this if you need guaranteed persistence before proceeding.
   */
  async waitForReady(): Promise<void> {
    if (this.isReady) return;
    if (this.initPromise) {
      await this.initPromise;
    }
  }

  /**
   * Issues a write at once, or queues it while the database is not open yet.
   */
  private queueOrExecute<T>(write: () => Promise<T>): Promise<T> {
    if (this.isReady) return write();
    return new Promise<T>((resolve, reject) => {
      this.queuedWrites.push(() => void write().then(resolve, reject));
    });
  }

  async close(): Promise<void> {
    if (this.db) {
      this.db.close();
    }
  }

  // ============================================
  // Read Operations - Wait for ready
  // ============================================

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- return type includes `any` to cover metadata keys that are not LWWRecord or ORMapRecord (e.g. raw meta values)
  async get<V>(key: string): Promise<LWWRecord<V> | ORMapRecord<V>[] | any | undefined> {
    // Read operations must wait for DB to be ready
    await this.waitForReady();
    const result = await this.db?.get('kv_store', key);
    return result?.value;
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- meta values have no fixed schema; callers store arbitrary primitives (strings, numbers, booleans) under meta keys
  async getMeta(key: string): Promise<any> {
    await this.waitForReady();
    const result = await this.db?.get('meta_store', key);
    return result?.value;
  }

  async getPendingOps(): Promise<OpLogEntry[]> {
    // An application may open the storage any time after it built the client. An empty
    // answer until then would say that no op is stored, and the client would send new
    // writes before the stored ones (TG-SYNC-004 (f)).
    await this.initialized;
    await this.waitForReady();
    const all = await this.db?.getAll('op_log');
    // The published 2.0.0 kept acknowledged rows and marked them `synced: 1`. No load
    // returns such a row, so nothing else would ever delete it. This version writes only
    // `synced: 0`, so one load reclaims them all. The load does not wait for it and does
    // not fail with it: the next load tries again.
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- same untyped op_log rows as below
    const acked = all?.filter((op: any) => op.synced === 1).map((op: any) => op.id as number) ?? [];
    this.reclaim(acked).catch((err) => {
      // eslint-disable-next-line no-console -- this package has no logger, and nobody awaits the reclaim
      console.warn(
        'IDBAdapter: could not delete acknowledged op-log rows; retried at the next load',
        err,
      );
    });
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- IDB getAll returns untyped IDBValue; op_log entries are cast to OpLogEntry by the caller after this filter
    return all?.filter((op: any) => op.synced === 0) || [];
  }

  // In steps, so a local write that waits for the op log runs between two of them.
  private async reclaim(ids: number[]): Promise<void> {
    for (let i = 0; i < ids.length; i += 100) {
      await this.deleteOpsInternal(ids.slice(i, i + 100));
    }
  }

  async getAllKeys(): Promise<string[]> {
    await this.waitForReady();
    return ((await this.db?.getAllKeys('kv_store')) as string[]) || [];
  }

  async getAllMetaKeys(): Promise<string[]> {
    await this.waitForReady();
    if (!this.db) {
      // Throw rather than silently return [] — the caller (SyncEngine's held-map
      // snapshot) treats the result as the COMPLETE universe of persisted OR-Map
      // stores for its covering-epoch ACK barrier. An empty answer from an
      // unavailable database would look like "no persisted stores" and let the
      // ACK advance past stores this device actually holds; the throw routes
      // into the engine's fail-closed path (ACKs suppressed for the connection).
      throw new Error('IDBAdapter.getAllMetaKeys called before database is ready');
    }
    return (await this.db.getAllKeys('meta_store')) as string[];
  }

  // ============================================
  // Write Operations - Queue if not ready
  // ============================================

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- IStorageAdapter.put accepts any serialisable value; the adapter is storage-layer agnostic about value schema
  async put(key: string, value: any): Promise<void> {
    return this.queueOrExecute(() => this.putInternal(key, value));
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- internal put mirrors the public signature; IDB structured clone accepts any serialisable value
  private async putInternal(key: string, value: any): Promise<void> {
    await this.db?.put('kv_store', { key, value });
  }

  async remove(key: string): Promise<void> {
    return this.queueOrExecute(() => this.removeInternal(key));
  }

  private async removeInternal(key: string): Promise<void> {
    await this.db?.delete('kv_store', key);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- meta values have no fixed schema; callers store arbitrary primitives (strings, numbers, booleans) under meta keys
  async setMeta(key: string, value: any): Promise<void> {
    return this.queueOrExecute(() => this.setMetaInternal(key, value));
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- internal setMeta mirrors the public signature; meta values are arbitrary primitives stored by the sync engine
  private async setMetaInternal(key: string, value: any): Promise<void> {
    await this.db?.put('meta_store', { key, value });
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- batch put accepts a mixed-value map; values are serialised by IDB structured clone regardless of shape
  async batchPut(entries: Map<string, any>): Promise<void> {
    return this.queueOrExecute(() => this.batchPutInternal(entries));
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- internal batchPut mirrors the public signature; values are stored as-is by IDB structured clone
  private async batchPutInternal(entries: Map<string, any>): Promise<void> {
    const tx = this.db?.transaction('kv_store', 'readwrite');
    if (!tx) return;

    await Promise.all(
      Array.from(entries.entries()).map(([key, value]) => tx.store.put({ key, value })),
    );
    await tx.done;
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- op log entries arrive as OpLogEntry but IStorageAdapter.appendOpLog signature uses any to stay storage-backend agnostic
  async appendOpLog(entry: any): Promise<number> {
    return this.queueOrExecute(() => this.appendOpLogInternal(entry));
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- internal appendOpLog mirrors public signature; IDB add returns the auto-incremented key
  private async appendOpLogInternal(entry: any): Promise<number> {
    const entryToSave = { ...entry, synced: 0 };
    return (await this.db?.add('op_log', entryToSave)) as number;
  }

  /**
   * @deprecated The engine deletes acknowledged rows by id ({@link deleteOps}). Kept for an
   * older client: it deletes every row up to `lastId`, another tab's unsent ones included.
   */
  async markOpsSynced(lastId: number): Promise<void> {
    return this.queueOrExecute(() => this.markOpsSyncedInternal(lastId));
  }

  private async markOpsSyncedInternal(lastId: number): Promise<void> {
    const tx = this.db?.transaction('op_log', 'readwrite');
    if (!tx) return;
    await tx.store.delete(IDBKeyRange.upperBound(lastId));
    await tx.done;
  }

  async deleteOp(id: number): Promise<void> {
    return this.queueOrExecute(() => this.deleteOpInternal(id));
  }

  private async deleteOpInternal(id: number): Promise<void> {
    if (!this.db) {
      throw new Error('IDBAdapter.deleteOp called before database is ready');
    }
    await this.db.delete('op_log', id);
  }

  async deleteOps(ids: number[]): Promise<void> {
    return this.queueOrExecute(() => this.deleteOpsInternal(ids));
  }

  // One transaction for all ids: every row goes, or none does and the promise rejects.
  private async deleteOpsInternal(ids: number[]): Promise<void> {
    if (ids.length === 0) return;
    if (!this.db) {
      throw new Error('IDBAdapter.deleteOps called before database is ready');
    }
    const tx = this.db.transaction('op_log', 'readwrite');
    try {
      for (const id of ids) void tx.store.delete(id);
    } catch (err) {
      tx.abort();
      await tx.done.catch(() => undefined);
      throw err;
    }
    await tx.done;
  }

  async commitWrite(mutations: StorageMutation[], op: Omit<OpLogEntry, 'id'>): Promise<number> {
    return this.queueOrExecute(() => this.commitWriteInternal(mutations, op));
  }

  // Crash-consistent local write: apply every KV/meta mutation AND append the op log entry
  // in ONE readwrite transaction spanning all affected stores, so a record and its pending
  // op are never observable independently (no record-without-op, no op-without-record).
  private async commitWriteInternal(
    mutations: StorageMutation[],
    op: Omit<OpLogEntry, 'id'>,
  ): Promise<number> {
    if (!this.db) {
      throw new Error('IDBAdapter.commitWrite called before database is ready');
    }
    const storeNames = new Set<'kv_store' | 'meta_store'>(['kv_store']);
    for (const m of mutations) {
      storeNames.add(m.store === 'meta' ? 'meta_store' : 'kv_store');
    }
    const tx = this.db.transaction([...storeNames, 'op_log'], 'readwrite');
    for (const m of mutations) {
      const store = tx.objectStore(m.store === 'meta' ? 'meta_store' : 'kv_store');
      if (m.type === 'remove') {
        await store.delete(m.key);
      } else {
        await store.put({ key: m.key, value: m.value });
      }
    }
    const id = (await tx.objectStore('op_log').add({ ...op, synced: 0 })) as number;
    await tx.done;
    return id;
  }
}
