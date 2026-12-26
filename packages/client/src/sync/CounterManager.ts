/**
 * CounterManager - Handles PN counter operations for SyncEngine (TG-CNT-001)
 *
 * Responsibilities:
 * - Keeping the open counters across connections
 * - Asking the server for their state, which also subscribes to updates
 * - Sending the counts the server lacks
 */

import { PNCounterImpl } from '@topgunbuild/core';
import type {
  CounterRequest,
  CounterSync,
  PNCounterState,
  PNCounterStateObject,
} from '@topgunbuild/core';
import { logger } from '../utils/logger';
import type { CounterListener, CounterManagerConfig, ICounterManager } from './types';

/**
 * CounterManager implements ICounterManager.
 */
export class CounterManager implements ICounterManager {
  /** The listeners of the open counters, by name. They outlive a connection. */
  private readonly listeners = new Map<string, Set<CounterListener>>();

  constructor(private readonly config: CounterManagerConfig) {}

  /**
   * Subscribe to counter states from the server.
   * @param name Counter name
   * @param listener Merges the state; what it returns is sent if the state was an answer
   * @returns Unsubscribe function
   */
  public onCounterUpdate(name: string, listener: CounterListener): () => void {
    const listeners = this.listeners.get(name) ?? new Set();
    this.listeners.set(name, listeners.add(listener));

    return () => {
      listeners.delete(listener);
      if (listeners.size === 0 && this.listeners.get(name) === listeners) {
        this.listeners.delete(name);
      }
    };
  }

  /**
   * Ask the server for the state of a counter. Without an authenticated connection
   * nothing is sent: the next one asks for every open counter.
   */
  public requestCounter(name: string): void {
    if (!this.config.isAuthenticated()) return;
    this.config.sendMessage({
      type: 'COUNTER_REQUEST',
      payload: { name },
    } satisfies CounterRequest);
  }

  /**
   * Ask for every open counter. Called on each new authenticated connection: the
   * server's subscriptions ended with the one before, and its answers show what it lacks.
   */
  public requestAll(): void {
    for (const name of this.listeners.keys()) {
      try {
        this.requestCounter(name);
      } catch (err) {
        logger.error({ err, counterName: name }, 'Requesting a counter failed');
      }
    }
  }

  /**
   * Send counts to the server, which keeps the highest per writer. A part of the
   * state is enough.
   */
  public syncCounter(name: string, state: PNCounterState): void {
    if (!this.config.isAuthenticated()) return;
    this.config.sendMessage({
      type: 'COUNTER_SYNC',
      payload: { name, state: PNCounterImpl.stateToObject(state) },
    } satisfies CounterSync);
  }

  /**
   * Handle a state from the server: a COUNTER_RESPONSE (`isAnswer`) or a COUNTER_UPDATE.
   * Only an answer is met with what the server lacks. On an update two clients could
   * go on answering each other.
   */
  public handleCounterUpdate(name: string, stateObj: PNCounterStateObject, isAnswer = false): void {
    const state = PNCounterImpl.objectToState(stateObj);
    for (const listener of this.listeners.get(name) ?? []) {
      try {
        const missing = listener(state);
        if (isAnswer && missing) this.syncCounter(name, missing);
      } catch (err) {
        logger.error({ err, counterName: name }, 'Counter update listener error');
      }
    }
  }
}
