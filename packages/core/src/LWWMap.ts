import { HLC, Timestamp } from './HLC';
import { MapListeners } from './MapListeners';
import { MerkleTree } from './MerkleTree';
import { MAX_VALUE_LEVELS, toStorable } from './storable';

/**
 * A record in the LWW-Map.
 * Can represent a value or a deletion (tombstone).
 */
export interface LWWRecord<V> {
  value: V | null;
  timestamp: Timestamp;
  ttlMs?: number;
}

/**
 * Structural equality for record values, used to decide whether adopting a
 * server record changed what a reader sees or only re-stamped it. Order-stable
 * over object keys so two structurally-equal values that survived a serialize/
 * deserialize round-trip compare equal regardless of key insertion order.
 * Two `NaN` are equal: `ORMap.remove` finds a value by its content.
 */
export function valuesEqual(a: unknown, b: unknown, depth = 0): boolean {
  if (Object.is(a, b) || a === b) return true;
  if (a === null || b === null || a === undefined || b === undefined) {
    return a === b;
  }
  if (typeof a !== 'object' || typeof b !== 'object') return false;

  // Depth guard: record values normally round-trip through msgpack (which
  // rejects cycles), but a pathological or cyclic in-memory value must not
  // stack-overflow the sync handler. Treat over-deep structures as "not
  // equal": the caller then notifies once more than needed rather than crash.
  // No stored value is deeper, so nothing `set` accepted is cut here.
  if (depth > MAX_VALUE_LEVELS) return false;

  // A Map, or a buffer without bytes, has no more keys than `{}` and is not equal to it.
  const { toString } = Object.prototype;
  if (toString.call(a) !== toString.call(b)) return false;

  if (Array.isArray(a) || Array.isArray(b)) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
    return a.every((item, i) => valuesEqual(item, b[i], depth + 1));
  }

  const aObj = a as Record<string, unknown>;
  const bObj = b as Record<string, unknown>;
  const aKeys = Object.keys(aObj);
  const bKeys = Object.keys(bObj);
  if (aKeys.length !== bKeys.length) return false;
  const hasOwn = Object.prototype.hasOwnProperty;
  return aKeys.every((k) => hasOwn.call(bObj, k) && valuesEqual(aObj[k], bObj[k], depth + 1));
}

/**
 * A record has expired once its TTL, counted from its stored timestamp, lies
 * before `now`. A TTL of 0 or none never expires. The server applies the same
 * test (TG-TTL-001), so both sides drop exactly the same records.
 */
function isExpired(record: LWWRecord<unknown>, now: number): boolean {
  return !!record.ttlMs && record.timestamp.millis + record.ttlMs < now;
}

/**
 * Last-Write-Wins Map Implementation.
 * This structure guarantees convergence by always keeping the entry with the highest timestamp.
 */
export class LWWMap<K, V> {
  private data: Map<K, LWWRecord<V>>;
  private readonly hlc: HLC;
  private readonly listeners = new MapListeners<Array<[K, V]>>(() => Array.from(this.entries()));
  private merkleTree: MerkleTree;

  constructor(hlc: HLC) {
    this.hlc = hlc;
    this.data = new Map();
    this.merkleTree = new MerkleTree();
  }

  public subscribe(callback: (entries: Array<[K, V]>) => void): () => void {
    return this.listeners.subscribe(callback);
  }

  /**
   * Holds the listeners back until the returned function is called, which tells them once of
   * everything that changed meanwhile, or nothing if nothing did. Call it in the same step,
   * also after an error: a write made while the listeners are held would be shown late. A
   * listener that throws then is logged.
   *
   * @internal
   */
  public hold(): () => void {
    return this.listeners.hold();
  }

  /**
   * Runs `change` without telling the listeners. They hear of it with the next change that is
   * told, or by `tell`. Unlike a hold, this delays no other change.
   *
   * @internal
   */
  public silently(change: () => void): void {
    this.listeners.silently(change);
  }

