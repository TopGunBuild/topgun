/**
 * The text a hook keys its handle by. `JSON.stringify` leaves out a field that is undefined,
 * so `where: { owner: undefined }`, which matches nothing, would keep the rows of `where: {}`,
 * which matches everything. And it throws on a bigint, which a filter may hold.
 */
export const filterKeyOf = (filter: object): string =>
  JSON.stringify(filter, (_name, value) =>
    value === undefined ? '\0undefined' : typeof value === 'bigint' ? `\0bigint${value}` : value,
  );

/** `filterKeyOf` for the options of a hybrid search: a typed array is an object to JSON. */
export const hybridKeyOf = (options: { queryVector?: Float32Array | number[] }): string =>
  filterKeyOf({ ...options, queryVector: options.queryVector && [...options.queryVector].join() });
