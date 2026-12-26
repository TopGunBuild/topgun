import type {
  HybridSearchHandleResult,
  HybridSearchSubscribeOptions,
  TopGunClient,
} from '@topgunbuild/client';
import { hybridKeyOf } from './internal/filterKey';
import { useLiveSearch } from './internal/useLiveSearch';

const open = (
  client: TopGunClient,
  mapName: string,
  queryText: string,
  options: HybridSearchSubscribeOptions,
) => client.hybridSearchSubscribe(mapName, queryText, options);

/**
 * Options for the useHybridSearchSubscribe hook.
 * Extends HybridSearchSubscribeOptions with hook-level debounce and enabled controls.
 */
export interface UseHybridSearchSubscribeOptions extends HybridSearchSubscribeOptions {
  /**
   * Debounce delay in milliseconds for queryText changes.
   * Useful for search-as-you-type interfaces.
   * Debouncing is opt-in; by default there is no delay.
   */
  debounceMs?: number;
  /**
   * Skip subscription when false. Default: true.
   * Set to false to defer the query until the input is ready.
   */
  enabled?: boolean;
}

/**
 * Result type returned by the useHybridSearchSubscribe hook.
 */
export interface UseHybridSearchSubscribeResult<T> {
  /** Live results sorted by score descending. */
  results: HybridSearchHandleResult<T>[];
  /** True until the server has answered this query, while there is a connection to answer on. */
  loading: boolean;
  /** Why the server refused the search, or why it could not be started; null after an answer. */
  error: Error | null;
}

/**
 * React hook for live tri-hybrid search subscriptions with real-time delta updates.
 *
 * Sends HYBRID_SEARCH_SUB and receives live ENTER/UPDATE/LEAVE deltas via
 * HYBRID_SEARCH_UPDATE, mirroring useSearch but for the tri-hybrid search path.
 *
 * Returns empty results (without subscribing) when queryText is empty/whitespace-only
 * or enabled is false.
 *
 * Options are compared by content: a new array or object with the same values does not
 * subscribe again.
 *
 * @param mapName - Name of the map to search
 * @param queryText - Search query text
 * @param options - Subscription options (methods, k, queryVector, debounceMs, enabled, etc.)
 * @returns Object containing results, loading state, and error
 *
 * @example
 * ```tsx
 * function LiveSearchResults() {
 *   const [input, setInput] = useState('');
 *   const { results, loading, error } = useHybridSearchSubscribe<Article>(
 *     'articles',
 *     input,
 *     { methods: ['fullText', 'semantic'], k: 20, debounceMs: 300 }
 *   );
 *
 *   if (loading) return <Spinner />;
 *   if (error) return <ErrorMessage error={error} />;
 *
 *   return (
 *     <ul>
 *       {results.map(r => (
 *         <li key={r.key}>[{r.score.toFixed(3)}] {String((r.value as any)?.title)}</li>
 *       ))}
 *     </ul>
 *   );
 * }
 * ```
 */
export function useHybridSearchSubscribe<T = unknown>(
  mapName: string,
  queryText: string,
  options?: UseHybridSearchSubscribeOptions,
): UseHybridSearchSubscribeResult<T> {
  const { debounceMs, enabled, ...searchOptions } = options ?? {};
  return useLiveSearch(
    open,
    mapName,
    queryText,
    searchOptions,
    hybridKeyOf(searchOptions),
    debounceMs,
    enabled,
  ) as UseHybridSearchSubscribeResult<T>;
}
