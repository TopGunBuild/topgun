/**
 * How the pending ops are cut into `OP_BATCH` frames (TG-SYNC-004 (f)).
 */
import { serialize } from '@topgunbuild/core';
import type { OpLogEntry } from '../SyncEngine';
import { logger } from '../utils/logger';

/** The server ends a connection on a larger message, and answers a larger HTTP body with 413. */
export const MAX_MESSAGE_BYTES = 2 * 1024 * 1024;
/** An op whose frame alone is larger is never sent. The rest is what an HTTP body holds beside it. */
export const MAX_OP_BYTES = MAX_MESSAGE_BYTES - 64 * 1024;
/**
 * The bytes of a frame that is made up of several ops. Two such frames may be under way:
 * at 0.3 Mbit/s they take 7 s, less than the 10 s after which an op is sent again.
 */
export const MAX_FRAME_BYTES = 128 * 1024;
/** Bounds the encoding that is thrown away when the ops do not fit one frame. */
export const MAX_FRAME_OPS = 500;
/** More than a frame holds beside its ops. */
const ENVELOPE_BYTES = 64;

/** Whether a message must not be handed to a connection; then it is logged. */
export function isTooLarge(data: Uint8Array, type: string): boolean {
  if (data.length <= MAX_MESSAGE_BYTES) return false;
  logger.error(
    { type, size: data.length, limit: MAX_MESSAGE_BYTES },
    'A message larger than the server takes was not sent',
  );
  return true;
}

/** Ops and the encoded frame of exactly these. */
export interface OpFrame {
  ops: OpLogEntry[];
  data: Uint8Array;
}

/**
 * Encoded sizes of ops that did not fit a frame together. They choose a cut and decide
 * nothing: an op can change after it was measured.
 */
const sizes = new WeakMap<OpLogEntry, number>();

const encode = (ops: OpLogEntry[]): OpFrame => ({
  ops,
  data: serialize({ type: 'OP_BATCH', payload: { ops } }),
});

const measure = (ops: OpLogEntry[]): void =>
  ops.forEach((op) => sizes.set(op, serialize(op).length));

/** How many of `ops`, from the first, fit a frame by the sizes known; at least one. */
function countThatFits(ops: OpLogEntry[]): number {
  let bytes = ENVELOPE_BYTES;
  const past = ops.findIndex(
    (op, i) => i === MAX_FRAME_OPS || (bytes += sizes.get(op) ?? 0) > MAX_FRAME_BYTES,
  );
  return past < 0 ? ops.length : Math.max(past, 1);
}

/** One frame of all `ops`, or `undefined` when they need several. */
export function wholeFrame(ops: OpLogEntry[]): OpFrame | undefined {
  if (countThatFits(ops) < ops.length) return undefined;
  const frame = encode(ops);
  if (ops.length === 1 || frame.data.length <= MAX_FRAME_BYTES) return frame;
  const unknown = ops.filter((op) => !sizes.has(op));
  // With every size known, the ops have grown since.
  measure(unknown.length > 0 ? unknown : ops);
  return undefined;
}

/** A frame of the first of `ops`. */
export function cutFrame(ops: OpLogEntry[]): OpFrame {
  const first = ops.slice(0, MAX_FRAME_OPS);
  let frame = wholeFrame(first);
  if (frame) return frame;
  measure(first.filter((op) => !sizes.has(op)));
  for (;;) {
    frame = encode(first.slice(0, countThatFits(first)));
    if (frame.ops.length === 1 || frame.data.length <= MAX_FRAME_BYTES) return frame;
    measure(frame.ops);
  }
}

/**
 * What an op shares with the ops that must not be under way beside it: the key of an LWW
 * op, the key and tag of an OR op. Adds and removes of different tags commute.
 */
export function orderSlot({ mapName, key, orRecord, orTag }: OpLogEntry): string {
  return [mapName, key, orRecord?.tag ?? orTag ?? ''].join('\0');
}
