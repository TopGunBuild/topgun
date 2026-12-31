import type { IStorageAdapter, OpLogEntry, StorageMutation } from '../IStorageAdapter';
import { logger } from './logger';

/** The calls the client makes of its storage once somebody has opened it. */
export type StorageCalls = Omit<
  IStorageAdapter,
  'initialize' | 'close' | 'waitForReady' | 'markOpsSynced' | 'setMetaIfAbsent'
>;

/**
 * Whether a map that is loaded takes, and shows, what was read of it when that is `read` keys:
 * after the first, 10, 100 and 1,000 keys and then after every 10,000, besides at the end. Each
 * time costs a copy of the map, so once per key would freeze the page; only at the end, a slow
 * storage or a large map would show nothing for long and then hold up the page at once.
 */
export const endsRestoreStep = (read: number): boolean =>
  read === 1 || read === 10 || read === 100 || read === 1_000 || read % 10_000 === 0;

/**
 * The storage of an engine: it opens the adapter, and everything that reads or writes
 * for the engine does it here (TG-SYNC-004 (f)).
 *
 * After an open that failed the engine works as on an empty storage: a read gives
 * nothing, a write of the engine's own does nothing, and nobody has to handle a
 * rejection. Only a commit of the application rejects, with the error of the open.
 */
export class EngineStorage implements StorageCalls {
  /** Ends as the open does. It is handled here, so nobody has to await it. */
  readonly opened: Promise<void>;
  /** Resolves when the open has ended, either way. */
  readonly ended: Promise<void>;
  /** Present only when the adapter has it: without it the caller deletes row by row. */
  readonly deleteOps?: (ids: number[]) => Promise<void>;
  private state: 'opening' | 'open' | 'failed' = 'opening';
  private error: unknown;

  constructor(private readonly adapter: IStorageAdapter) {
    // Only JavaScript can leave it out. Failed from the start, so nothing calls it.
    if (!adapter) {
      this.state = 'failed';
      this.error = new Error(
        'No storage was given to the client: pass the `storage` option, for example `storage: new IDBAdapter()`',
      );
    }
    // An adapter may throw instead of rejecting.
    this.opened = (async () => {
      if (!adapter) throw this.error;
      await adapter.initialize('topgun_offline_db');
      await adapter.waitForReady?.();
    })();
    this.ended = this.opened.then(
      () => {
        this.state = 'open';
      },
      (err) => {
        this.state = 'failed';
        this.error = err;
        // Where there is no storage to open (a server-side render), it is no fault.
        const level = (err as Error | undefined)?.name === 'NotSupportedError' ? 'warn' : 'error';
        logger[level](
          { err },
          'The storage could not be opened: data is shown but not stored, and writes are not sent',
        );
      },
    );
    if (adapter?.deleteOps) {
      this.deleteOps = (ids) => this.work(() => adapter.deleteOps!(ids), undefined);
    }
  }

  get isOpen(): boolean {
    return this.state === 'open';
  }

  /**
   * Tells whether a call that just rejected did so because the storage never opened.
   * The rejection can be a few steps ahead of the open's own, so an open that runs
   * gets one timer turn to end; one that still runs then is not the reason.
   */
  afterRejection(tell: (neverOpened: boolean) => void): void {
    if (this.state !== 'opening') tell(this.state === 'failed');
    else setTimeout(() => tell(this.state === 'failed'), 0);
  }

  private async work<T>(call: () => Promise<T>, nothing: T): Promise<T> {
    if (this.state === 'failed') return nothing;
    try {
      return await call();
    } catch (err) {
      if (await new Promise<boolean>((tell) => this.afterRejection(tell))) return nothing;
      throw err;
    }
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- as IStorageAdapter.get
  get(key: string): Promise<any> {
    return this.work(() => this.adapter.get(key), undefined);
  }
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- as IStorageAdapter.getMeta
  getMeta(key: string): Promise<any> {
    return this.work(() => this.adapter.getMeta(key), undefined);
  }
  getAllKeys(): Promise<string[]> {
    return this.work(() => this.adapter.getAllKeys(), []);
  }
  getAllMetaKeys(): Promise<string[]> {
    return this.work(() => this.adapter.getAllMetaKeys(), []);
  }
  getPendingOps(): Promise<OpLogEntry[]> {
    return this.work(() => this.adapter.getPendingOps(), []);
  }

  put(key: string, value: unknown): Promise<void> {
    return this.work(() => this.adapter.put(key, value), undefined);
  }
  remove(key: string): Promise<void> {
    return this.work(() => this.adapter.remove(key), undefined);
  }
  setMeta(key: string, value: unknown): Promise<void> {
    return this.work(() => this.adapter.setMeta(key, value), undefined);
  }
  batchPut(entries: Map<string, unknown>): Promise<void> {
    return this.work(() => this.adapter.batchPut(entries), undefined);
  }
  deleteOp(id: number): Promise<void> {
    return this.work(() => this.adapter.deleteOp(id), undefined);
  }

  commitWrite(mutations: StorageMutation[], op: Omit<OpLogEntry, 'id'>): Promise<number> {
    if (this.state === 'failed') return Promise.reject(this.error);
    return this.adapter.commitWrite(mutations, op);
  }
  appendOpLog(op: Omit<OpLogEntry, 'id'>): Promise<number> {
    if (this.state === 'failed') return Promise.reject(this.error);
    return this.adapter.appendOpLog(op);
  }
}
