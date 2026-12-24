/**
 * What a filter answers (TG-PRED-001), against the vectors the server is tested against
 * too, and what a file of vectors cannot hold: values that no filter carries on the wire,
 * and long ones.
 */

import { readFileSync } from 'fs';
import { join } from 'path';

import { deserialize, evaluatePredicate, Predicates, serialize } from '../index';
import type { PredicateNode, PredicateOp } from '../index';

interface VectorCase {
  name: string;
  record: unknown;
  filter: { where?: Record<string, unknown>; predicate?: PredicateNode };
  /** The escaped form of a text is its only kind of `regex` pattern. */
  literal?: true;
  recordHex: string;
  filterHex: string;
}

const { cases, differences } = JSON.parse(
  readFileSync(join(__dirname, '../../../core-rust/tests/fixtures/predicate_vectors.json'), 'utf8'),
) as {
  cases: (VectorCase & { expect: boolean })[];
  differences: (VectorCase & { client: boolean | 'throws'; server: boolean | 'refused' })[];
};

/** The value a vector stands for: JSON has no undefined, NaN, -0 and bytes. */
function given(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(given);
  if (value === null || typeof value !== 'object') return value;
  const { $: kind, hex } = value as { $?: string; hex?: string };
  switch (kind) {
    case 'undefined':
      return undefined;
    case 'NaN':
      return NaN;
    case '-0':
      return -0;
    case 'bytes':
      return new Uint8Array(Buffer.from(hex!, 'hex'));
  }
  return Object.fromEntries(Object.entries(value).map(([name, item]) => [name, given(item)]));
}

/** The key of every record of the vectors. */
const KEY = 'k';

/** The whole filter: each entry of `where` is an `equal`, and `predicate` must hold too. */
const predicateOf = (c: VectorCase): PredicateNode => {
  const { where = {}, predicate } = given(c.filter) as VectorCase['filter'];
  const entries = Object.entries(where).map(([name, value]) => Predicates.equal(name, value));
  return predicate ? Predicates.and(...entries, predicate) : Predicates.and(...entries);
};

/** The answer, or `throws`. */
const answer = (predicate: PredicateNode, record: unknown): boolean | 'throws' => {
  try {
    return evaluatePredicate(predicate, record, KEY);
  } catch {
    return 'throws';
  }
};

const operatorsOf = ({ op, children = [] }: PredicateNode): PredicateOp[] => [
  op,
  ...children.flatMap(operatorsOf),
];

/** The same filter with patterns that are no longer the escaped form of a text. */
const compiled = (node: PredicateNode): PredicateNode => ({
  ...node,
  ...(node.op === 'regex' && { value: `(?:${node.value})` }),
  ...(node.children && { children: node.children.map(compiled) }),
});

describe('predicate vectors', () => {
  test('every case is read', () => {
    expect(cases).toHaveLength(272);
    expect(cases.filter((c) => c.literal)).toHaveLength(21);
    expect(differences).toHaveLength(32);
  });

  test('every operator has a case', () => {
    // An operator added to the type does not compile here without its name.
    const operators: Record<PredicateOp, true> = {
      eq: true,
      neq: true,
      gt: true,
      gte: true,
      lt: true,
      lte: true,
      like: true,
      regex: true,
      in: true,
      between: true,
      isNull: true,
      isNotNull: true,
      containsAll: true,
      containsAny: true,
      startsWith: true,
      endsWith: true,
      and: true,
      or: true,
      not: true,
      match: true,
      matchPhrase: true,
      matchPrefix: true,
    };
    const seen = new Set(
      [...cases, ...differences].flatMap((c) =>
        c.filter.predicate ? operatorsOf(c.filter.predicate) : [],
      ),
    );
    expect(Object.keys(operators).filter((op) => !seen.has(op as PredicateOp))).toEqual([]);
  });

  test.each([...cases, ...differences])('sent as written: $name', (c) => {
    const hex = (value: unknown) => Buffer.from(serialize(value)).toString('hex');
    expect(hex(given(c.record))).toBe(c.recordHex);
    expect(hex(given(c.filter))).toBe(c.filterHex);
  });

  test.each(cases)('$name', (c) => {
    expect(answer(predicateOf(c), given(c.record))).toBe(c.expect);
    // A record as it comes off the wire, and a filter as its caller wrote it.
    expect(answer(predicateOf(c), deserialize(Buffer.from(c.recordHex, 'hex')))).toBe(c.expect);
  });

  test.each(cases.filter((c) => c.literal))('compiled, the same answer: $name', (c) => {
    expect(answer(compiled(predicateOf(c)), given(c.record))).toBe(c.expect);
  });

  test('without a key, `_key` is a field like any other', () => {
    expect(evaluatePredicate(Predicates.equal('_key', 'own'), { _key: 'own' })).toBe(true);
    expect(evaluatePredicate(Predicates.equal('_key.x', 1), { _key: { x: 1 } })).toBe(true);
    expect(evaluatePredicate(Predicates.isNull('_key'), {})).toBe(true);
  });

  test.each(differences)('differs from the server: $name', (c) => {
    expect(answer(predicateOf(c), given(c.record))).toBe(c.client);
  });
});

