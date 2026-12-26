import type { SearchResult, TopGunClient } from '@topgunbuild/client';
import type { SearchOptions } from '@topgunbuild/core';
import { filterKeyOf } from './internal/filterKey';
import { useLiveSearch } from './internal/useLiveSearch';

const open = (client: TopGunClient, mapName: string, query: string, options: SearchOptions) =>
  client.searchSubscribe(mapName, query, options);

/**
 * Extended search options for useSearch hook.
 */
export interface UseSearchOptions extends SearchOptions {
  /**
   * Debounce delay in milliseconds.
   * If specified, query changes will be debounced before sending to the server.
   * Useful for search-as-you-type interfaces.
   */
  debounceMs?: number;
}

/**
 * Result type for the useSearch hook.
 */
export interface UseSearchResult<T> {
  /** Current search results sorted by relevance */
  results: SearchResult<T>[];
  /** True until the server has answered this query, while there is a connection to answer on */
  loading: boolean;
  /** Why the server refused the search, or why it could not be started; null after an answer */
  error: Error | null;
}

/**
 * React hook for live full-text search with real-time updates.
 *
 * Creates a search subscription that receives delta updates when documents
 * matching the query are added, updated, or removed. Results are automatically
 * sorted by BM25 relevance score.
 *
 * @param mapName - Name of the map to search
 * @param query - Search query text
 * @param options - Search options (limit, minScore, debounceMs); an object in them may be written in the call
 * @returns Object containing results, loading state, and error
 *
 * @example Basic usage
 * ```tsx
 * function SearchResults() {
 *   const [searchTerm, setSearchTerm] = useState('');
 *   const { results, loading } = useSearch<Article>('articles', searchTerm, {
 *     limit: 20
 *   });
 *
 *   if (loading) return <Spinner />;
 *
 *   return (
 *     <ul>
 *       {results.map(r => (
 *         <li key={r.key}>
 *           [{r.score.toFixed(2)}] {r.value.title}
 *         </li>
 *       ))}
 *     </ul>
 *   );
 * }
 * ```
 *
 * @example With debounce for search-as-you-type
 * ```tsx
 * function SearchInput() {
 *   const [input, setInput] = useState('');
 *   const { results, loading, error } = useSearch<Product>('products', input, {
 *     debounceMs: 300,
 *     limit: 10
 *   });
 *
 *   return (
 *     <div>
 *       <input
 *         value={input}
 *         onChange={(e) => setInput(e.target.value)}
 *         placeholder="Search products..."
 *       />
 *       {loading && <span>Searching...</span>}
 *       {error && <span className="error">{error.message}</span>}
 *       <ul>
 *         {results.map(r => (
 *           <li key={r.key}>{r.value.name}</li>
 *         ))}
 *       </ul>
 *     </div>
 *   );
 * }
 * ```
 */
export function useSearch<T = unknown>(
  mapName: string,
  query: string,
  options?: UseSearchOptions,
): UseSearchResult<T> {
  const { debounceMs, ...searchOptions } = options ?? {};
  return useLiveSearch(
    open,
    mapName,
    query,
    searchOptions,
    filterKeyOf(searchOptions),
    debounceMs,
  ) as UseSearchResult<T>;
}