  /**
   * Tells the listeners if they have not heard of a silent change yet. One that throws is logged.
   *
   * @internal
   */
  public tell(): void {
    this.listeners.tell();
  }

  public getMerkleTree(): MerkleTree {
    return this.merkleTree;
  }

  public get size(): number {
    return this.data.size;
  }

  /**
   * Sets a value for a key.
   * Generates a new timestamp using the local HLC.
   *
   * The map stores a copy, as JSON would: a `Date` becomes its ISO text, an instance a
   * plain object. The returned record holds that copy, and so does every reader.
   *
   * @throws TypeError when a part of the value cannot be stored without loss, such as a
   *   `Map` or a function; nothing is written then.
   */
  public set(key: K, value: V, ttlMs?: number): LWWRecord<V> {
    const stored = toStorable(value);
    const timestamp = this.hlc.now();
    const record: LWWRecord<V> = { value: stored, timestamp };

    if (ttlMs !== undefined) {
      if (typeof ttlMs !== 'number' || ttlMs <= 0 || !Number.isFinite(ttlMs)) {
        // We could throw, but to be resilient we might just ignore invalid TTL or log warning.
        // Given this is core lib, throwing is safer to alert dev.
        throw new Error('TTL must be a positive finite number');
      }
      record.ttlMs = ttlMs;
    }

    // We assume K is string for MerkleTree compatibility in this system
    // If K is not string, we might need to stringify it.
    // The project seems to use string keys for maps.
    this.data.set(key, record);
    this.merkleTree.update(String(key), record);

    this.listeners.notify();
    return record;
  }

  /**
   * Retrieves the value for a key.
   * Returns undefined if key doesn't exist, is a tombstone, or is expired.
   */
  public get(key: K): V | undefined {
    const record = this.data.get(key);
    if (!record || record.value === null) {
      return undefined;
    }

    if (isExpired(record, this.hlc.getClockSource().now())) {
      return undefined;
    }

    return record.value;
  }

  /**
   * Returns the full record (including timestamp).
   * Useful for synchronization.
   */
  public getRecord(key: K): LWWRecord<V> | undefined {
    return this.data.get(key);
  }

  /**
   * Removes a key (creates a tombstone).
   */
  public remove(key: K): LWWRecord<V> {
    const timestamp = this.hlc.now();
    const tombstone: LWWRecord<V> = { value: null, timestamp };

    this.data.set(key, tombstone);
    this.merkleTree.update(String(key), tombstone);

    this.listeners.notify();
    return tombstone;
  }

  /**
   * Merges a record from a remote source.
   * Returns true if the local state was updated.
   */
  public merge(key: K, remoteRecord: LWWRecord<V>): boolean {
    // Update our clock to ensure causality for future events
    this.hlc.update(remoteRecord.timestamp);

    const localRecord = this.data.get(key);

    // LWW Logic:
    // 1. If no local record, accept remote.
    // 2. If remote is strictly greater than local, accept remote.
    // 3. If equal, we can arbitrarily choose (e.g. by NodeID) to ensure convergence,
    //    but HLC.compare handles nodeId tie-breaking already.

    if (!localRecord || HLC.compare(remoteRecord.timestamp, localRecord.timestamp) > 0) {
      this.data.set(key, remoteRecord);
      this.merkleTree.update(String(key), remoteRecord);

      this.listeners.notify();
      return true;
    }

    return false;
  }

  /**
   * Sets the server's record for a key unconditionally, whatever its
   * timestamp relative to the local one.
   *
   * The server orders writes to a key by its own clock, so a device whose
   * clock runs ahead holds local stamps that {@link merge} would let beat a
   * later server winner. The caller decides when the server's record is
   * authoritative for the key (no local write to it is pending) and hands it
   * here instead of to {@link merge}.
   *
   * Contract: the record replaces the key's record (a tombstone included),
   * its Merkle leaf is updated, the clock is advanced past the record's
   * timestamp, and listeners are notified only when the visible entry changed
   * (presence or value), so re-stamping an unchanged value does not re-render
   * subscribers.
   */
  public adopt(key: K, record: LWWRecord<V>): void {
    // Advance the clock first, as merge does: a strict-mode drift refusal
    // then leaves the map untouched.
    this.hlc.update(record.timestamp);
    const before = this.get(key);
    this.data.set(key, record);
    this.merkleTree.update(String(key), record);
    if (!valuesEqual(before, this.get(key))) {
      this.listeners.notify();
    }
  }

