const tagOf = (value: unknown): string => Object.prototype.toString.call(value);

const isPlain = (value: unknown): value is Record<string, unknown> =>
  tagOf(value) === '[object Object]';

const has = (value: object, name: string) => Object.prototype.hasOwnProperty.call(value, name);

/** The value of a field a plain object holds itself; undefined for any other value and name. */
export const ownField = (value: unknown, name: string): unknown =>
  isPlain(value) && has(value, name) ? value[name] : undefined;

/**
 * Whether two values hold the same data: texts, numbers, booleans and null by value; arrays,
 * plain objects, whatever the order of their names, and bytes by what is in them. Any other
 * object, such as a `Date` or a `Map`, equals nothing, itself included: its own fields do not
 * say what it holds, and no server has one.
 *
 * @internal
 */
export function sameContent(a: unknown, b: unknown): boolean {
  if (a === null || b === null || typeof a !== 'object' || typeof b !== 'object') return a === b;
  const tag = tagOf(a);
  if (tag !== tagOf(b)) return false;
  if (tag === '[object Array]' || tag === '[object Uint8Array]') {
    const [x, y] = [a as unknown[], b as unknown[]];
    return x.length === y.length && x.every((item, i) => sameContent(item, y[i]));
  }
  if (!isPlain(a) || !isPlain(b)) return false;
  const names = Object.keys(a);
  return (
    names.length === Object.keys(b).length &&
    names.every((name) => has(b, name) && sameContent(a[name], b[name]))
  );
}
