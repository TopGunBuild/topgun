import { useCallback, useEffect, useRef } from 'react';
import { useClient } from './useClient';
import { useLocalStore } from './internal/useExternalStore';
import type { WriteRejection } from '@topgunbuild/core';

const EMPTY_REJECTIONS: WriteRejection[] = [];

// Placeholder for the pending-queue handle while no effect instance is subscribed.
const NOOP = () => {};

/**
 * Options for useWriteRejections hook.
 */
export interface UseWriteRejectionsOptions {
  /** Only report refusals for this map (optional). */
  mapName?: string;

  /** Maximum number of refusals to keep in history. Defaults to 100. */
  maxHistory?: number;
}

/**
 * Result type for useWriteRejections hook.
 */
export interface UseWriteRejectionsResult {
  /** Recent refusals, oldest first, at most `maxHistory` of them. */
  rejections: WriteRejection[];

  /** The most recent refusal, or `null` when there is none. */
  lastRejection: WriteRejection | null;

  /** Forget every refusal collected so far. */
  clear: () => void;
}

/**
 * React hook for writes the server **permanently refused** — a permission
 * denial, a schema violation, an oversized value (above about 2 MB the client
 * refuses it itself, before it is sent).
 *
 * A refused write is not rolled back: the map keeps the value you wrote, unless,
 * while the write was pending, the server sent another value of the key or
 * accepted an earlier write of yours to it; the map may then go back to that
 * value. This hook is how the UI learns the write will not be accepted. Retrying
 * cannot help, so the useful responses are to tell the user, or to write a
 * different value.
 *
 * **These events are session-scoped and do NOT survive a page reload.** After a
 * reload the list starts empty and the refused record reads as `'synced'` again,
 * so a `'synced'` state does not by itself guarantee the server accepted the
 * write. The durable refused-writes store that would close this gap is tracked
 * as TODO-667.
 *
 * `useSyncState` shows the same records as `'conflicted'` without any further
 * integration, unless the key has a later write.
 *
 * Bounded on purpose: history is capped at `maxHistory` and refusals are
 * deduplicated by event id, so a reconnect that refuses a whole offline queue
 * costs one re-render per batch and O(maxHistory) memory, not one per refusal.
 *
 * @param options Optional filtering and configuration
 * @returns Refusal list and utilities
 *
 * @example Tell the user a write was refused
 * ```tsx
 * function TodoList() {
 *   const { lastRejection, clear } = useWriteRejections({ mapName: 'todos' });
 *
 *   useEffect(() => {
 *     if (!lastRejection) return;
 *     toast.error(
 *       lastRejection.cause === 'forbidden'
 *         ? `You cannot edit ${lastRejection.key}`
 *         : lastRejection.reason,
 *     );
 *     clear();
 *   }, [lastRejection, clear]);
 *
 *   return <ul>...</ul>;
 * }
 * ```
 *
 * @example Review everything refused while offline
 * ```tsx
 * function RefusedWrites() {
 *   const { rejections } = useWriteRejections({ maxHistory: 50 });
 *
 *   return (
 *     <ul>
 *       {rejections.map((r) => (
 *         <li key={r.id}>
 *           {r.mapName}/{r.key}: {r.reason} ({r.cause})
 *         </li>
 *       ))}
 *     </ul>
 *   );
 * }
 * ```
 */
