import * as React from 'react';
import { useCallback, useEffect, useRef, useState } from 'react';

/**
 * `useSyncExternalStore` accessor that degrades gracefully on React < 18.
 *
 * React 18 added `useSyncExternalStore` as a named export. The package's
 * peer range is `react >= 16.8`, so we cannot assume the export exists.
 * When it does, we use it directly — it returns the cached snapshot
 * synchronously during render (no first-paint loading flash), re-checks
 * the snapshot immediately after subscribing (closing the
 * subscribe-in-passive-effect gap), and is tear-free under concurrent
 * rendering. When it does not (React 16.8 / 17, which have no concurrent
 * rendering), we fall back to a shim over `useState` + `useEffect` that keeps
 * the first two of these.
 */

type Subscribe = (onStoreChange: () => void) => () => void;

// React 18 exposes useSyncExternalStore as a named export; older versions do not.
const nativeUSES = (
  React as {
    useSyncExternalStore?: <T>(s: Subscribe, g: () => T, getServerSnapshot: () => T) => T;
  }
).useSyncExternalStore;

function fallbackUseSyncExternalStore<T>(subscribe: Subscribe, getSnapshot: () => T): T {
  // Read in every render: a value kept from the render before may be of another store, and
  // so of another user.
  const value = getSnapshot();
  const rendered = useRef({ value, getSnapshot });
  rendered.current = { value, getSnapshot };
  const [, renderAgain] = useState({});

  useEffect(() => {
    let mounted = true;
    const checkForUpdates = () => {
      if (!mounted) return;
      // Against what is on the page: a render for another reason may have read a newer value.
      const { value, getSnapshot } = rendered.current;
      if (!Object.is(value, getSnapshot())) renderAgain({});
    };
    const unsubscribe = subscribe(checkForUpdates);
    // The store may have changed between the render and the subscription.
    checkForUpdates();
    return () => {
      mounted = false;
      unsubscribe();
    };
  }, [subscribe]);

  return value;
}

/**
 * Subscribe to an external store and read a synchronous, referentially-stable
 * snapshot. `subscribe` MUST be a stable function (memoize with `useCallback`
 * keyed by the store identity) and `getSnapshot` MUST return a cached value
 * that only changes identity when the store actually changes — otherwise React
 * re-subscribes / re-renders on every pass.
 *
 * `getServerSnapshot` is for rendering on a server, where React throws without it, and for the render
 * that takes the page over in the browser. The two must agree, or React drops the served page. So a
 * store that may hold data on one side only passes what it says when it is empty; the browser's data
 * comes with the render after. The default is for a store that is new, and so empty, on both sides.
 */
export function useExternalStore<T>(
  subscribe: Subscribe,
  getSnapshot: () => T,
  getServerSnapshot = getSnapshot,
): T {
  const impl = nativeUSES ?? fallbackUseSyncExternalStore;
  return impl(subscribe, getSnapshot, getServerSnapshot);
}

/**
 * A hook-local external store for hooks whose value is produced imperatively
 * (e.g. handle lifecycle managed across effects, debounce timers) rather than
 * read directly from a long-lived client store. The hook keeps the current
 * snapshot in `ref.current` and calls `notify()` after mutating it; React reads
 * the snapshot through `useSyncExternalStore`, giving tearing-safety and unmount
 * safety without an `isMounted` ref.
 *
 * Returns `[value, notify]` where `value` is the React-tracked snapshot and
 * `notify` schedules a re-render after the caller mutates `ref.current`.
 * `getSnapshot` MUST return a referentially-stable value between notifies.
 */
export function useLocalStore<T>(
  getSnapshot: () => T,
  getServerSnapshot = getSnapshot,
): [T, () => void] {
  const listenersRef = useRef(new Set<() => void>());

  const subscribe = useCallback<Subscribe>((onStoreChange) => {
    const listeners = listenersRef.current;
    listeners.add(onStoreChange);
    return () => {
      listeners.delete(onStoreChange);
    };
  }, []);

  const notify = useCallback(() => {
    for (const l of listenersRef.current) l();
  }, []);

  const value = useExternalStore(subscribe, getSnapshot, getServerSnapshot);
  return [value, notify];
}

/** What `useMapVersion` needs of an `LWWMap` or `ORMap`. */
interface LiveMap {
  subscribe(callback: () => void): () => void;
  getMerkleTree(): { getRootHash(): number };
}

/**
 * Render again on every change of `map`, for a hook that returns the live map itself.
 *
 * The count of notifications starts with the subscription, which an effect makes after the
 * render. What changed in between, such as by a child that writes in its first effect, shows in
 * the root hash: the map keeps it up to date, so reading it costs nothing, and a map that did not
 * change is not rendered again.
 */
export function useMapVersion(map: LiveMap): void {
  const notifications = useRef(0);

  const subscribe = useCallback<Subscribe>(
    (onStoreChange) =>
      map.subscribe(() => {
        // Before React is told: it reads the snapshot at once.
        notifications.current += 1;
        onStoreChange();
      }),
    [map],
  );

  // A test's own map may have no tree, or a mock that returns none. It is then heard from the
  // subscription on.
  const getSnapshot = () => `${notifications.current} ${map.getMerkleTree?.()?.getRootHash?.()}`;

  useExternalStore(subscribe, getSnapshot);
}
