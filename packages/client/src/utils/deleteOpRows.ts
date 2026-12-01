import type { IStorageAdapter } from '../IStorageAdapter';

/**
 * How many rows one `deleteOps` call takes. A delete holds the op log, and every
 * local write waits behind it; between two calls a waiting write runs.
 */
const ROWS_PER_CALL = 100;

/**
 * Delete op-log rows, one call after another: `deleteOps` for up to 100 rows when
 * the adapter has it, else `deleteOp` per row (an adapter that rewrites one
 * document per call would lose concurrent deletes).
 *
 * `onDeleted` gets the ids of each call that resolved, as it resolves. A failed
 * call does not stop the others; the first error is thrown after the last one.
 * A synchronous throw of the adapter is a rejection like any other.
 */
export async function deleteOpRows(
  storage: IStorageAdapter,
  ids: number[],
  onDeleted: (ids: number[]) => void,
): Promise<void> {
  const size = storage.deleteOps ? ROWS_PER_CALL : 1;
  const errors: unknown[] = [];
  for (let i = 0; i < ids.length; i += size) {
    const call = ids.slice(i, i + size);
    try {
      await (storage.deleteOps ? storage.deleteOps(call) : storage.deleteOp(call[0]));
    } catch (err) {
      errors.push(err);
      continue;
    }
    onDeleted(call);
  }
  if (errors.length > 0) throw errors[0];
}
