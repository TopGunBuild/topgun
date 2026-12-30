import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  QueryFilter,
  QueryResultItem,
  ChangeEvent,
  QueryHandle,
  CursorStatus,
  PaginationInfo,
} from '@topgunbuild/client';
import type { RecordSyncState, TopGunClient } from '@topgunbuild/client';
import { useClient } from './useClient';
import { filterKeyOf } from './internal/filterKey';
import { useExternalStore } from './internal/useExternalStore';
import { isAnswerDue } from './internal/useLiveSearch';

const EMPTY_SYNC_STATE: ReadonlyMap<string, RecordSyncState> = new Map();
const EMPTY_DATA: QueryResultItem<unknown>[] = [];

/** What one render shows of the query. In one object, so that all of it changes in one render. */
interface Shown<T> {
  data: QueryResultItem<T>[];
  loading: boolean;
  error: Error | null;
}

/**
 * Makes the handle of a query and the store that tells what to show of it. client.query() is a
 * pure constructor: the server is asked by handle.subscribe(), within the store's subscribe. A
 * throw of it is shown as `error`.
 */
function openQuery<T>(client: TopGunClient, mapName: string, query: QueryFilter) {
  let shown: Shown<T> = { data: EMPTY_DATA as QueryResultItem<T>[], loading: true, error: null };
  let handle: QueryHandle<T>;
  try {
    handle = client.query<T>(mapName, query);
  } catch (err) {
    const error = err instanceof Error ? err : new Error(String(err));
    shown = { ...shown, loading: false, error };
    return { handle: null, subscribe: () => () => {}, getShown: () => shown };
  }

  let { data, error } = shown;
  let settled = false;
  let localReadEnded = false;

  const getShown = (): Shown<T> => {
    // The handle's own list, when it has one: a test's own handle may only tell its lists.
    const rows = handle.getSnapshot?.() ?? data;
    // Until there is something to show, or nobody left who may still answer. Once ended it stays
    // so: a new connection asks again, but the user has seen the end.
    const loading =
      shown.loading &&
      rows.length === 0 &&
      !error &&
      !settled &&
      !(localReadEnded && !isAnswerDue(client));
    if (rows !== shown.data || loading !== shown.loading || error !== shown.error) {
      shown = { data: rows, loading, error };
    }
    return shown;
  };

  const subscribe = (onChange: () => void) => {
    const stops = [
      handle.subscribe((results, meta) => {
        data = results;
        settled ||= meta?.settled === true;
        // The first list comes after the read of the device, or is the server's.
        localReadEnded = true;
        onChange();
      }),
      handle.onError?.((queryError) => {
        error = queryError;
        onChange();
      }),
      client.onConnectionStateChange?.(onChange),
    ];
    const end = () => {
      localReadEnded = true;
      onChange();
    };
    // A read that failed gives no list.
    handle.whenLocalRead?.().then(end, end);
    return () => stops.forEach((stop) => stop?.());
  };

  return { handle, subscribe, getShown };
}

/**
 * Options for useQuery change callbacks.
 */
export interface UseQueryOptions<T> {
  /** Called for any change event */
  onChange?: (change: ChangeEvent<T>) => void;
  /** Called when an item is added */
  onAdd?: (key: string, value: T) => void;
  /** Called when an item is updated */
  onUpdate?: (key: string, value: T, previous: T) => void;
  /** Called when an item is removed */
  onRemove?: (key: string, previous: T) => void;
  /**
   * Maximum number of changes to accumulate before auto-rotating.
   * When exceeded, oldest changes are removed to prevent memory leaks.
   * Default: 1000
   */
  maxChanges?: number;
}

/**
 * Result type for useQuery hook with change tracking.
 */
export interface UseQueryResult<T> {
  /** Current data array */
  data: QueryResultItem<T>[];
  /**
   * True while an answer is on its way and there is nothing to show. It ends with rows, the
   * server's answer, an error, or when nobody is left to ask, and does not come back until the
   * query changes.
   */
  loading: boolean;
  /** Error if query failed */
  error: Error | null;
  /** Last change event */
  lastChange: ChangeEvent<T> | null;
  /** All changes since last clearChanges() call */
  changes: ChangeEvent<T>[];
  /** Clear accumulated changes */
  clearChanges: () => void;
  /** Cursor for fetching next page */
  nextCursor?: string;
  /** Whether more results are available */
  hasMore: boolean;
  /** Debug info: status of input cursor processing */
  cursorStatus: CursorStatus;
  /**
   * Per-record sync-state filtered to keys present in `data`.
   * Lookup with `syncState.get(item._key)` to render trust signals
   * (spinner / conflict badge / offline indicator). Map identity is
   * stable across renders unless at least one relevant key changes state.
   */
  syncState: ReadonlyMap<string, RecordSyncState>;
  /** Load the next page of results. No-op when hasMore is false or no query is active. */
  loadMore: () => Promise<void>;
}

