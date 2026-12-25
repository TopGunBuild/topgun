import { SyncEngine } from './SyncEngine';
import type { LockLease } from './sync/types';

export interface ILock {
  lock(ttl?: number): Promise<boolean>;
  unlock(): Promise<void>;
  isLocked(): boolean;
}

export class DistributedLock implements ILock {
  private syncEngine: SyncEngine;
  private name: string;
  private lease: LockLease | null = null;

  constructor(syncEngine: SyncEngine, name: string) {
    this.syncEngine = syncEngine;
    this.name = name;
  }

  /**
   * Makes one attempt to acquire the lock (TG-LOCK-001).
   *
   * `false` if another client holds it, if there is no connection or it is lost while
   * waiting, and if the server's answer came only after `ttl` or not at all (the wait
   * is `ttl` + 5 s). A lock this handle already holds stays as it is then.
   *
   * @param ttl - How long the server keeps the lock, in milliseconds above 0. Asking
   *   again while the lock is held does not extend it.
   * @returns Promise that resolves true on grant, false on failure
   */
  public async lock(ttl: number = 10000): Promise<boolean> {
    const requestId = crypto.randomUUID();
    try {
      const lease = await this.syncEngine.requestLock(this.name, requestId, ttl);
      if (Date.now() >= lease.until) return false;
      this.lease = lease;
      return true;
    } catch {
      return false;
    }
  }

  /**
   * Releases the lock. Resolves also when the server did not confirm it; the lock
   * then ends by its time.
   */
  public async unlock(): Promise<void> {
    const lease = this.lease;
    this.lease = null;
    // 0: the server has freed it, and its token may be that of another handle's lock
    // by now.
    if (!lease || lease.until === 0) return;
    await this.syncEngine.releaseLock(this.name, crypto.randomUUID(), lease.fencingToken);
  }

  /**
   * Whether this handle holds the lock, as far as the client can know: `false` once
   * its time is over by the client's clock or the connection is lost. It does not ask
   * the server.
   */
  public isLocked(): boolean {
    return this.lease !== null && Date.now() < this.lease.until;
  }
}
