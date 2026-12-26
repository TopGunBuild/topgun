import { PNCounterImpl } from '@topgunbuild/core';
import type { PNCounter, PNCounterState, PNCounterStateObject } from '@topgunbuild/core';
import { SyncEngine } from './SyncEngine';
import type { StorageCalls } from './utils/engineStorage';
import { logger } from './utils/logger';

/**
 * Storage key prefix for PNCounter state persistence.
 */
const COUNTER_STORAGE_PREFIX = '__counter__:';

/** The entries of `state` that are higher than in `other`, if there are any. */
function higherThan(state: PNCounterState, other: PNCounterState): PNCounterState | undefined {
  const pick = (side: keyof PNCounterState) =>
    new Map([...state[side]].filter(([id, count]) => count > (other[side].get(id) ?? 0)));
  const [positive, negative] = [pick('positive'), pick('negative')];
  return positive.size + negative.size > 0 ? { positive, negative } : undefined;
}

/**
 * Client-side handle for a PN Counter.
 *
 * Wraps the core PNCounterImpl and integrates with SyncEngine for (TG-CNT-001):
 * - Automatic sync to server when counter changes, and of what it lacks after a connect
 * - Receiving remote updates from other clients
 * - Local persistence via the storage adapter (IndexedDB in browser)
 *
 * @example
 * ```typescript
 * const counter = client.getPNCounter('votes:retro-42');
 * counter.increment(); // Immediate local update + sync to server
 *
 * counter.subscribe((value) => {
 *   console.log('Current votes:', value);
 * });
 * ```
 */
export class PNCounterHandle implements PNCounter {
  private readonly counter: PNCounterImpl;
  private readonly name: string;
  private readonly syncEngine: SyncEngine;
  private readonly storageAdapter?: StorageCalls;
  private syncScheduled = false;
  private storing = false;
  private storeAgain = false;
  private unsubscribeFromUpdates?: () => void;

  /**
   * @param writerId The id this handle counts under. It must have no other writer: the
   *   counts of two under one id overwrite each other.
   */
  constructor(
    name: string,
    writerId: string,
    syncEngine: SyncEngine,
    storageAdapter?: StorageCalls,
  ) {
    this.name = name;
    this.syncEngine = syncEngine;
    this.storageAdapter = storageAdapter;
    this.counter = new PNCounterImpl({ nodeId: writerId });

    // Restore state from local storage first (async, but fast)
    void this.readStored();

    // Subscribe to remote updates via SyncEngine
    this.unsubscribeFromUpdates = this.syncEngine.onCounterUpdate(name, (state) => {
      this.counter.merge(state);
      void this.store();
      return higherThan(this.counter.getState(), state);
    });

    // Request initial state from server
    this.syncEngine.requestCounter(name);
  }

  /**
   * Merge what the storage holds: the counts of earlier sessions, and of other tabs
   * that share it. News may be unknown to the server too, so it is asked again; what
   * its answer lacks is then sent. Resolves with whether the storage could be read.
   */
  private async readStored(): Promise<boolean> {
    let read = false;
    try {
      const stored = await this.storageAdapter?.getMeta(COUNTER_STORAGE_PREFIX + this.name);
      read = true;
      if (stored?.p && stored.n) {
        const before = this.counter.getState();
        this.counter.merge(PNCounterImpl.objectToState(stored as PNCounterStateObject));
        if (higherThan(this.counter.getState(), before)) this.syncEngine.requestCounter(this.name);
      }
    } catch (err) {
      logger.error({ err, name: this.name }, 'Failed to restore PNCounter from storage');
    }
    return read;
  }

  /**
   * Store the state, one step at a time; a change during a step causes one more. A step
   * reads first, because the storage may hold counts that are not known here, such as
   * those of another tab. If it cannot be read, nothing is written over them: the state
   * is still here, and the next step stores it.
   */
  private async store(): Promise<void> {
    this.storeAgain = true;
    if (!this.storageAdapter || this.storing) return;
    this.storing = true;
    while (this.storeAgain) {
      this.storeAgain = false;
      if (!(await this.readStored())) continue;
      try {
        const stateObj = PNCounterImpl.stateToObject(this.counter.getState());
        await this.storageAdapter.setMeta(COUNTER_STORAGE_PREFIX + this.name, stateObj);
      } catch (err) {
        logger.error({ err, name: this.name }, 'Failed to persist PNCounter to storage');
      }
    }
    this.storing = false;
  }

  /**
   * Get current counter value.
   */
  get(): number {
    return this.counter.get();
  }

  /**
   * Increment by 1 and return new value.
   */
  increment(): number {
    return this.addAndGet(1);
  }

  /**
   * Decrement by 1 and return new value.
   */
  decrement(): number {
    return this.addAndGet(-1);
  }

  /**
   * Add delta (positive or negative) and return new value.
   * @throws TypeError if the count would not be a finite number
   */
  addAndGet(delta: number): number {
    const value = this.counter.addAndGet(delta);
    if (delta !== 0) {
      this.scheduleSync();
      void this.store();
    }
    return value;
  }

  /**
   * Get state for sync.
   */
  getState(): PNCounterState {
    return this.counter.getState();
  }

  /**
   * Merge remote state.
   */
  merge(remote: PNCounterState): void {
    this.counter.merge(remote);
  }

  /**
   * Subscribe to value changes.
   */
  subscribe(listener: (value: number) => void): () => void {
    return this.counter.subscribe(listener);
  }

  /**
   * Get the counter name.
   */
  getName(): string {
    return this.name;
  }

  /**
   * Cleanup resources.
   */
  dispose(): void {
    if (this.unsubscribeFromUpdates) {
      this.unsubscribeFromUpdates();
    }
  }

  /**
   * Schedule sync to server with debouncing.
   * Batches rapid increments to avoid network spam. The own counts are enough: they are
   * totals, so a lost frame is made good by the next one.
   */
  private scheduleSync(): void {
    if (this.syncScheduled) return;
    this.syncScheduled = true;

    // Debounce sync to batch rapid increments (50ms)
    setTimeout(() => {
      this.syncScheduled = false;
      const own = ([id]: [string, number]) => id === this.counter.getNodeId();
      const { positive, negative } = this.counter.getState();
      this.syncEngine.syncCounter(this.name, {
        positive: new Map([...positive].filter(own)),
        negative: new Map([...negative].filter(own)),
      });
    }, 50);
  }
}
