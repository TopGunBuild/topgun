import { ORMap } from '@topgunbuild/core';
import type { ORMapRecord } from '@topgunbuild/core';
import type { StorageMutation } from '../IStorageAdapter';
import { endsRestoreStep } from './engineStorage';
import type { StorageCalls } from './engineStorage';
import { logger } from './logger';
import { keyBelongsToLongerHeldName } from './mapName';
import {
  orMapKeyTombstonesBucketKey,
  orMapKeyTombstonesBucketKeys,
  orMapKeyTombstonesBucketOf,
  restoreOrMapKeyTombstones,
  serializeOrMapKeyTombstonesBucket,
} from './orMapKeyTombstones';
import { unrefTimer } from './unrefTimer';

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- the registry erases the key and value types of a map
type AnyORMap = ORMap<any, any>;

/**
 * One storage entry derived from an OR-Map: `t` its map-wide tombstone set, `b`
 * and a bucket id one attribution bucket, `k` and a map key that key's list of
 * records.
 */
export type Entry = string;
export const TOMBSTONES: Entry = 't';
export const bucketEntry = (key: string): Entry => `b${orMapKeyTombstonesBucketOf(key)}`;
export const listEntry = (key: string): Entry => `k${key}`;
/** The entries an add or a remove of one key touches. */
export const touchedEntries = (key: string, isRemove: boolean): Entry[] =>
  isRemove ? [listEntry(key), TOMBSTONES, bucketEntry(key)] : [listEntry(key)];
/** Every entry of a kind whose listing failed. No entry looks like it: a map key may be ''. */
const ALL_BUCKETS: Entry = 'B';
const ALL_LISTS: Entry = 'K';
/** The order entries are written in: a crash never leaves a removed record without its tombstone. */
const KINDS = 'tbk';

/** What this module reads of an op of the op log. */
export interface OrMapOp {
  mapName: string;
  opType: string;
  key: string;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the op log erases the value type
  orRecord?: ORMapRecord<any>;
  orTag?: string;
}

/** The tag an OR op adds or removes; `undefined` for any other op. */
function tagOf(op: OrMapOp): string | undefined {
  if (op.opType === 'OR_ADD') return op.orRecord?.tag;
  return op.opType === 'OR_REMOVE' ? op.orTag : undefined;
}

/**
 * Finds an OR-Map this device stored by one of its two meta entries: the existence
 * marker every write leaves, or the tombstone set (a store older than the marker).
 * The attribution buckets do not match, see `orMapKeyTombstonesBucketKey`.
 */
const STORED_ORMAP_RE = /^__sys__:(.+):(?:ormap|tombstones)$/;

export function storedOrMapNames(metaKeys: Iterable<string>): Set<string> {
  const names = new Set<string>();
  for (const metaKey of metaKeys) {
    const match = STORED_ORMAP_RE.exec(metaKey);
    if (match) names.add(match[1]);
  }
  return names;
}

const tombstonesKey = (mapName: string): string => `__sys__:${mapName}:tombstones`;

/** One listing of each store, shared by the maps opened in one step. */
export interface StoreListing {
  keys: Promise<string[]>;
  metaKeys: Promise<string[]>;
}

/** What one load read, by entry, for the check of the loaded ops at its end. */
type StoredEntries = Map<Entry, unknown>;

interface MapState {
  readonly name: string;
  readonly map: AnyORMap;
  /** The map loads or is being reset: no entry is written from it. */
  busy?: { kind: 'load' | 'reset'; ended: Promise<void>; end: () => void };
  /** Entries memory is ahead of, one Map per kind; the number tells a later change from the one written. */
  readonly owed: Array<Map<Entry, number>>;
  /** Entries whose read failed: memory lacks what they hold, so they are never written. */
  readonly unreadable: Set<Entry>;
  /** The running payment; it answers the entries it could not write. */
  paying?: Promise<ReadonlyMap<Entry, unknown>>;
  /** The highest covering epoch reported while the map was busy or owed something. */
  epoch: number;
  /** Tag and key of every change since the map's sync init was handed over. */
  since?: Map<string, string>;
  /** Ops the op log loaded while the map loads. */
  loadedOps: OrMapOp[];
  watch: ReturnType<typeof setTimeout> | null;
  reported: boolean;
}

