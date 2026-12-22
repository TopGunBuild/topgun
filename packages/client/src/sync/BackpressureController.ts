/**
 * BackpressureController
 *
 * Handles all backpressure operations for SyncEngine:
 * - Monitors pending operations count via shared opLog reference
 * - Implements pause/throw/drop-oldest strategies
 * - Emits high/low water mark events
 * - Manages paused writes and capacity waiting
 */

import type {
  BackpressureConfig,
  BackpressureStatus,
  BackpressureThresholdEvent,
  OperationDroppedEvent,
} from '../BackpressureConfig';
import { BackpressureError } from '../errors/BackpressureError';
import type { OpLogEntry } from '../SyncEngine';
import type { IBackpressureController, BackpressureControllerConfig } from './types';
import { logger } from '../utils/logger';

/**
 * BackpressureController manages flow control for pending operations.
 *
 * It receives a shared reference to opLog from SyncEngine and uses it
 * to count pending operations and implement drop-oldest strategy.
 * SyncEngine retains ownership of opLog.
 */
export class BackpressureController implements IBackpressureController {
  private readonly config: BackpressureConfig;
  private readonly opLog: OpLogEntry[];
  private readonly onOpDropped?: (op: OpLogEntry) => void;

  // Internal state
  private backpressurePaused: boolean = false;
  /**
   * The paused writes in the order they were made, each as the call that lets it
   * go. The first stays here after it was let go, until its commit is issued:
   * whoever finds the line empty can overtake nobody (TG-SYNC-004 (f)).
   */
  private readonly line: Array<() => void> = [];
  private highWaterMarkEmitted: boolean = false;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- backpressure event listeners accept heterogeneous args depending on event type (threshold, dropped); a discriminated union per event would require one handler type per event name
  private backpressureListeners: Map<string, Set<(...args: any[]) => void>> = new Map();

  constructor(controllerConfig: BackpressureControllerConfig) {
    this.config = controllerConfig.config;
    this.opLog = controllerConfig.opLog; // Shared reference, not a copy
    this.onOpDropped = controllerConfig.onOpDropped;
  }

  // ============================================
  // Status Methods
  // ============================================

  /**
   * Get the current number of pending (unsynced) operations.
   */
  public getPendingOpsCount(): number {
    return this.opLog.filter((op) => !op.synced).length;
  }

  /**
   * Get the current backpressure status.
   */
  public getBackpressureStatus(): BackpressureStatus {
    const pending = this.getPendingOpsCount();
    const max = this.config.maxPendingOps;
    return {
      pending,
      max,
      percentage: max > 0 ? pending / max : 0,
      isPaused: this.backpressurePaused,
      strategy: this.config.strategy,
    };
  }

  /**
   * Returns true if writes are currently paused due to backpressure.
   */
  public isBackpressurePaused(): boolean {
    return this.backpressurePaused;
  }

  // ============================================
  // Check Methods
  // ============================================

  /**
   * Check backpressure before adding a new operation.
   * May pause, throw, or drop depending on strategy.
   *
   * A write that had to wait gets a function back, and the next write in line
   * goes only after it was called: call it in the synchronous step that issues
   * the commit, or when the write ends without one. Calling it again is harmless.
   */
  public async checkBackpressure(): Promise<(() => void) | undefined> {
    const pendingCount = this.getPendingOpsCount();

    if (pendingCount < this.config.maxPendingOps && this.line.length === 0) {
      return undefined; // Capacity available
    }

    switch (this.config.strategy) {
      case 'pause':
        return this.waitInLine();
      case 'throw':
        throw new BackpressureError(pendingCount, this.config.maxPendingOps);
      case 'drop-oldest':
        this.dropOldestOp();
        return undefined;
    }
  }

  /**
   * Check high water mark and emit event if threshold reached.
   */
  public checkHighWaterMark(): void {
    const pendingCount = this.getPendingOpsCount();
    const threshold = Math.floor(this.config.maxPendingOps * this.config.highWaterMark);

    if (pendingCount >= threshold && !this.highWaterMarkEmitted) {
      this.highWaterMarkEmitted = true;
      logger.warn(
        { pending: pendingCount, max: this.config.maxPendingOps },
        'Backpressure high water mark reached',
      );
      this.emitBackpressureEvent('backpressure:high', {
        pending: pendingCount,
        max: this.config.maxPendingOps,
      });
    }
  }

