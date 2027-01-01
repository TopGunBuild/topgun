/**
 * topgun_search — full-text (BM25) search, through the client's hybridSearch.
 *
 * Each record shown is the one the server found and sent with the hit. The local replica of
 * this process is not read: it holds only what topgun_mutate wrote here.
 *
 * The tool takes no predicate, so "exact" has nothing to match, and it does not offer
 * "semantic". A request without "fullText" is refused with what to use instead.
 */

import type { MCPTool, MCPToolResult, ToolContext } from '../types';
import { SEARCH_METHODS_NOTE, SearchArgsSchema, toolSchemas, type SearchArgs } from '../schemas';

export const searchTool: MCPTool = {
  name: 'topgun_search',
  description:
    'Full-text (BM25) search of a TopGun map, ranked by relevance, with the score of each method. ' +
    'Each result holds its record. ' +
    SEARCH_METHODS_NOTE,
  inputSchema: toolSchemas.search as MCPTool['inputSchema'],
};

export async function handleSearch(rawArgs: unknown, ctx: ToolContext): Promise<MCPToolResult> {
  // Validate arguments with Zod
  const parseResult = SearchArgsSchema.safeParse(rawArgs);
  if (!parseResult.success) {
    const errors = parseResult.error.issues
      .map((e) => `${e.path.join('.')}: ${e.message}`)
      .join(', ');
    return {
      content: [{ type: 'text', text: `Invalid arguments: ${errors}` }],
      isError: true,
    };
  }

  const args: SearchArgs = parseResult.data;
  const { map, query, limit, minScore, methods } = args;

  // Validate map access
  if (ctx.config.allowedMaps && !ctx.config.allowedMaps.includes(map)) {
    return {
      content: [
        {
          type: 'text',
          text: `Error: Access to map '${map}' is not allowed. Available maps: ${ctx.config.allowedMaps.join(', ')}`,
        },
      ],
      isError: true,
    };
  }

  // Map the existing `limit` arg to hybridSearch's `k` so agents keep using the same param name.
  const effectiveLimit = Math.min(limit ?? ctx.config.defaultLimit, ctx.config.maxLimit);
  const requestedMethods = methods ?? ['fullText'];
  const effectiveMinScore = minScore ?? 0;

  const semanticRequested = requestedMethods.includes('semantic');
  const effectiveMethods = requestedMethods.filter((m) => m !== 'semantic');
  if (!effectiveMethods.includes('fullText')) {
    return {
      content: [
        {
          type: 'text',
          text: `Nothing to search with: ${SEARCH_METHODS_NOTE} For a text, retry with methods: ["fullText"].`,
        },
      ],
      isError: true,
    };
  }

  // When the agent asked for the semantic method, tell it that it was skipped so the
  // ranking is never silently narrower than requested.
  const semanticNote = semanticRequested
    ? `\n\n(Note: the "semantic" method was skipped — this tool does not offer it. ` +
      `This search used only ${effectiveMethods.map((m) => `"${m}"`).join(', ')}.)`
    : '';

  try {
    const results = await ctx.client.hybridSearch(map, query, {
      methods: effectiveMethods,
      k: effectiveLimit,
      minScore: effectiveMinScore,
    });

    if (results.length === 0) {
      return {
        content: [
          {
            type: 'text',
            text: `No results found in map '${map}' for query "${query}".${semanticNote}`,
          },
        ],
      };
    }

    const formatted = results
      .map((result, idx) => {
        // A key of an OR-Map holds several values and no record.
        const dataLine =
          result.value === undefined
            ? `Data: (the server sent no record with this hit)`
            : `Data: ${JSON.stringify(result.value, null, 2).split('\n').join('\n   ')}`;

        // Render per-method score breakdown so the calling agent can see which leg contributed.
        const methodScoreEntries = Object.entries(result.methodScores)
          .map(([method, score]) => `${method}: ${(score as number).toFixed(3)}`)
          .join(', ');
        const methodLine = methodScoreEntries
          ? `Method scores: ${methodScoreEntries}`
          : 'Method scores: (none)';

        return (
          `${idx + 1}. [Score: ${result.score.toFixed(4)}] [${result.key}]\n` +
          `   ${methodLine}\n` +
          `   ${dataLine}`
        );
      })
      .join('\n\n');

    return {
      content: [
        {
          type: 'text',
          text: `Found ${results.length} result(s) in map '${map}' for query "${query}":\n\n${formatted}${semanticNote}`,
        },
      ],
    };
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);

    // Full-text search index is absent for this map. The server surfaces this as
    // several low-level strings ("FTS not enabled", "index registry not found for
    // map", "no index"); map them all to one actionable message instead of leaking
    // the raw internal error to the agent.
    if (
      message.includes('not enabled') ||
      message.includes('FTS') ||
      /index registry not found/i.test(message) ||
      /no (search )?index/i.test(message)
    ) {
      return {
        content: [
          {
            type: 'text',
            text:
              `Full-text search is not available for map '${map}' (no search index yet). ` +
              `Use topgun_query instead for exact matching, or enable full-text search on the server.`,
          },
        ],
        isError: true,
      };
    }

    return {
      content: [
        {
          type: 'text',
          text: `Error searching map '${map}': ${message}`,
        },
      ],
      isError: true,
    };
  }
}