export function useWriteRejections(
  options: UseWriteRejectionsOptions = {},
): UseWriteRejectionsResult {
  const client = useClient();
  const { mapName, maxHistory = 100 } = options;

  // History accumulates in a ref read through useSyncExternalStore (tearing-/
  // unmount-safe). The ref holds a referentially-stable array between notifies.
  const rejectionsRef = useRef<WriteRejection[]>(EMPTY_REJECTIONS);
  const getRejectionsSnapshot = useCallback(() => rejectionsRef.current, []);
  const [rejections, notifyRejections] = useLocalStore(getRejectionsSnapshot);

  // Ids already taken. Rebuilt from the retained history on every drain, so it
  // is bounded by `maxHistory` rather than by the number of refusals seen:
  // dedup protects the window the hook can still show, which is the window a
  // double toast could be raised from.
  const seenIdsRef = useRef<Set<string>>(new Set());

  // Discards the queue of the effect instance that is currently subscribed.
  // The queue itself is per-instance (see below), so `clear()` reaches it
  // through this handle rather than by sharing the array.
  const discardPendingRef = useRef<() => void>(NOOP);

  useEffect(() => {
    // Refusals that have arrived but not yet been published to React. A
    // reconnect that refuses a whole offline queue delivers thousands of events
    // in one turn; draining them on a microtask turns that into ONE notify.
    //
    // The queue and its dedup set are locals of THIS effect instance, not refs.
    // A drain scheduled by a previous subscription runs after the dependency
    // change that replaced it, and a shared queue would let that stale drain
    // take the batch the new subscription had queued and discard it as
    // inactive. Owning the queue means a stale drain can only ever see its own,
    // already-emptied, one.
    let pending: WriteRejection[] = [];
    let queuedIds = new Set<string>();
    let drainScheduled = false;

    const publish = (batch: WriteRejection[]) => {
      const merged = [...rejectionsRef.current, ...batch];
      const next = merged.length > maxHistory ? merged.slice(-maxHistory) : merged;
      rejectionsRef.current = next;
      seenIdsRef.current = new Set(next.map((r) => r.id));
      notifyRejections();
    };

    const takeQueue = (): WriteRejection[] => {
      const batch = pending;
      pending = [];
      queuedIds = new Set();
      return batch;
    };

    const drain = () => {
      drainScheduled = false;
      const batch = takeQueue();
      if (batch.length === 0) return;
      publish(batch);
    };

    const unsubscribe = client.onWriteRejected((rejection) => {
      if (mapName && rejection.mapName !== mapName) return;
      // Same refusal delivered twice must not toast twice. Dedup at enqueue
      // against the published window AND this instance's own queue; an id is
      // promoted into `seenIdsRef` only by `publish`, so an event that never
      // reaches React cannot poison dedup for the one that replaces it.
      if (seenIdsRef.current.has(rejection.id) || queuedIds.has(rejection.id)) return;
      queuedIds.add(rejection.id);
      pending.push(rejection);
      if (drainScheduled) return;
      drainScheduled = true;
      queueMicrotask(drain);
    });

    discardPendingRef.current = () => {
      takeQueue();
    };

    return () => {
      // Publish whatever is still queued. This is a backstop, not the mechanism
      // that closes the resubscription window: an event only ever enters
      // `pending` alongside a scheduled `queueMicrotask(drain)`, and that drain
      // publishes through `rejectionsRef`/`notifyRejections`, which outlive this
      // effect instance -- so a queued refusal still reaches React without this
      // flush. What actually closes the window is the queue being per-instance
      // (see above), so a stale drain can only ever empty its own. Flushing here
      // just publishes in this tick rather than one microtask later; the store is
      // `useSyncExternalStore`-backed, so notifying from a cleanup is legal.
      //
      // No "inactive" flag guards the drain: the emitter iterates its live
      // listener set, so an unsubscribed listener is never visited again, and a
      // queue nobody else can reach needs no second check.
      const batch = takeQueue();
      if (batch.length > 0) publish(batch);
      discardPendingRef.current = NOOP;
      unsubscribe();
    };
  }, [client, mapName, maxHistory, notifyRejections]);

  const clear = useCallback(() => {
    rejectionsRef.current = EMPTY_REJECTIONS;
    seenIdsRef.current = new Set();
    discardPendingRef.current();
    notifyRejections();
  }, [notifyRejections]);

  return {
    rejections,
    // Derived, not a second piece of state: the newest entry of a list that
    // only changes identity on a drain. One store notify, one render.
    lastRejection: rejections.length > 0 ? rejections[rejections.length - 1] : null,
    clear,
  };
}
