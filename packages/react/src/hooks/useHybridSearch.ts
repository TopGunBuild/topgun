import { useState, useEffect, useMemo, useRef } from 'react';
import type { HybridSearchClientOptions, HybridSearchClientResult } from '@topgunbuild/client';
import { hybridKeyOf } from './internal/filterKey';
import { useClient } from './useClient';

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
  /** Ranked RRF-fused results, sorted by score descending. */
  results: HybridSearchClientResult[];
  /** True while a request is in-flight. */
  loading: boolean;
  /** Error from the most recent request, or null. */
  error: Error | null;
}

/**
 * React hook for one-shot tri-hybrid search (exact + fullText + semantic via RRF).
 *
 * Executes a HYBRID_SEARCH request whenever the relevant inputs change.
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
  const client = useClient();
  const [results, setResults] = useState<HybridSearchClientResult[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<Error | null>(null);

  // Track mount state to ignore stale responses after unmount
  const isMounted = useRef(true);
  useEffect(() => {
    isMounted.current = true;
    return () => {
      isMounted.current = false;
    };
  }, []);

  const { enabled, ...rest } = options ?? {};
  const optionsKey = hybridKeyOf(rest);
  const skip = !queryText || enabled === false;

  useEffect(() => {
    // Do nothing when queryText is absent/empty or execution is disabled
    if (skip) {
      setResults([]);
      setLoading(false);
      setError(null);
      return;
    }

    let cancelled = false;

    setLoading(true);
    setError(null);

    client
      .hybridSearch(mapName, queryText, Object.keys(rest).length > 0 ? rest : undefined)
      .then((res) => {
        if (!cancelled && isMounted.current) {
          setResults(res);
          setLoading(false);
        }
      })
      .catch((err: unknown) => {
        if (!cancelled && isMounted.current) {
          setResults([]);
          setError(err instanceof Error ? err : new Error(String(err)));
          setLoading(false);
        }
      });

    // Cancel flag prevents stale responses from updating state after the
    // dependency has changed or the component has unmounted.
    return () => {
      cancelled = true;
    };
    // The content of `rest`, whose identity is new in every render.
  }, [client, mapName, queryText, optionsKey, skip]);

  return useMemo(() => ({ results, loading, error }), [results, loading, error]);
}
