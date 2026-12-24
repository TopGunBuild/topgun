import { ownField, sameContent } from './deepEqual';
import { compareCodePoints } from './ORMapMerkle';

export type PredicateOp =
  | 'eq'
  | 'neq'
  | 'gt'
  | 'gte'
  | 'lt'
  | 'lte'
  | 'like'
  | 'regex'
  | 'in'
  | 'between'
  | 'isNull'
  | 'isNotNull'
  | 'containsAll'
  | 'containsAny'
  | 'startsWith'
  | 'endsWith'
  | 'and'
  | 'or'
  | 'not'
  // Full-Text Search predicates
  | 'match'
  | 'matchPhrase'
  | 'matchPrefix';

/**
 * Options for full-text search match predicate.
 */
export interface MatchOptions {
  /** Minimum BM25 score threshold */
  minScore?: number;
  /** Boost factor for this field */
  boost?: number;
  /** Operator for multi-term queries: 'and' requires all terms, 'or' requires any */
  operator?: 'and' | 'or';
  /** Fuzziness level for typo tolerance (0 = exact, 1 = 1 edit, 2 = 2 edits) */
  fuzziness?: number;
}

export interface PredicateNode {
  op: PredicateOp;
  attribute?: string;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- predicate values can be string, number, boolean, or array — heterogeneous field type erases to any
  value?: any;
  children?: PredicateNode[];
  /** FTS-specific: search query string */
  query?: string;
  /** FTS-specific: match options */
  matchOptions?: MatchOptions;
  /** FTS-specific: phrase slop (word distance tolerance) */
  slop?: number;
  /** FTS-specific: prefix for matchPrefix */
  prefix?: string;
  /** FTS-specific: max prefix expansions */
  maxExpansions?: number;
}

