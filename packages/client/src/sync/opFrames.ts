/**
 * The bounds of what the client sends of its writes (TG-SYNC-004 (f)).
 */
import type { OpLogEntry } from '../SyncEngine';
import { logger } from '../utils/logger';
import { utf8ByteLength } from '../utils/mapName';

/** The server ends a connection on a larger message, and answers a larger HTTP body with 413. */
export const MAX_MESSAGE_BYTES = 2 * 1024 * 1024;
/** An op whose frame alone is larger is never sent. The rest is what an HTTP body holds beside it. */
export const MAX_OP_BYTES = MAX_MESSAGE_BYTES - 64 * 1024;
/**
 * The bytes of a frame that is made up of several ops. Two such frames may be under way:
 * at 0.3 Mbit/s they take 7 s, less than the 10 s after which an op is sent again.
 */
export const MAX_FRAME_BYTES = 128 * 1024;
/** Bounds what a frame costs the client and the server. */
export const MAX_FRAME_OPS = 500;

/** Whether a message must not be handed to a connection; then it is logged. */
export function isTooLarge(data: Uint8Array, type: string): boolean {
  if (data.length <= MAX_MESSAGE_BYTES) return false;
  logger.error(
    { type, size: data.length, limit: MAX_MESSAGE_BYTES },
    'A message larger than the server takes was not sent',
  );
  return true;
}

/**
 * How many bytes `serialize` makes of `value`, without making them: a backlog of large
 * ops would else be encoded as a whole to learn that it does not fit one frame. It stops
 * counting past the bound of a frame. It chooses where a frame is cut and decides nothing
 * else, so a value it misjudges costs a second encoding.
 */
export function encodedSize(value: unknown): number {
  const headed = (bytes: number, short: number) =>
    bytes + (bytes < short ? 1 : bytes < 0x100 ? 2 : bytes < 0x10000 ? 3 : 5);
  if (typeof value === 'string') {
    return value.length > MAX_FRAME_BYTES ? value.length : headed(utf8ByteLength(value), 32);
  }
  if (typeof value === 'number') {
    if (!Number.isInteger(value) || value >= 2 ** 32 || value < -(2 ** 31)) return 9;
    if (value >= -32 && value < 0x80) return 1;
    if (value >= -0x80 && value < 0x100) return 2;
    return value >= -0x8000 && value < 0x10000 ? 3 : 5;
  }
  if (typeof value === 'bigint') return 9;
  if (typeof value !== 'object' || value === null) return 1;
  if (value instanceof Uint8Array || value instanceof ArrayBuffer) {
    return headed(value.byteLength, 0);
  }
  const { toJSON } = value as { toJSON?: unknown };
  if (typeof toJSON === 'function') {
    const plain: unknown = toJSON.call(value, '');
    if (plain !== value) return encodedSize(plain);
  }
  const isList = Array.isArray(value);
  let size = !isList ? 3 : value.length < 16 ? 1 : value.length < 0x10000 ? 3 : 5;
  for (const [key, item] of Object.entries(value)) {
    if (size > MAX_FRAME_BYTES) break;
    if (isList) size += encodedSize(item);
    else if (item !== undefined) size += encodedSize(key) + encodedSize(item);
  }
  return size;
}

/**
 * What an op shares with the ops that must not be under way beside it: the key of an LWW
 * op, the key and tag of an OR op. Adds and removes of different tags commute.
 */
export function orderSlot({
  mapName,
  key,
  orRecord,
  orTag,
}: Pick<OpLogEntry, 'mapName' | 'key' | 'orRecord' | 'orTag'>): string {
  return [mapName, key, orRecord?.tag ?? orTag ?? ''].join('\0');
}
