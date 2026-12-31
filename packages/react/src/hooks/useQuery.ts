import { useCallback, useMemo, useRef } from 'react';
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
/**
 * What one render shows of the query. In one object, so that all of it changes in one render, and
 * all of it is of the same client, map and filter.
 */
interface Shown<T> {
  data: QueryResultItem<T>[];
  loading: boolean;
  error: Error | null;
  changes: ChangeEvent<T>[];
  lastChange: ChangeEvent<T> | null;
  page: PaginationInfo;
  syncState: ReadonlyMap<string, RecordSyncState>;
}

/** Tells the options' callbacks of the changes. */
function tell<T>(options: UseQueryOptions<T>, changes: ChangeEvent<T>[]): void {
  for (const change of changes) {
    const { type, key, value, previousValue } = change;
    options.onChange?.(change);
    if (type === 'add' && value !== undefined) options.onAdd?.(key, value);
    if (type === 'update' && value !== undefined && previousValue !== undefined) {
      options.onUpdate?.(key, value, previousValue);
    }
    if (type === 'remove' && previousValue !== undefined) options.onRemove?.(key, previousValue);
  }
}

/**
 * Makes the handle of a query and the store that tells what to show of it. client.query() is a
 * pure constructor: the server is asked by handle.subscribe(), within the store's subscribe. A
 * throw of it is shown as `error`.
 *
 * @param options - the options of the latest render, read when a change comes
 */
function openQuery<T>(
  client: TopGunClient,
  mapName: string,
  query: QueryFilter,
  options: { current: UseQueryOptions<T> | undefined },
) {
  let shown: Shown<T> = {
    ...{ data: [], loading: true, error: null, changes: [], lastChange: null },
    ...{ page: { hasMore: false, cursorStatus: 'none' }, syncState: EMPTY_SYNC_STATE },
  };
  let handle: QueryHandle<T> | undefined;
  try {
    handle = client.query<T>(mapName, query);
  } catch (err) {
    shown.loading = false;
    shown.error = err instanceof Error ? err : new Error(String(err));
  }

  let settled = false;
  // The device was read, or the server's rows are there: before that an own write may stand alone.
  let localReadEnded = false;
  // Set while the hook shows this query.
  let notify: (() => void) | undefined;
  const show = (part: Partial<Shown<T>>) => {
    shown = { ...shown, ...part };
    notify?.();
  };

  const getShown = (): Shown<T> => {
    // The handle's own list, when it has one: a test's own handle may only tell its lists.
    const data = handle?.getSnapshot?.() ?? shown.data;
    // Until there is something to show, or nobody left who may still answer. Once ended it stays
    // so: a new connection asks again, but the user has seen the end.
    const loading =
      shown.loading &&
      !shown.error &&
      !settled &&
      !(localReadEnded && (data.length > 0 || !isAnswerDue(client)));
    if (data !== shown.data || loading !== shown.loading) shown = { ...shown, data, loading };
    return shown;
  };

  const subscribe = (onChange: () => void) => {
    if (!handle) return () => {};
    notify = onChange;
    // A test's own handle and client may lack all but the first two.
    const stops = [
      handle.subscribe((data, meta) => {
        settled ||= meta?.settled === true;
        localReadEnded = true;
        if (typeof handle.getSnapshot === 'function') notify?.();
        else show({ data });
      }),
      handle.onDelta((added) => {
        // The handle holds changes back too until then, and tells them before the list.
        localReadEnded = true;
        const changes = [...shown.changes, ...added].slice(-(options.current?.maxChanges ?? 1000));
        show({ changes, lastChange: added[added.length - 1] ?? shown.lastChange });
        if (options.current) tell(options.current, added);
      }),
      handle.onPaginationChange?.((page) => show({ page })),
      handle.onSyncStateChange?.((syncState) => show({ syncState })),
      handle.onError?.((error) => {
        if (error !== shown.error) show({ error });
      }),
      client.onConnectionStateChange?.(onChange),
    ];
    const end = () => {
      localReadEnded = true;
      notify?.();
    };
    // A read that failed gives no list.
    handle.whenLocalRead?.().then(end, end);
    return () => {
      notify = undefined;
      stops.forEach((stop) => stop?.());
    };
  };

  return {
    subscribe,
    getShown,
    clearChanges: () => show({ changes: [], lastChange: null }),
    // Not for a query the hook shows no more, whose client may be that of another user.
    loadMore: async () => {
      if (notify && shown.page.hasMore) await handle?.loadMore?.();
    },
  };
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
   * True while the device is being read, and then while the server's answer is on its way and
   * there is nothing to show. It ends with rows, the server's answer, an error, or when nobody is
   * left to ask, and does not come back until the query changes.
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

  // In a ref: the options are new in every render, and that must not make the query anew.
  const optionsRef = useRef(options);
  optionsRef.current = options;

  // Made in render and kept while the query stays the same, so the subscription is not torn down
  // on unrelated re-renders, and the first render shows what the handle already holds.
  const store = useMemo(
    () => openQuery<T>(client, mapName, query, optionsRef),
    // queryJson is the serialized form of `query`; depending on the `query`
    // object identity would re-create the handle every render.
    [client, mapName, queryJson],
  );
  const shown = useExternalStore(store.subscribe, store.getShown);

  const { hasMore } = shown.page;
  const loadMore = useCallback(() => store.loadMore(), [store, hasMore]);

  return useMemo(() => {
    const { page, ...rest } = shown;
    const { nextCursor, hasMore, cursorStatus } = page;
    const { clearChanges } = store;
    return { ...rest, nextCursor, hasMore, cursorStatus, clearChanges, loadMore };
  }, [shown, store, loadMore]);
}

// Re-export the type so consumers can `import type { RecordSyncState } from '@topgunbuild/react'`.
export type { RecordSyncState } from '@topgunbuild/client';