  /**
   * Check low water mark and resume paused writes if threshold reached.
   */
  public checkLowWaterMark(): void {
    const pendingCount = this.getPendingOpsCount();
    const lowThreshold = Math.floor(this.config.maxPendingOps * this.config.lowWaterMark);
    const highThreshold = Math.floor(this.config.maxPendingOps * this.config.highWaterMark);

    // Reset high water mark flag when below high threshold
    if (pendingCount < highThreshold && this.highWaterMarkEmitted) {
      this.highWaterMarkEmitted = false;
    }

    // Emit low water mark event when crossing below threshold
    if (pendingCount <= lowThreshold) {
      if (this.backpressurePaused) {
        this.backpressurePaused = false;
        logger.info(
          { pending: pendingCount, max: this.config.maxPendingOps },
          'Backpressure low water mark reached, resuming writes',
        );
        this.emitBackpressureEvent('backpressure:low', {
          pending: pendingCount,
          max: this.config.maxPendingOps,
        });
        this.emitBackpressureEvent('backpressure:resumed');

        this.letNextGo();
      }
    }
  }

  // ============================================
  // Event Methods
  // ============================================

  /**
   * Subscribe to backpressure events. The listener type narrows by event name:
   * threshold events ('backpressure:high'/'backpressure:low') carry
   * `{ pending, max }`, 'operation:dropped' carries the dropped-op descriptor,
   * and the paused/resumed transitions carry no payload.
   * @returns Unsubscribe function
   */
  public onBackpressure(
    event: 'backpressure:high' | 'backpressure:low',
    listener: (event: BackpressureThresholdEvent) => void,
  ): () => void;
  public onBackpressure(
    event: 'operation:dropped',
    listener: (event: OperationDroppedEvent) => void,
  ): () => void;
  public onBackpressure(
    event: 'backpressure:paused' | 'backpressure:resumed',
    listener: () => void,
  ): () => void;
  public onBackpressure(
    event:
      | 'backpressure:high'
      | 'backpressure:low'
      | 'backpressure:paused'
      | 'backpressure:resumed'
      | 'operation:dropped',
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- implementation signature must be broad enough to cover all narrowing overloads (required-param listeners are not assignable to an optional-union listener)
    listener: (event?: any) => void,
  ): () => void {
    if (!this.backpressureListeners.has(event)) {
      this.backpressureListeners.set(event, new Set());
    }
    this.backpressureListeners.get(event)!.add(listener);

    return () => {
      this.backpressureListeners.get(event)?.delete(listener);
    };
  }

  // ============================================
  // Private Methods
  // ============================================

  /**
   * Emit a backpressure event to all listeners.
   */
  private emitBackpressureEvent(
    event:
      | 'backpressure:high'
      | 'backpressure:low'
      | 'backpressure:paused'
      | 'backpressure:resumed'
      | 'operation:dropped',
    data?: BackpressureThresholdEvent | OperationDroppedEvent,
  ): void {
    const listeners = this.backpressureListeners.get(event);
    if (listeners) {
      for (const listener of listeners) {
        try {
          listener(data);
        } catch (err) {
          logger.error({ err, event }, 'Error in backpressure event listener');
        }
      }
    }
  }

  /**
   * Wait behind the writes that wait already (used by 'pause' strategy).
   */
  private async waitInLine(): Promise<() => void> {
    let go!: () => void;
    const mayGo = new Promise<void>((resolve) => (go = resolve));
    this.line.push(go);
    // Behind others, whoever leaves the line next decides whether it pauses.
    if (this.line.length === 1) this.pause();
    await mayGo;
    return () => {
      if (this.line[0] !== go) return;
      this.line.shift();
      this.letNextGo();
    };
  }

  /**
   * Lets the first write of the line go. One that finds the limit reached again
   * pauses the line until the next low mark.
   */
  private letNextGo(): void {
    if (this.line.length === 0) return;
    if (this.getPendingOpsCount() >= this.config.maxPendingOps) this.pause();
    else this.line[0]();
  }

  private pause(): void {
    this.backpressurePaused = true;
    logger.warn('Backpressure paused - waiting for capacity');
    this.emitBackpressureEvent('backpressure:paused');
  }

  /**
   * Drop the oldest pending operation (used by 'drop-oldest' strategy).
   * Modifies opLog via shared reference.
   */
  private dropOldestOp(): void {
    // Find oldest unsynced operation by array order (oldest first)
    const oldestIndex = this.opLog.findIndex((op) => !op.synced);

    if (oldestIndex !== -1) {
      const dropped = this.opLog[oldestIndex];
      this.opLog.splice(oldestIndex, 1);

      // Also delete from durable storage so the dropped op cannot resurrect on reload
      // (otherwise memory and disk diverge — the op is gone from this session's sync queue
      // but still present in IndexedDB).
      this.onOpDropped?.(dropped);

      logger.warn(
        { opId: dropped.id, mapName: dropped.mapName, key: dropped.key },
        'Dropped oldest pending operation due to backpressure',
      );

      this.emitBackpressureEvent('operation:dropped', {
        opId: dropped.id,
        mapName: dropped.mapName,
        opType: dropped.opType,
        key: dropped.key,
      });
    }
  }
}

export type { BackpressureControllerConfig } from './types';