export interface OrMapStorageConfig {
  storage: StorageCalls;
  /** Until then the engine reports the wait for the storage, once for all maps. */
  storageIsOpen: () => boolean;
  getMap: (mapName: string) => unknown;
  /** The OR ops of the map that are in the op log and have no verdict. */
  pendingOps: (mapName: string) => OrMapOp[];
  /** Stores the map's existence marker unless this session did. */
  ensureMarker: (mapName: string) => Promise<void>;
  /** Everything is stored that memory held when `epoch` was reported (TG-MRK-002). */
  onStored: (mapName: string, epoch: number) => void;
}

/**
 * The storage entries of the open OR-Maps (TG-SYNC-004 (g)).
 *
 * Memory is what is stored plus the ops not in it yet, so an entry may be written
 * only from a memory that holds what the entry holds: not while the map loads or is
 * being reset, and never when the entry could not be read. What a change could not
 * store at once is owed, and one function pays it.
 */
export class OrMapStorage {
  private static readonly LOAD_REPORT_MS = 30_000;
  private readonly states = new Map<string, MapState>();
  private changes = 0;

  constructor(private readonly config: OrMapStorageConfig) {}

  /** Lists both stores once, for the maps about to be opened. */
  list(): StoreListing {
    const { storage } = this.config;
    const listing = {
      keys: (async () => storage.getAllKeys())(),
      metaKeys: (async () => storage.getAllMetaKeys())(),
    };
    // Each load reports a failure when it comes to it; until then nobody waits.
    listing.keys.catch(() => undefined);
    listing.metaKeys.catch(() => undefined);
    return listing;
  }

  /** Loads a registered map. Call it in the step that registered it. */
  load(mapName: string, listing: StoreListing): void {
    const s = this.stateOf(mapName);
    if (!s) return;
    this.begin(s, 'load');
    this.watchLoad(s);
    void this.readStored(s, listing).then((stored) => {
      this.oweLacking(s, stored);
      if (s.watch) clearTimeout(s.watch);
      s.watch = null;
      this.end(s);
    });
  }

  /** Resolves when the load or reset of the map that runs now has ended; `undefined` when none runs. */
  busy(mapName: string): Promise<void> | undefined {
    return this.states.get(mapName)?.busy?.ended;
  }

  /**
   * The entries of a local write for its commit, with their current values. Build them
   * in the step that issues the commit. An entry that must not be written now is owed.
   */
  commitMutations(mapName: string, key: string, isRemove: boolean): StorageMutation[] {
    const s = this.stateOf(mapName);
    if (!s) return [];
    const carried: StorageMutation[] = [];
    for (const entry of touchedEntries(key, isRemove)) {
      if (s.busy || isUnreadable(s.unreadable, entry)) this.oweEntry(s, entry);
      else carried.push(this.valueOf(s, entry));
    }
    return carried;
  }

  /**
   * Applies an op to its map as it enters the op log. The effect of a write of this
   * session is there already unless a response or a reset took it back meanwhile. For an
   * op the op log loaded from storage it is the way in; what of it storage lacks is known
   * once the map's load has ended.
   */
  opEntered(op: OrMapOp, loaded: boolean): void {
    const s = this.stateOf(op.mapName);
    const tag = tagOf(op);
    if (!s || tag === undefined) return;
    s.since?.set(tag, op.key);
    const changed = this.apply(s, op, tag);
    if (loaded && s.busy?.kind === 'load') s.loadedOps.push(op);
    else for (const entry of changed) this.oweEntry(s, entry);
    void this.pay(s);
  }

