import { logger } from './utils/logger';

/**
 * The listeners of a map, and when they are told of a change. Each time costs a copy of the
 * whole map, so many changes are told in one call: at the end of `hold`, or by `tell` after `silently`.
 *
 * @internal
 */
export class MapListeners<State> {
  private listeners: Array<(state: State) => void> = [];
  /** How many holds are open. */
  private holds = 0;
  private hasChangedInHold = false;
  private isSilent = false;
  /** Whether a silent change waits for the next call of the listeners. */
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
   * Tells every listener the state of the map, now or when the last hold ends. The first
   * error of a listener is thrown once all of them were told.
   */
  notify(): void {
    if (this.isSilent) {
      this.isUntold = true;
      return;
    }
    if (this.holds > 0) {
      this.hasChangedInHold = true;
      return;
    }
    this.isUntold = false;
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

  /** See `LWWMap.hold`. */
  hold(): () => void {
    this.holds++;
    return () => {
      if (--this.holds > 0 || !this.hasChangedInHold) return;
      this.hasChangedInHold = false;
      try {
        this.notify();
      } catch (err) {
        logger.error({ err }, 'A listener of a map threw');
      }
    };
  }

  /** See `LWWMap.silently`. */
  silently(change: () => void): void {
    this.isSilent = true;
    try {
      change();
    } finally {
      this.isSilent = false;
    }
  }

  /** See `LWWMap.tell`. */
  tell(): void {
    if (!this.isUntold) return;
    const release = this.hold();
    this.notify();
    release();
  }
}
