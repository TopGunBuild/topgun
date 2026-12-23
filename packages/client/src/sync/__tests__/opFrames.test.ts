import { serialize } from '@topgunbuild/core';
import { encodedSize, MAX_FRAME_BYTES } from '../opFrames';

describe('encodedSize', () => {
  const repeated = (text: string) =>
    [0, 1, 15, 31, 32, 127, 128, 255, 256, 65_535].map((n) => text.repeat(n));
  const integers = [0, 5, 7, 8, 15, 16, 31, 32].flatMap((bits) =>
    [-1, 0, 1].flatMap((by) => [2 ** bits + by, -(2 ** bits) + by]),
  );

  test.each<[string, unknown[]]>([
    ['integers', integers],
    ['other numbers', [0.5, -1.25, 2 ** 40, -(2 ** 53), NaN, Infinity, 12n]],
    ['ASCII text', repeated('a')],
    ['other text', [...repeated('ж'), ...repeated('漢'), ...repeated('a😀'), '\ud800', 'a\udc00']],
    ['bytes', [0, 1, 255, 256, 70_000].flatMap((n) => [new Uint8Array(n), new ArrayBuffer(n)])],
    [
      'small values',
      [true, false, null, undefined, new Date(0), [], {}, { a: undefined }, [undefined]],
    ],
    ['lists', [15, 16, 70_000].map((n) => new Array(n).fill(1))],
    [
      'objects',
      [15, 16, 300].map((n) =>
        Object.fromEntries(Array.from({ length: n }, (_, i) => [`k${i}`, i])),
      ),
    ],
    ['a nested value', [{ a: [{ b: 'text', c: [1.5, null] }], d: { e: { f: new Date(1) } } }]],
  ])('%s: the length serialize gives', (_what, values) => {
    for (const value of values) {
      const length = serialize(value).length;
      if (length <= MAX_FRAME_BYTES) expect([value, encodedSize(value)]).toEqual([value, length]);
      else expect(encodedSize(value)).toBeGreaterThan(MAX_FRAME_BYTES);
    }
  });

  test('a value above the bound of a frame is not walked to its end', () => {
    let read = 0;
    const list = Array.from({ length: 1_000 }, () => ({
      get text() {
        read += 1;
        return 'x'.repeat(10_000);
      },
    }));
    expect(encodedSize(list)).toBeGreaterThan(MAX_FRAME_BYTES);
    expect(read).toBeLessThan(20);
  });
});