  /** Notes a change the server's answer to the sync init may not know. */
  note(mapName: string, tag: string | undefined, key: string): void {
    if (tag !== undefined) this.states.get(mapName)?.since?.set(tag, key);
  }

  /** Begins the note in the step that hands the map's sync init to the transport. */
  beginNote(mapName: string): void {
    const s = this.stateOf(mapName);
    if (s) s.since = this.pendingTags(mapName);
  }

  endNote(mapName: string): void {
    const s = this.states.get(mapName);
    if (s && s.busy?.kind !== 'reset') s.since = undefined;
  }

  /**
   * Names entries a change of the map touches; the change is in memory by the time they
   * are paid. Name them before a change that calls the map's listeners, which may throw.
   */
  owe(mapName: string, entries: Iterable<Entry>): void {
    const s = this.stateOf(mapName);
    if (s) for (const entry of entries) this.oweEntry(s, entry);
  }

  /**
   * Pays what the map owes and rejects if one of `entries` could not be written. While
   * the map is busy it returns at once: no sync handler waits for a load or a reset.
   */
  async paid(mapName: string, entries: Iterable<Entry>): Promise<void> {
    const s = this.stateOf(mapName);
    const failed = s && (await this.pay(s));
    if (!failed) return;
    for (const entry of entries) if (failed.has(entry)) throw failed.get(entry);
  }

  /** Whether `epoch` has to wait: the map is busy or memory is ahead of storage (TG-MRK-002). */
  holdsEpoch(mapName: string, epoch: number): boolean {
    const s = this.stateOf(mapName);
    if (!s || !(s.busy || owes(s))) return false;
    s.epoch = Math.max(s.epoch, epoch);
    return true;
  }

  /** A waiting epoch and a note belong to their connection; a reset that runs needs its note. */
  connectionLost(): void {
    for (const s of this.states.values()) {
      s.epoch = 0;
      this.endNote(s.name);
    }
  }

  /**
   * Replaces the stored map by what the server's answer to the last sync init cannot
   * know: the changes noted since, and the pending ops. If a call rejects, memory stays
   * whole and the entries removed so far are owed.
   *
   * A name with no open map has its entries removed and nothing else.
   */
  async reset(mapName: string): Promise<void> {
    const s = this.stateOf(mapName);
    if (!s) return this.removeStored(mapName, new Set(), [], () => []);
    while (s.busy) await s.busy.ended;
    this.begin(s, 'reset');
    s.epoch = 0;
    s.since ??= new Map();
    const removed: Entry[] = [];
    const kept = () => new Map([...(s.since ?? []), ...this.pendingTags(mapName)]);
    try {
      // The listing below must show what a running payment writes.
      await s.paying;
      await this.removeStored(mapName, s.unreadable, removed, () =>
        [...kept().keys()].filter((tag) => s.map.isTombstoned(tag)),
      );
      for (const kind of s.owed) kind.clear();
      this.quietly(s, () => s.map.retain(kept()));
      this.oweAll(s);
    } catch (err) {
      for (const entry of removed) this.oweEntry(s, entry);
      throw err;
    } finally {
      s.since = undefined;
      this.end(s);
    }
  }

  /** Starts the line that reports a load without an end, for every map that loads. */
  watchLoads(): void {
    for (const s of this.states.values()) this.watchLoad(s);
  }

  stopWatches(): void {
    for (const s of this.states.values()) {
      if (s.watch) clearTimeout(s.watch);
      s.watch = null;
    }
  }

  private stateOf(mapName: string): MapState | undefined {
    const map = this.config.getMap(mapName);
    if (!(map instanceof ORMap)) return undefined;
    let s = this.states.get(mapName);
    if (s?.map !== map) {
      s = {
        name: mapName,
        map,
        owed: [new Map(), new Map(), new Map()],
        unreadable: new Set(),
        epoch: 0,
        loadedOps: [],
        watch: null,
        reported: false,
      };
      this.states.set(mapName, s);
    }
    return s;
  }