  /**
   * Drops a key's record (live or tombstone) and its Merkle leaf without
   * writing a tombstone.
   *
   * The server keeps no record and no leaf for a removed LWW key, so a
   * tombstone here would be a leaf the server does not have and the roots
   * would never match again (TG-LWW-001). Like {@link prune} and
   * {@link pruneExpired}, this is local housekeeping: it sends nothing and
   * does not touch the clock.
   *
   * @returns `true` if a record was present (listeners were notified once).
   */
  public forget(key: K): boolean {
    if (!this.data.delete(key)) {
      return false;
    }
    this.merkleTree.remove(String(key));
    this.listeners.notify();
    return true;
  }

  /**
   * Garbage Collection: Prunes tombstones older than the specified timestamp.
   * Only removes records that are tombstones (deleted) AND older than the threshold.
   *
   * @param olderThan The timestamp threshold. Tombstones older than this will be removed.
   * @returns The number of tombstones removed.
   */
  public prune(olderThan: Timestamp): K[] {
    const removedKeys: K[] = [];

    for (const [key, record] of this.data.entries()) {
      // Only prune tombstones (value === null)
      if (record.value === null) {
        // Check if timestamp is strictly older than the threshold
        // HLC.compare(a, b) returns < 0 if a < b
        if (HLC.compare(record.timestamp, olderThan) < 0) {
          this.data.delete(key);
          this.merkleTree.remove(String(key));
          removedKeys.push(key);
        }
      }
    }

    if (removedKeys.length > 0) {
      this.listeners.notify();
    }

    return removedKeys;
  }

  /**
   * Drops every live record whose TTL has run out, by the same predicate the
   * server's expiry sweep uses (TG-TTL-002): the sweep deletes such a key with
   * an ordinary REMOVE and the server then forgets its leaf, and LWW sync only
   * pulls, so a client that merely hid the record would keep the leaf and its
   * root would never match the server's again.
   *
   * Like {@link prune}, this is local housekeeping: no tombstone is written and
   * nothing is meant to be sent. Tombstones are left alone.
   *
   * @param skip Keys for which it returns true are kept (still hidden by `get`).
   * @returns The keys removed.
   */
  public pruneExpired(skip?: (key: K) => boolean): K[] {
    const now = this.hlc.getClockSource().now();
    const removedKeys: K[] = [];

    for (const [key, record] of this.data.entries()) {
      if (record.value !== null && isExpired(record, now) && !skip?.(key)) {
        this.data.delete(key);
        this.merkleTree.remove(String(key));
        removedKeys.push(key);
      }
    }

    if (removedKeys.length > 0) {
      this.listeners.notify();
    }

    return removedKeys;
  }

  /**
   * Clears all data and tombstones.
   * Resets the MerkleTree.
   */
  public clear(): void {
    this.data.clear();
    this.merkleTree = new MerkleTree();
    this.listeners.notify();
  }

  /**
   * Returns an iterator over all non-deleted entries.
   */
  public entries(): IterableIterator<[K, V]> {
    const iterator = this.data.entries();
    const clockSource = this.hlc.getClockSource();

    return {
      [Symbol.iterator]() {
        return this;
      },
      next: () => {
        let result = iterator.next();
        while (!result.done) {
          const [key, record] = result.value;
          if (record.value !== null) {
            if (isExpired(record, clockSource.now())) {
              result = iterator.next();
              continue;
            }
            return { value: [key, record.value], done: false };
          }
          result = iterator.next();
        }
        return { value: undefined, done: true };
      },
    };
  }

  /**
   * Returns all keys (including tombstones).
   */
  public allKeys(): IterableIterator<K> {
    return this.data.keys();
  }
}
