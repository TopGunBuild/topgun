/** A value of about 1 KB: what an ordinary row of an app holds. */
export const row1KB = {
  ...Object.fromEntries(
    Array.from({ length: 8 }, (_, i) => [`text${i}`, `${i} lorem ipsum `.repeat(8).slice(0, 100)]),
  ),
  count: 42,
  price: 19.95,
  author: { id: 'user-1', name: 'Ada', admin: false },
  tags: ['red', 'green', 'blue', 'large', 'new'],
};

/** A value of about 100 KB. */
export const list100KB = Array.from({ length: 100 }, () => ({ ...row1KB }));