  private begin(s: MapState, kind: 'load' | 'reset'): void {
    let end!: () => void;
    const ended = new Promise<void>((resolve) => (end = resolve));
    s.busy = { kind, ended, end };
  }

  private end(s: MapState): void {
    const busy = s.busy;
    s.busy = undefined;
    busy?.end();
    void this.pay(s);
    this.settle(s);
  }

  private settle(s: MapState): void {
    if (s.epoch === 0 || s.busy || owes(s)) return;
    const epoch = s.epoch;
    s.epoch = 0;
    this.config.onStored(s.name, epoch);
  }

  private watchLoad(s: MapState): void {
    if (!this.config.storageIsOpen()) return;
    if (s.busy?.kind !== 'load' || s.watch || s.reported) return;
    s.watch = unrefTimer(
      setTimeout(() => {
        s.watch = null;
        s.reported = true;
        logger.error(
          { mapName: s.name, waitedMs: OrMapStorage.LOAD_REPORT_MS },
          'The storage has not answered the load of an OR-Map; the map is not synced and its changes are not stored with it until it does',
        );
      }, OrMapStorage.LOAD_REPORT_MS),
    );
  }

  private oweEntry(s: MapState, entry: Entry): void {
    s.owed[KINDS.indexOf(entry[0])].set(entry, ++this.changes);
  }

  private oweAll(s: MapState): void {
    const { items, tombstones, keyTombstones } = s.map.getSnapshot();
    for (const key of items.keys()) this.oweEntry(s, listEntry(String(key)));
    if (tombstones.size > 0) this.oweEntry(s, TOMBSTONES);
    for (const key of keyTombstones.keys()) this.oweEntry(s, bucketEntry(String(key)));
  }

  private nextPayable(s: MapState, failed: ReadonlyMap<Entry, unknown>): Entry | undefined {
    if (s.busy || this.config.getMap(s.name) !== s.map) return undefined;
    for (const kind of s.owed) {
      for (const entry of kind.keys()) {
        if (!failed.has(entry) && !isUnreadable(s.unreadable, entry)) return entry;
      }
    }
    return undefined;
  }

  /** The one writer of owed entries, one run per map. Never rejects: it answers what failed. */
  private pay(s: MapState): Promise<ReadonlyMap<Entry, unknown>> {
    if (!s.paying) {
      const failed = new Map<Entry, unknown>();
      if (this.nextPayable(s, failed) === undefined) return Promise.resolve(failed);
      s.paying = this.payOwed(s, failed);
    }
    return s.paying;
  }

  private async payOwed(
    s: MapState,
    failed: Map<Entry, unknown>,
  ): Promise<ReadonlyMap<Entry, unknown>> {
    try {
      // First, so that a crash never leaves entries of a map nothing announces.
      await (async () => this.config.ensureMarker(s.name))();
    } catch (err) {
      logger.error({ mapName: s.name, err }, 'Failed to store the existence marker of an OR-Map');
      for (const kind of s.owed) for (const entry of kind.keys()) failed.set(entry, err);
    }
    let entry: Entry | undefined;
    while ((entry = this.nextPayable(s, failed)) !== undefined) {
      const kind = s.owed[KINDS.indexOf(entry[0])];
      const change = kind.get(entry);
      try {
        await this.write(this.valueOf(s, entry));
        // Changed while it was written: owed anew.
        if (kind.get(entry) === change) kind.delete(entry);
      } catch (err) {
        logger.error(
          { mapName: s.name, entry, err },
          'Failed to store an entry of an OR-Map; it is tried again with the next change of the map',
        );
        if (kind.get(entry) === change) failed.set(entry, err);
      }
    }
    // In the step of the last look at the debt, so a later change starts the next run.
    s.paying = undefined;
    this.settle(s);
    return failed;
  }