/**
 * React hook for querying data with real-time updates and change tracking.
 *
 * @example Basic usage with change tracking
 * ```tsx
 * function TodoList() {
 *   const { data, lastChange } = useQuery<Todo>('todos');
 *
 *   useEffect(() => {
 *     if (lastChange?.type === 'add') {
 *       toast.success(`New todo: ${lastChange.value.title}`);
 *     }
 *   }, [lastChange]);
 *
 *   return <ul>{data.map(todo => <TodoItem key={todo._key} {...todo} />)}</ul>;
 * }
 * ```
 *
 * @example With callback-based notifications
 * ```tsx
 * function NotifyingTodoList() {
 *   const { data } = useQuery<Todo>('todos', undefined, {
 *     onAdd: (key, todo) => showNotification(`New: ${todo.title}`),
 *     onRemove: (key, todo) => showNotification(`Removed: ${todo.title}`)
 *   });
 *
 *   return <ul>{data.map(todo => <TodoItem key={todo._key} {...todo} />)}</ul>;
 * }
 * ```
 *
 * @example With framer-motion animations
 * ```tsx
 * import { AnimatePresence, motion } from 'framer-motion';
 *
 * function AnimatedTodoList() {
 *   const { data } = useQuery<Todo>('todos');
 *
 *   return (
 *     <AnimatePresence>
 *       {data.map(todo => (
 *         <motion.li
 *           key={todo._key}
 *           initial={{ opacity: 0, x: -20 }}
 *           animate={{ opacity: 1, x: 0 }}
 *           exit={{ opacity: 0, x: 20 }}
 *         >
 *           {todo.title}
 *         </motion.li>
 *       ))}
 *     </AnimatePresence>
 *   );
 * }
 * ```
 */
// eslint-disable-next-line @typescript-eslint/no-explicit-any -- T defaults to any so callers without a schema type receive untyped records; narrowed via generic at call site
export function useQuery<T = any>(
  mapName: string,
  query: QueryFilter = {},
  options?: UseQueryOptions<T>,
): UseQueryResult<T> {
  const client = useClient();

  // We serialize the query to use it as a stable dependency.
  const queryJson = filterKeyOf(query);

  // Made in render and kept while the query stays the same, so the subscription is not torn down
  // on unrelated re-renders, and the first render shows what the handle already holds.
  const store = useMemo(
    () => openQuery<T>(client, mapName, query),
    // queryJson is the serialized form of `query`; depending on the `query`
    // object identity would re-create the handle every render.
    [client, mapName, queryJson],
  );
  const { handle } = store;
  const { data, loading, error } = useExternalStore(store.subscribe, store.getShown);

  // ---- change accumulation (genuine reducer over a push stream) -----------
  const [changes, setChanges] = useState<ChangeEvent<T>[]>([]);
  const [lastChange, setLastChange] = useState<ChangeEvent<T> | null>(null);

  // ---- pagination ----------------------------------------------------------
  const [paginationInfo, setPaginationInfo] = useState<PaginationInfo>({
    hasMore: false,
    cursorStatus: 'none',
  });

  // ---- per-record sync state ----------------------------------------------
  const [syncState, setSyncState] =
    useState<ReadonlyMap<string, RecordSyncState>>(EMPTY_SYNC_STATE);

  const clearChanges = useCallback(() => {
    setChanges([]);
    setLastChange(null);
  }, []);

  // Stable loadMore that always routes to the current handle.
  const loadMore = useCallback((): Promise<void> => {
    if (!handle || !paginationInfo.hasMore || typeof handle.loadMore !== 'function') {
      return Promise.resolve();
    }
    return handle.loadMore();
  }, [handle, paginationInfo.hasMore]);

  // Keep latest options in a ref so the side-effect wiring does not re-run when
  // only callback identities change.
  const optionsRef = useRef(options);
  optionsRef.current = options;

  // Side-effecting extras: change accumulation, pagination, options callbacks,
  // and per-record sync state. These are genuine side effects (accumulation /
  // external callbacks) so they remain effect-based; useExternalStore handles
  // unmount safety, so there is no isMounted ref. Re-runs only on handle change.
  useEffect(() => {
    // Reset accumulation when the query (handle) changes.
    setChanges([]);
    setLastChange(null);

    if (!handle) return;

    const noop = () => {};
    const unsubscribeChanges = handle.onDelta((newChanges) => {
      const maxChanges = optionsRef.current?.maxChanges ?? 1000;

      setChanges((prev) => {
        const combined = [...prev, ...newChanges];
        if (combined.length > maxChanges) {
          return combined.slice(-maxChanges);
        }
        return combined;
      });

      if (newChanges.length > 0) {
        setLastChange(newChanges[newChanges.length - 1]);
      }

      const opts = optionsRef.current;
      if (opts) {
        for (const change of newChanges) {
          opts.onChange?.(change);

          switch (change.type) {
            case 'add':
              if (change.value !== undefined) {
                opts.onAdd?.(change.key, change.value);
              }
              break;
            case 'update':
              if (change.value !== undefined && change.previousValue !== undefined) {
                opts.onUpdate?.(change.key, change.value, change.previousValue);
              }
              break;
            case 'remove':
              if (change.previousValue !== undefined) {
                opts.onRemove?.(change.key, change.previousValue);
              }
              break;
          }
        }
      }
    });

    // onPaginationChange / onSyncStateChange always exist on the real
    // QueryHandle; guard for partial test handles that omit them.
    const unsubscribePagination =
      typeof handle.onPaginationChange === 'function'
        ? handle.onPaginationChange((info) => {
            setPaginationInfo(info);
          })
        : noop;

    const unsubscribeSyncState =
      typeof handle.onSyncStateChange === 'function'
        ? handle.onSyncStateChange((snapshot) => {
            setSyncState(snapshot);
          })
        : noop;

    return () => {
      unsubscribeChanges();
      unsubscribePagination();
      unsubscribeSyncState();
    };
  }, [store]);

  return useMemo(
    () => ({
      data,
      loading,
      error,
      lastChange,
      changes,
      clearChanges,
      nextCursor: paginationInfo.nextCursor,
      hasMore: paginationInfo.hasMore,
      cursorStatus: paginationInfo.cursorStatus,
      syncState,
      loadMore,
    }),
    [data, loading, error, lastChange, changes, clearChanges, paginationInfo, syncState, loadMore],
  );
}

// Re-export the type so consumers can `import type { RecordSyncState } from '@topgunbuild/react'`.
export type { RecordSyncState } from '@topgunbuild/client';
