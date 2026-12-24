/**
 * The text a hook keys its handle by. `JSON.stringify` leaves out a field that is undefined,
 * so `where: { owner: undefined }`, which matches nothing, would keep the rows of `where: {}`,
 * which matches everything.
 */
export const filterKeyOf = (filter: object): string =>
  JSON.stringify(filter, (_name, value) => (value === undefined ? '\0undefined' : value));