  private write(entry: StorageMutation): Promise<void> {
    const { storage } = this.config;
    if (entry.store === 'meta') return storage.setMeta(entry.key, entry.value);
    return entry.type === 'put' ? storage.put(entry.key, entry.value) : storage.remove(entry.key);
  }

  /** The current value of an entry. Call it in the step of the storage call that writes it. */
  private valueOf(s: MapState, entry: Entry): StorageMutation {
    const { name, map } = s;
    const id = entry.slice(1);
    if (entry === TOMBSTONES) {
      return { store: 'meta', type: 'put', key: tombstonesKey(name), value: map.getTombstones() };
    }
    if (entry[0] === 'b') {
      return {
        store: 'meta',
        type: 'put',
        key: orMapKeyTombstonesBucketKey(name, id),
        value: serializeOrMapKeyTombstonesBucket(map, id),
      };
    }
    const value = keyForms(id).flatMap((key) => map.getRecords(key));
    return { store: 'kv', type: value.length > 0 ? 'put' : 'remove', key: `${name}:${id}`, value };
  }

  /** Puts the effect of an op into memory where it is missing, and names the entries that changed. */
  private apply(s: MapState, op: OrMapOp, tag: string): Entry[] {
    const { map } = s;
    const isLive = map.isLive(tag);
    if (op.opType === 'OR_ADD') {
      if (isLive || map.isTombstoned(tag)) return [];
      this.quietly(s, () => map.apply(op.key, op.orRecord as ORMapRecord<unknown>));
      return [listEntry(op.key)];
    }
    // The attribution is looked at for itself: a response can replace it and leave the
    // tombstone, and the key's Merkle leaf would then lack the remove (TG-MRK-001).
    const { keyTombstones } = map.getSnapshot();
    const isAttributed = keyForms(op.key).some((key) => keyTombstones.get(key)?.has(tag));
    const changed: Entry[] = [];
    if (!map.isTombstoned(tag)) changed.push(TOMBSTONES);
    if (!isAttributed) changed.push(bucketEntry(op.key));
    if (isLive) changed.push(listEntry(op.key));
    if (changed.length > 0) this.quietly(s, () => map.applyTombstone(tag, op.key));
    return changed;
  }

  /** Owes, at the end of a load, the entries that were stored without the effect of a loaded op. */
  private oweLacking(s: MapState, stored: StoredEntries): void {
    // Built once per list, set and attributed key: many ops can name one of them.
    const tagSets = new Map<string, Set<unknown>>();
    const tagsOf = (entry: Entry, key = ''): Set<unknown> => {
      const id = entry[0] === 'b' ? `b${key}` : entry;
      let tags = tagSets.get(id);
      if (!tags) {
        tags = new Set(storedTags(entry, stored.get(entry), key));
        tagSets.set(id, tags);
      }
      return tags;
    };
    for (const op of s.loadedOps) {
      const tag = tagOf(op) as string;
      const list = listEntry(op.key);
      const isListed = tagsOf(list).has(tag);
      if (op.opType === 'OR_ADD') {
        if (!isListed && !s.map.isTombstoned(tag)) this.oweEntry(s, list);
        continue;
      }
      if (isListed) this.oweEntry(s, list);
      if (!tagsOf(TOMBSTONES).has(tag)) this.oweEntry(s, TOMBSTONES);
      const bucket = bucketEntry(op.key);
      if (!tagsOf(bucket, op.key).has(tag)) this.oweEntry(s, bucket);
    }
    s.loadedOps = [];
  }