export class Predicates {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- comparison predicates accept any field value type; narrowing to a union would require generic params on all callers
  static equal(attribute: string, value: any): PredicateNode {
    return { op: 'eq', attribute, value };
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- comparison predicates accept any field value type; narrowing to a union would require generic params on all callers
  static notEqual(attribute: string, value: any): PredicateNode {
    return { op: 'neq', attribute, value };
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- comparison predicates accept any field value type; narrowing to a union would require generic params on all callers
  static greaterThan(attribute: string, value: any): PredicateNode {
    return { op: 'gt', attribute, value };
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- comparison predicates accept any field value type; narrowing to a union would require generic params on all callers
  static greaterThanOrEqual(attribute: string, value: any): PredicateNode {
    return { op: 'gte', attribute, value };
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- comparison predicates accept any field value type; narrowing to a union would require generic params on all callers
  static lessThan(attribute: string, value: any): PredicateNode {
    return { op: 'lt', attribute, value };
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- comparison predicates accept any field value type; narrowing to a union would require generic params on all callers
  static lessThanOrEqual(attribute: string, value: any): PredicateNode {
    return { op: 'lte', attribute, value };
  }

  static like(attribute: string, pattern: string): PredicateNode {
    return { op: 'like', attribute, value: pattern };
  }

  static regex(attribute: string, pattern: string): PredicateNode {
    return { op: 'regex', attribute, value: pattern };
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- range boundary values can be any orderable primitive; generic typing would require callers to specify field type
  static between(attribute: string, from: any, to: any): PredicateNode {
    return {
      op: 'and',
      children: [
        { op: 'gte', attribute, value: from },
        { op: 'lte', attribute, value: to },
      ],
    };
  }

  /**
   * Create an 'in' predicate. Matches when the field value is in the provided list.
   * Note: method named `isIn` because `in` is a reserved keyword in JavaScript.
   */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- membership test accepts any value type matching the field; narrowing would require a generic on Predicates
  static isIn(attribute: string, values: any[]): PredicateNode {
    return { op: 'in', attribute, value: values };
  }

  /**
   * Create an 'isNull' predicate. Matches when the field is null or missing.
   */
  static isNull(attribute: string): PredicateNode {
    return { op: 'isNull', attribute };
  }

  /**
   * Create an 'isNotNull' predicate. Matches when the field exists and is not null.
   */
  static isNotNull(attribute: string): PredicateNode {
    return { op: 'isNotNull', attribute };
  }

  static and(...predicates: PredicateNode[]): PredicateNode {
    return { op: 'and', children: predicates };
  }

  static or(...predicates: PredicateNode[]): PredicateNode {
    return { op: 'or', children: predicates };
  }

  static not(predicate: PredicateNode): PredicateNode {
    return { op: 'not', children: [predicate] };
  }

  /**
   * Finds exactly the text given, the case included: a part of a text, or an element of an
   * array. A value that is not a text finds elements only; an array is one element, so for
   * several values use `containsAny` or `containsAll`. `null` and `undefined` find nothing.
   *
   * @param attribute - Attribute name
   * @param value - Text or element to look for
   */
  static contains(attribute: string, value: unknown): PredicateNode {
    if (value === null || value === undefined) return Predicates.or();
    // Of operators that every server knows: one that does not know an operator drops the
    // query without an answer.
    const element = Predicates.containsAll(attribute, [value]);
    return typeof value === 'string'
      ? Predicates.or(element, Predicates.regex(attribute, escapeText(value)))
      : Predicates.or(element);
  }

  /** Matches a text that begins with exactly the text given, the case included. */
  static startsWith(attribute: string, text: string): PredicateNode {
    return { op: 'startsWith', attribute, value: text };
  }

  /** Matches a text that ends with exactly the text given, the case included. */
  static endsWith(attribute: string, text: string): PredicateNode {
    return { op: 'endsWith', attribute, value: text };
  }

  /** Matches an array that holds every one of the values. */
  static containsAll(attribute: string, values: unknown[]): PredicateNode {
    return { op: 'containsAll', attribute, value: values };
  }

  /** Matches an array that holds at least one of the values. */
  static containsAny(attribute: string, values: unknown[]): PredicateNode {
    return { op: 'containsAny', attribute, value: values };
  }

  // ============== Full-Text Search Predicates ==============

  /**
   * Create a 'match' predicate for full-text search.
   * Uses BM25 scoring to find relevant documents.
   *
   * @param attribute - Field to search in
   * @param query - Search query string
   * @param options - Match options (minScore, boost, operator, fuzziness)
   *
   * @example
   * ```typescript
   * // Simple match
   * Predicates.match('title', 'machine learning')
   *
   * // With options
   * Predicates.match('body', 'neural networks', { minScore: 1.0, boost: 2.0 })
   * ```
   */
  static match(attribute: string, query: string, options?: MatchOptions): PredicateNode {
    return { op: 'match', attribute, query, matchOptions: options };
  }

  /**
   * Create a 'matchPhrase' predicate for exact phrase matching.
   * Matches documents containing the exact phrase (words in order).
   *
   * @param attribute - Field to search in
   * @param query - Phrase to match
   * @param slop - Word distance tolerance (0 = exact, 1 = allow 1 word between)
   *
   * @example
   * ```typescript
   * // Exact phrase
   * Predicates.matchPhrase('body', 'machine learning')
   *
   * // With slop (allows "machine deep learning")
   * Predicates.matchPhrase('body', 'machine learning', 1)
   * ```
   */
  static matchPhrase(attribute: string, query: string, slop?: number): PredicateNode {
    return { op: 'matchPhrase', attribute, query, slop };
  }

  /**
   * Create a 'matchPrefix' predicate for prefix matching.
   * Matches documents where field starts with the given prefix.
   *
   * @param attribute - Field to search in
   * @param prefix - Prefix to match
   * @param maxExpansions - Maximum number of term expansions
   *
   * @example
   * ```typescript
   * // Match titles starting with "mach"
   * Predicates.matchPrefix('title', 'mach')
   *
   * // Limit expansions for performance
   * Predicates.matchPrefix('title', 'mach', 50)
   * ```
   */
  static matchPrefix(attribute: string, prefix: string, maxExpansions?: number): PredicateNode {
    return { op: 'matchPrefix', attribute, prefix, maxExpansions };
  }

  /**
   * Create a multi-field match predicate.
   * Searches across multiple fields with optional per-field boosting.
   *
   * @param attributes - Fields to search in
   * @param query - Search query string
   * @param options - Options including per-field boost factors
   *
   * @example
   * ```typescript
   * // Search title and body
   * Predicates.multiMatch(['title', 'body'], 'machine learning')
   *
   * // With boosting (title 2x more important)
   * Predicates.multiMatch(['title', 'body'], 'machine learning', {
   *   boost: { title: 2.0, body: 1.0 }
   * })
   * ```
   */
  static multiMatch(
    attributes: string[],
    query: string,
    options?: { boost?: Record<string, number> },
  ): PredicateNode {
    const children = attributes.map((attr) => ({
      op: 'match' as const,
      attribute: attr,
      query,
      matchOptions: options?.boost?.[attr] ? { boost: options.boost[attr] } : undefined,
    }));
    return { op: 'or', children };
  }
}

/** The pattern that matches exactly `text`: a `\` before each sign that means something. */
const escapeText = (text: string): string => text.replace(/[\\^$.*+?()[\]{}|]/g, '\\$&');

function matchesPattern(value: string, pattern: string): boolean {
  // What `contains` sends is searched as the text it stands for: a long pattern is slow, and
  // above some length no engine compiles it. Only a pattern that is the escaped form of a
  // text to the letter counts, so `\d` and `a.c` stay patterns.
  const text = pattern.replace(/\\([\\^$.*+?()[\]{}|])/g, '$1');
  if (escapeText(text) === pattern) return value.includes(text);
  let regex: RegExp;
  let byProperty = false;
  try {
    // By characters and with `\p{…}`, as the server reads a pattern. The flag forbids the
    // escape of a sign that needs none, which is that sign on the server: by its number it is
    // legal. `\\` is taken as a pair, so a sign after it stays; `\<` and `\>` mean something there.
    const signs = pattern.replace(/\\([^])/g, (escape, sign: string) => {
      byProperty ||= sign === 'p' || sign === 'P';
      return /[ !"#%&',\-:;=@_`~]/.test(sign) ? `\\x${sign.charCodeAt(0).toString(16)}` : escape;
    });
    regex = new RegExp(signs, 'u');
  } catch (error) {
    // Without the flag `\p` is the letter p: a pattern read as another one would find other rows
    // without a word. `\p{Cyrillic}` is the server's; `\p{Script=Cyrillic}` is legal on both.
    if (byProperty) throw error;
    // Such as `a{`, which no server compiles.
    regex = new RegExp(pattern);
  }
  return regex.test(value);
}

/** `<0`, `0` or `>0` for two numbers or two texts; `NaN`, which fits no comparison, for others. */
function order(a: unknown, b: unknown): number {
  if (typeof a === 'string' && typeof b === 'string') return compareCodePoints(a, b);
  if (typeof a !== 'number' || typeof b !== 'number') return NaN;
  return a < b ? -1 : a > b ? 1 : a === b ? 0 : NaN;
}

/**
 * Whether a record matches, as the server answers it (TG-PRED-001). The two must agree: rows
 * shown from the device would vanish, or be missing, when the server's answer arrives.
 *
 * @param key - The record's key, which the attribute `_key` then names, as it does in a query.
 *   Without it `_key` is a field like any other.
 */
// eslint-disable-next-line @typescript-eslint/no-explicit-any -- data is a raw record object from LWWMap; shape is unknown until the predicate's attribute is accessed
export function evaluatePredicate(predicate: PredicateNode, data: any, key?: string): boolean {
  if (data === null || data === undefined) return false;

  switch (predicate.op) {
    case 'and':
      return (predicate.children || []).every((p) => evaluatePredicate(p, data, key));
    case 'or':
      return (predicate.children || []).some((p) => evaluatePredicate(p, data, key));
    case 'not': {
      const child = (predicate.children || [])[0];
      if (!child) return true; // NOT of nothing is true (vacuous)
      return !evaluatePredicate(child, data, key);
    }
  }

  // Leaf nodes require an attribute; the empty text is a name like any other.
  if (typeof predicate.attribute !== 'string') return false;

  // A dot is always a step into an object, and there is none into the key.
  const path = predicate.attribute.split('.');
  const root: unknown = key !== undefined && path[0] === '_key' ? { _key: key } : data;
  const value = path.reduce(ownField, root);
  const target = predicate.value;
  const missing = value === null || value === undefined;

  if (predicate.op === 'isNull') return missing;
  if (predicate.op === 'isNotNull') return !missing;
  if (missing || target === null || target === undefined) return false;

  // Null among the values of a list finds nothing, as null does alone.
  const holds = (item: unknown) =>
    item !== null &&
    item !== undefined &&
    Array.isArray(value) &&
    value.some((element) => sameContent(element, item));
  const targets: unknown[] = Array.isArray(target) ? target : [target];

  switch (predicate.op) {
    case 'eq':
      return sameContent(value, target);
    case 'neq':
      return !sameContent(value, target);
    case 'gt':
      return order(value, target) > 0;
    case 'gte':
      return order(value, target) >= 0;
    case 'lt':
      return order(value, target) < 0;
    case 'lte':
      return order(value, target) <= 0;
    case 'between':
      return targets.length === 2 && order(value, targets[0]) >= 0 && order(value, targets[1]) <= 0;
    case 'in':
      return Array.isArray(target)
        ? target.some((item) => sameContent(value, item))
        : holds(target);
    case 'containsAll':
      return Array.isArray(value) && targets.every(holds);
    case 'containsAny':
      return targets.some(holds);
  }

  if (typeof value !== 'string' || typeof target !== 'string') return false;
  switch (predicate.op) {
    case 'like': {
      // Neither wildcard stands for a line feed, as on the server.
      const pattern = escapeText(target).replace(/%/g, '[^\\n]*').replace(/_/g, '[^\\n]');
      return new RegExp(`^${pattern}$`, 'iu').test(value);
    }
    case 'regex':
      return matchesPattern(value, target);
    case 'startsWith':
      return value.startsWith(target);
    case 'endsWith':
      return value.endsWith(target);
    default:
      return false;
  }
}
