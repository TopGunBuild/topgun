import type { VectorSearchClientOptions, VectorSearchClientResult } from '@topgunbuild/client';
import { hybridKeyOf } from './internal/filterKey';
import { useOneShotSearch } from './internal/useOneShotSearch';

/**
 * Options for the useVectorSearch hook.
 * Extends VectorSearchClientOptions with a hook-level enabled flag.
 */
export interface UseVectorSearchOptions extends VectorSearchClientOptions {
  /**
   * Skip execution when false. Default: true.
   * Set to false to defer the query until a vector is ready.
   */
  enabled?: boolean;
}

/**
 * Result type returned by the useVectorSearch hook.
 */
export interface UseVectorSearchResult {
  /**
   * Ranked nearest-neighbour results, sorted by score descending. While another search of the same
   * map is loading, those of the one before.
   */
  results: VectorSearchClientResult[];
  /** True until the search of this render is answered. */
  loading: boolean;
  /** Why the search of this render failed, or null. */
  error: Error | null;
}

/**
 * React hook for one-shot ANN vector search.
 *
 * Executes a VECTOR_SEARCH request whenever the query vector content changes, and again on every new
 * connection: after a login the answer is that of the new user.
 * Uses an element-wise string key to avoid re-firing when a new Float32Array
 * reference is passed with identical values.
 *
 * Returns empty results (without making a request) when query is null or
 * enabled is false.
 *
 * @param mapName - Name of the map / HNSW index to search
 * @param query - Query vector as Float32Array, number[], or null
 * @param options - Search options (k, efSearch, minScore, enabled, etc.)
 * @returns Object containing results, loading state, and error
 *
 * @example Basic usage
 * ```tsx
 * function SimilarItems({ embedding }: { embedding: Float32Array }) {
 *   const { results, loading, error } = useVectorSearch('items', embedding, { k: 5 });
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
 * @example Skip execution until embedding is ready
 * ```tsx
 * function SearchPanel() {
 *   const [embedding, setEmbedding] = useState<Float32Array | null>(null);
 *   const { results, loading } = useVectorSearch('docs', embedding, {
 *     k: 10,
 *     enabled: embedding !== null,
 *   });
 *   // ...
 * }
 * ```
 */
export function useVectorSearch(
  mapName: string,
  query: Float32Array | number[] | null,
  options?: UseVectorSearchOptions,
): UseVectorSearchResult {
  const { enabled, ...rest } = options ?? {};
  const skip = !query || enabled === false;
  return useOneShotSearch(
    mapName,
    skip,
    hybridKeyOf({ ...rest, queryVector: query ?? undefined }),
    (client) =>
      client.vectorSearch(mapName, query!, Object.keys(rest).length > 0 ? rest : undefined),
  );
}