  private async readStored(s: MapState, listing: StoreListing): Promise<StoredEntries> {
    const { storage } = this.config;
    const { name, map } = s;
    const read = <T>(entry: Entry, storageKey: string, call: () => Promise<T>) =>
      this.read(name, entry, storageKey, s.unreadable, call);
    const stored: StoredEntries = new Map();

    // Everything that suppresses a tag comes before the records, so that none is shown
    // and then taken back. The map-wide set names no keys: a store written before the
    // attribution existed has tombstones that belong to no key's Merkle leaf.
    const setKey = tombstonesKey(name);
    const tombstones = await read(TOMBSTONES, setKey, () => storage.getMeta(setKey));
    stored.set(TOMBSTONES, tombstones);
    const metaKeys = (await read(ALL_BUCKETS, '(the meta keys)', () => listing.metaKeys)) ?? [];
    const buckets = await Promise.all(
      orMapKeyTombstonesBucketKeys(name, metaKeys).map(async (bucketKey) => {
        const entry = `b${bucketKey.slice(-2)}`;
        const bucket = await read(entry, bucketKey, () => storage.getMeta(bucketKey));
        stored.set(entry, bucket);
        return bucket;
      }),
    );
    map.together(() => {
      if (Array.isArray(tombstones)) {
        for (const tag of tombstones) {
          if (typeof tag === 'string') this.quietly(s, () => map.applyTombstone(tag));
        }
      }
      this.quietly(s, () => restoreOrMapKeyTombstones(map, buckets));
    });

    const longerNames = storedOrMapNames(metaKeys);
    let unshown: Array<[string, unknown[]]> = [];
    let listsRead = 0;
    const show = () => {
      map.together(() => {
        for (const [key, list] of unshown) {
          for (const record of list as ORMapRecord<unknown>[]) {
            if (tagIn(record) !== undefined) this.quietly(s, () => map.apply(key, record));
          }
        }
      });
      unshown = [];
    };
    for (const storageKey of (await read(ALL_LISTS, '(the keys)', () => listing.keys)) ?? []) {
      const key = keyOf(name, storageKey, longerNames);
      if (key === undefined) continue;
      const list = await read(listEntry(key), storageKey, () => storage.get(storageKey));
      if (!Array.isArray(list)) continue;
      stored.set(listEntry(key), list);
      unshown.push([key, list]);
      if (endsRestoreStep(++listsRead)) show();
    }
    show();
    return stored;
  }

  /**
   * Removes the map's stored lists, found by listing the store because memory need not
   * know them all, and empties its attribution and its tombstone set: the meta store has
   * no delete. An entry whose read rejects is left and stays unreadable; one that can be
   * read again no longer is.
   */
  private async removeStored(
    mapName: string,
    unreadable: Set<Entry>,
    removed: Entry[],
    keptTombstones: () => string[],
  ): Promise<void> {
    const { storage } = this.config;
    const { keys, metaKeys } = this.list();
    const names = storedOrMapNames(await metaKeys);
    const failed = new Set<Entry>();
    const read = (entry: Entry, storageKey: string, call: () => Promise<unknown>) =>
      this.read(mapName, entry, storageKey, failed, call);
    const replace = async (entry: Entry, metaKey: string, by: () => string[]): Promise<void> => {
      // Emptying needs no read, so only an entry that could not be read is read again.
      if (isUnreadable(unreadable, entry)) {
        await read(entry, metaKey, () => storage.getMeta(metaKey));
        if (failed.has(entry)) return;
      }
      removed.push(entry);
      await storage.setMeta(metaKey, by());
    };

    // The tombstone set goes last: a crash on the way must not leave a list whose
    // removed records nothing suppresses.
    for (const bucketKey of orMapKeyTombstonesBucketKeys(mapName, await metaKeys)) {
      await replace(`b${bucketKey.slice(-2)}`, bucketKey, () => []);
    }
    for (const storageKey of await keys) {
      const key = keyOf(mapName, storageKey, names);
      if (key === undefined) continue;
      const entry = listEntry(key);
      const value = await read(entry, storageKey, () => storage.get(storageKey));
      // Anything but a list is another map's record: the same name used as an LWW map.
      if (!Array.isArray(value)) continue;
      removed.push(entry);
      await storage.remove(storageKey);
    }
    // It is replaced by the tombstones that stay, not emptied: it can hold the only stored
    // copy of the one that keeps a pending add removed. A list of records that cannot be
    // read stays, and then the set has to stay with it.
    const setKey = tombstonesKey(mapName);
    if ([...failed].some((entry) => entry[0] === 'k')) failed.add(TOMBSTONES);
    else if ((await metaKeys).includes(setKey)) await replace(TOMBSTONES, setKey, keptTombstones);

    unreadable.clear();
    for (const entry of failed) unreadable.add(entry);
  }

