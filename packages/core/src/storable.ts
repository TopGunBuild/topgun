/**
 * The most levels of objects and arrays a stored value may have. The server refuses a
 * frame of more than 256; the rest is room for the message around the value.
 *
 * @internal
 */
export const MAX_VALUE_LEVELS = 200;

/** Where the walk is: the field or index taken at each level, a `toJSON` call as `undefined`. */
interface Walk {
  path: (string | number | undefined)[];
  use: 'store' | 'query';
}

const tagOf = (value: unknown): string => Object.prototype.toString.call(value);

/**
 * What is stored of a value an app writes (TG-VAL-001): what JSON would store, as a copy
 * that shares nothing with the given value. Bytes and `NaN` stay, unlike in JSON, and a
 * value that JSON would store with a loss is refused by a `TypeError` that names its place.
 *
 * It runs before the record is made. Later is too late: a sync compares keys and stamps
 * and never sees that two devices hold different values.
 *
 * @param use What the value is for, as the error says it. In a query `undefined` stays where
 *   it is given: a condition left out would match every row.
 * @internal
 */
export function toStorable<T>(value: T, use: Walk['use'] = 'store'): T {
  return copy(value, 0, { path: [], use }, '') as T;
}

/** @param key The name or index `value` stands under, which JSON gives to `toJSON`. */
function copy(value: unknown, level: number, walk: Walk, key: string | number): unknown {
  switch (typeof value) {
    case 'string':
    case 'number':
    case 'boolean':
    case 'undefined':
      return value;
    case 'bigint':
      if (Number.isSafeInteger(Number(value))) return Number(value);
      return refuseType(value, level, walk);
    case 'function':
    case 'symbol':
      return refuseType(value, level, walk);
  }
  if (value === null) return null;

  // The tag and not `instanceof`, which does not know the objects of another realm.
  const tag = tagOf(value);
  if (tag === '[object Uint8Array]') return new Uint8Array(value as Uint8Array);
  if (tag === '[object ArrayBuffer]') return new Uint8Array((value as ArrayBuffer).slice(0));

  // The one end of a cycle, and of a proxy that makes a new object at every read.
  if (level >= MAX_VALUE_LEVELS) {
    return refuse(
      `more than ${MAX_VALUE_LEVELS} levels of objects and arrays`,
      'Does the value contain itself?',
      walk.path.slice(0, 5),
      walk,
    );
  }

  const { toJSON } = value as { toJSON?: unknown };
  if (typeof toJSON === 'function') {
    const plain: unknown = toJSON.call(value, String(key));
    if (plain === null || plain === undefined) {
      return refuse(
        tag === '[object Date]' ? 'an invalid Date' : 'an object whose toJSON() gives no value',
        'Use null, or leave it out.',
        walk.path.slice(0, level),
        walk,
      );
    }
    walk.path[level] = undefined;
    return copy(plain, level + 1, walk, key);
  }

  if (Array.isArray(value)) {
    const items: unknown[] = [];
    for (let i = 0; i < value.length; i++) {
      walk.path[level] = i;
      const item = copy(value[i], level + 1, walk, i);
      items.push(item === undefined && walk.use === 'store' ? null : item);
    }
    return items;
  }

  if (tag !== '[object Object]') return refuseType(value, level, walk);
  const given = value as Record<string, unknown>;
  const fields: Record<string, unknown> = {};
  for (const name of Object.keys(given)) {
    walk.path[level] = name;
    // An assignment would set the prototype of the copy, and the wire drops the name.
    if (name === '__proto__') {
      return refuse(
        'a field of this name',
        'Use another name.',
        walk.path.slice(0, level + 1),
        walk,
      );
    }
    const item = copy(given[name], level + 1, walk, name);
    if (item !== undefined || walk.use === 'query') fields[name] = item;
  }
  return fields;
}

function refuseType(value: unknown, level: number, walk: Walk): never {
  const type = tagOf(value).slice(8, -1);
  let hint =
    'Use a plain object, an array, a text or a number; a class of your own can have a toJSON method.';
  if (type === 'Map') hint = 'Use a plain object or an array.';
  else if (type === 'Set') hint = 'Use an array: Array.from(value).';
  else if (type === 'BigInt') hint = 'A number cannot hold it exactly. Use String(value).';
  else if (type === 'DataView') hint = 'Use a Uint8Array for bytes.';
  else if (ArrayBuffer.isView(value)) {
    hint = 'Use Array.from(value), or a Uint8Array for bytes.';
  }
  const article = /^[AEIO]/.test(type) ? 'an' : 'a';
  return refuse(`${article} ${type}`, hint, walk.path.slice(0, level), walk);
}

/** `what` is refused at `path`: the one place that builds the text. */
function refuse(what: string, hint: string, path: Walk['path'], { use }: Walk): never {
  let place = '';
  for (const step of path) {
    if (typeof step === 'number') place += `[${step}]`;
    else if (step !== undefined) place += place ? `.${step}` : step;
  }
  const text =
    use === 'query'
      ? `Cannot use ${what} in a query${place && ` at "${place}"`}.`
      : `Cannot store ${what} ${place ? `at "${place}"` : 'as the value'}.`;
  throw new TypeError(`${text} ${hint}`);
}
