import { logger } from './utils/logger';

/**
 * The listeners of a map, and when they are told of a change. Each time costs a copy of the
 * whole map, so a loop that changes many records tells them once, see `together`.
 *
 * @internal
 */
export class MapListeners<State> {
  private listeners: Array<(state: State) => void> = [];
  /** How many `together` calls run, one inside the other. */
  private running = 0;
  private isUntold = false;
  /** Counts the times the listeners were told. */
  private round = 0;

  constructor(private readonly copy: () => State) {}

  subscribe(listener: (state: State) => void): () => void {
    this.listeners = [...this.listeners, listener];
    return () => {
      this.listeners = this.listeners.filter((other) => other !== listener);
    };
  }

  /**
   * Tells every listener the state of the map, now or at the end of `together`. The first
   * error of a listener is thrown once all of them were told.
   */
  notify(): void {
    if (this.running > 0) {
      this.isUntold = true;
      return;
    }
    if (this.listeners.length === 0) return;
    const round = ++this.round;
    const state = this.copy();
    const errors: unknown[] = [];
    for (const listener of this.listeners) {
      try {
        listener(state);
      } catch (err) {
        errors.push(err);
      }
      // The listener changed the map: all were told of that, and this state is an older one.
      if (this.round !== round) break;
    }
    if (errors.length > 0) throw errors[0];
  }

  /** See `LWWMap.together`. */
  together<T>(change: () => T): T {
    this.running++;
    try {
      return change();
    } finally {
      if (--this.running === 0 && this.isUntold) {
        this.isUntold = false;
        try {
          this.notify();
        } catch (err) {
          logger.error({ err }, 'A listener of a map threw');
        }
      }
    }
  }
}