  /** One stored entry; a read that rejects is logged, and the entry added to `failed`. */
  private async read<T>(
    mapName: string,
    entry: Entry,
    storageKey: string,
    failed: Set<Entry>,
    call: () => Promise<T>,
  ): Promise<T | undefined> {
    try {
      return await call();
    } catch (err) {
      failed.add(entry);
      logger.error(
        { mapName, storageKey, err },
        'Could not read a stored entry of an OR-Map; it is not shown, and it is left as it is in this session',
      );
      return undefined;
    }
  }

  private pendingTags(mapName: string): Map<string, string> {
    const tags = new Map<string, string>();
    for (const op of this.config.pendingOps(mapName)) {
      const tag = tagOf(op);
      if (tag !== undefined) tags.set(tag, op.key);
    }
    return tags;
  }

  /** A listener of the map that throws must not end a load, a reset or the op log's start. */
  private quietly(s: MapState, change: () => void): void {
    try {
      change();
    } catch (err) {
      logger.error(
        { mapName: s.name, err },
        'A listener of an OR-Map threw, or a stored record is malformed',
      );
    }
  }
}

function owes(s: MapState): boolean {
  return s.owed.some((kind) => kind.size > 0);
}

function isUnreadable(unreadable: ReadonlySet<Entry>, entry: Entry): boolean {
  return unreadable.has(entry) || unreadable.has(entry[0].toUpperCase());
}

/**
 * The map key `storageKey` holds for `mapName`, or `undefined` if it belongs to another
 * map: the flat key scheme is not injective for legacy names with a colon.
 */
function keyOf(mapName: string, storageKey: string, names: Set<string>): string | undefined {
  if (!storageKey.startsWith(`${mapName}:`)) return undefined;
  const key = storageKey.slice(mapName.length + 1);
  return keyBelongsToLongerHeldName(mapName, key, names) ? undefined : key;
}

const KEYWORD_KEYS: unknown[] = [true, false, null, undefined];

/**
 * The keys of a map that are stored under one text. A key given as a number, a boolean
 * or a bigint is stored under its text and loaded as a string, so each of them can hold
 * records of one list.
 */
function keyForms(key: string): unknown[] {
  const forms: unknown[] = [key, ...KEYWORD_KEYS.filter((form) => String(form) === key)];
  if (String(Number(key)) === key) forms.push(Number(key));
  // A runtime without BigInt has no such key.
  if (typeof BigInt === 'function' && /^-?\d+$/.test(key) && String(BigInt(key)) === key) {
    forms.push(BigInt(key));
  }
  return forms;
}

/** The tag of a stored record; `undefined` if the value is no record. */
function tagIn(record: unknown): string | undefined {
  const { tag, timestamp } = (record ?? {}) as Partial<ORMapRecord<unknown>>;
  return typeof tag === 'string' && timestamp ? tag : undefined;
}

/** The tags in the stored content of an entry; for a bucket those attributed to `key`. */
function storedTags(entry: Entry, content: unknown, key: string): unknown[] {
  if (!Array.isArray(content)) return [];
  if (entry === TOMBSTONES) return content;
  if (entry[0] === 'k') return content.map(tagIn);
  return content.flatMap((pair) =>
    Array.isArray(pair) && pair[0] === key && Array.isArray(pair[1]) ? pair[1] : [],
  );
}