// The server's side is `an_escaped_sign_is_the_sign_itself` (`agreement_tests.rs`).
test.each([...' !"#%&\',-:;=@_`~'])('an escaped %s is the sign itself, beside \\p{L}', (sign) => {
  const found = (pattern: string, a: string) =>
    evaluatePredicate(Predicates.regex('a', pattern), { a });
  for (const pattern of [`^\\p{L}\\${sign}$`, `^\\p{L}[\\${sign}]$`]) {
    expect(found(pattern, `é${sign}`)).toBe(true);
    expect(found(pattern, 'éx')).toBe(false);
  }
});

describe('literal text, as the caller gives it', () => {
  const FIELDS: unknown[] = [
    'undefined x',
    'nullable',
    '15',
    'xabcx',
    'abc',
    '[object Object]',
    ['abc'],
    [['abc']],
    [null],
    [5],
    [{ x: 1 }],
  ];
  const found = (predicate: PredicateNode) =>
    FIELDS.filter((a) => evaluatePredicate(predicate, { a }));

  test.each<[string, unknown, unknown[]]>([
    ['undefined', undefined, []],
    ['null', null, []],
    ['a number', 5, [[5]]],
    ['a list', ['abc'], [[['abc']]]],
    ['an object', { x: 1 }, [[{ x: 1 }]]],
    ['a text', 'abc', ['xabcx', 'abc', ['abc']]],
  ])('contains %s', (_name, value, expected) => {
    expect(found(Predicates.contains('a', value))).toEqual(expected);
  });

  test.each<[string, () => PredicateNode]>([
    ['startsWith null', () => Predicates.startsWith('a', null as never)],
    ['startsWith undefined', () => Predicates.startsWith('a', undefined as never)],
    ['startsWith a number', () => Predicates.startsWith('a', 1 as never)],
    ['endsWith null', () => Predicates.endsWith('a', null as never)],
    ['endsWith a number', () => Predicates.endsWith('a', 5 as never)],
  ])('%s finds nothing', (_name, make) => {
    expect(found(make())).toEqual([]);
  });

  test('contains sends operators that earlier servers know', () => {
    expect(Predicates.contains('a', 'x.y')).toEqual({
      op: 'or',
      children: [
        { op: 'containsAll', attribute: 'a', value: ['x.y'] },
        { op: 'regex', attribute: 'a', value: 'x\\.y' },
      ],
    });
  });

  // The engine compiles no pattern with more than some 32 000 literal characters in a row.
  test.each([100_000, 500_000])('contains a text of %i characters', (length) => {
    const long = `${'x'.repeat(length - 4)}ab.*`;
    expect(() => new RegExp(long).test('')).toThrow(SyntaxError);
    expect(evaluatePredicate(Predicates.contains('a', long), { a: `x${long}y` })).toBe(true);
    expect(evaluatePredicate(Predicates.contains('a', `${long}z`), { a: `x${long}y` })).toBe(false);
  });
});

describe('values that only a direct call can hold', () => {
  const date = new Date(1);
  const later = new Date(2);

  test.each<[string, unknown, unknown]>([
    ['two dates', date, later],
    ['a date and itself', date, date],
    ['two maps', new Map([[1, 1]]), new Map([[2, 2]])],
    ['a set and itself', ...(([set]) => [set, set] as const)([new Set([1])])],
    ['a date in an array', [date], [date]],
    ['a date in an object', { at: date }, { at: date }],
  ])('%s: not equal', (_name, a, b) => {
    expect(evaluatePredicate(Predicates.equal('a', b), { a })).toBe(false);
    expect(evaluatePredicate(Predicates.notEqual('a', b), { a })).toBe(true);
  });

  test('dates have no order', () => {
    expect(evaluatePredicate(Predicates.greaterThan('a', date), { a: later })).toBe(false);
    expect(evaluatePredicate(Predicates.greaterThanOrEqual('a', date), { a: date })).toBe(false);
  });
});
