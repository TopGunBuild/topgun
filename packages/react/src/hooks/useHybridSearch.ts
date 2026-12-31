import type { HybridSearchClientOptions, HybridSearchClientResult } from '@topgunbuild/client';
import { hybridKeyOf } from './internal/filterKey';
import { useOneShotSearch } from './internal/useOneShotSearch';

/**
 * Options for the useHybridSearch hook.
 * Extends HybridSearchClientOptions with a hook-level enabled flag.
 */
export interface UseHybridSearchOptions extends HybridSearchClientOptions {
  /**
   * Skip execution when false. Default: true.
   * Set to false to defer the query until the input is ready.
   */
  enabled?: boolean;
}

/**
 * Result type returned by the useHybridSearch hook.
 */
export interface UseHybridSearchResult {
  /**
   * Ranked RRF-fused results, sorted by score descending. While another search of the same map is
   * loading, those of the one before.
   */
  results: HybridSearchClientResult[];
  /** True until the search of this render is answered. */
  loading: boolean;
  /** Why the search of this render failed, or null. */
  error: Error | null;
}

/**
 * React hook for one-shot tri-hybrid search (exact + fullText + semantic via RRF).
 *
 * Executes a HYBRID_SEARCH request whenever the relevant inputs change, and again on every new
 * connection: after a login the answer is that of the new user.
 * Options are compared by content: a new array or object with the same values does not
 * search again.
 *
 * Returns empty results (without making a request) when queryText is null,
 * queryText is '', or enabled is false.
 *
 * @param mapName - Name of the map to search
 * @param queryText - Search query text, or null to skip execution
 * @param options - Search options (methods, k, queryVector, minScore, enabled, etc.)
 * @returns Object containing results, loading state, and error
 *
 * @example Basic fullText search
 * ```tsx
 * function DocSearch({ query }: { query: string }) {
 *   const { results, loading, error } = useHybridSearch('docs', query, {
 *     methods: ['fullText'],
 *     k: 10,
 *   });
 *
 *   if (loading) return <Spinner />;
 *   if (error) return <ErrorMessage error={error} />;
 *
 *   return (
 *     <ul>
 *       {results.map(r => (
 *         <li key={r.key}>[{r.score.toFixed(3)}] {String(r.value)}</li>
 *       ))}
 *     </ul>
 *   );
 * }
 * ```
 *
 * @example Semantic + fullText fusion with embedding
 * ```tsx
 * function SemanticSearch({ embedding }: { embedding: Float32Array | null }) {
 *   const { results, loading } = useHybridSearch('docs', 'machine learning', {
 *     methods: ['fullText', 'semantic'],
 *     queryVector: embedding ?? undefined,
 *     enabled: embedding !== null,
 *   });
 *   // ...
 * }
 * ```
 */
export function useHybridSearch(
  mapName: string,
  queryText: string | null,
  options?: UseHybridSearchOptions,
): UseHybridSearchResult {
  const { enabled, ...rest } = options ?? {};
  return useOneShotSearch(
    mapName,
    !queryText || enabled === false,
    `${queryText}\0${hybridKeyOf(rest)}`,
    (client) =>
      client.hybridSearch(mapName, queryText!, Object.keys(rest).length > 0 ? rest : undefined),
  );
}
