/**
 * The stored state of OR-Maps against a model of the server, over seeded random
 * schedules (TG-SYNC-004 (g), TG-MRK-002). A schedule interleaves local adds and
 * removes, the end and the failure of every storage call, server events, acks,
 * refusals, resends, walks served from a snapshot as old as the sync init, full
 * resyncs, lost connections, tombstones pruned while the device was away, and crashes
 * at any moment. The client is the real one; its clock is ahead of the server's,
 * behind it, or with it.
 *
 * What must hold is read off the schedule, the disk and the server, never asked of the
 * module under test:
 *  - after every step, a stored record or tombstone is gone only if someone removed it
 *    or a full resync runs;
 *  - after every restart, the effect of every stored op is there;
 *  - at every CLIENT_APPLY_ACK, storage holds every tombstone the server has up to it;
 *  - whenever everything has settled on a sound connection, the device shows what the
 *    server holds, storage holds the same, and a restart shows it again;
 *  - at the end, what nobody removed is there and nothing removed is, except a value
 *    whose tombstone the server had pruned when its add arrived (TG-OR-009): on a device
 *    that was forgotten before it confirmed the tombstone; or an add that arrived for
 *    the first time only then, if a full resync took the tombstone from the device
 *    before a walk could hand it back. Those are counted.
 *
 * A failure names its seed and prints its steps.
 */
import type { ORMap, ORMapRecord } from '@topgunbuild/core';
import { TopGunClient } from '../TopGunClient';
import { logger } from '../utils/logger';
import { Disk, ServerModel, Storage, Wire, settle } from './helpers/orMapHarness';
import type { Frame, StorageCall } from './helpers/orMapHarness';

jest.mock('../connection/NullConnectionProvider', () => ({
  get NullConnectionProvider() {
    return jest.requireActual('./helpers/orMapHarness').Wire;
  },
}));

const SEEDS = Number(process.env.OR_MODEL_SEEDS ?? 1_500);
const STEPS = 70;
const MAPS = ['m', 'n'];
const KEYS = ['a', 'b', 'c'];

function mulberry32(seed: number): () => number {
  let a = seed;
  return () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

interface HeldCall {
  call: StorageCall;
  end: (err?: Error) => void;
}

class Schedule {
  readonly trace: string[] = [];
  readonly counts = { resyncs: 0, acks: 0, crashes: 0, skippedReplays: 0 };
  private readonly random: () => number;
  private readonly disk = new Disk();
  private readonly server: ServerModel;
  /** The adds the server or the disk has held, by tag, and the tags removed for certain. */
  private readonly added = new Map<string, string>();
  private readonly removed = new Set<string>();
  /** Tags a local `remove` took; its commit may still fail. */
  private readonly removing = new Set<string>();

  // --- the device ---
  private client!: TopGunClient;
  private storage!: Storage;
  private wire!: Wire;
  private held: HeldCall[] = [];
  private isStorageFree = false;
  private readonly open = new Map<string, ORMap<string, string>>();
  private sessions = 0;
  private values = 0;
  /**
   * A storage call of this session failed: an entry that was not read stays as it was,
   * and one that was not written waits for the next change of its map.
   */
  private hasFailed = false;
  private sendFailure: Error | undefined;

  // --- the connection ---
  private isOnline = false;
  private taken = 0;
  private toClient: Frame[] = [];
  /**
   * Answers the server has read its state for and not sent yet: requests of one
   * connection run side by side, so acks and events overtake them.
   */
  private answers: Frame[] = [];
  /** The ops this session holds, until a full resync drops what came before its init. */
  private readonly effects = new Map<string, Frame>();
  /** Ids of ops this session was told are accepted, and of those a full resync dropped. */
  private readonly accepted = new Set<string>();
  private readonly dropped = new Set<string>();
  private firstKnownRow = 0;
  /** The first row id of this session. */
  private bootRow = 0;
  /** The device's delivered cursor on the server; tombstones up to it may be pruned. */
  private cursor = 0;
  private isForgotten = false;
  /** Adds the server applied after it had pruned their tombstone, and before a full resync. */
  private readonly droppedLate = new Set<string>();
  /** The maps this connection synced; one opened after the sync start waits for the next. */
  private readonly synced = new Set<string>();
  /** The maps a full resync may run on; read by the check that follows a step. */
  private readonly resetting = new Set<string>();
  private isResetOver = false;
  /** Nothing failed on this connection that keeps it from converging. */
  private isSound = true;

  constructor(
    readonly seed: number,
    private readonly hasFailures = seed % 2 === 1,
  ) {
    this.random = mulberry32(seed);
    const offset = [0, -5_000, 5_000][seed % 3];
    this.server = new ServerModel(() => Date.now() + offset);
    for (const name of MAPS) {
      for (const key of KEYS) if (this.chance(0.5)) this.foreignAdd(name, key);
    }
  }

  private chance = (p: number) => this.random() < p;
  private pick = <T>(from: T[]): T => from[Math.floor(this.random() * from.length)];
  private log = (step: string) => void this.trace.push(step);
  private fail(what: string): never {
    throw new Error(`seed ${this.seed}: ${what}\n  ${this.trace.join('\n  ')}`);
  }

  async run(): Promise<void> {
    await this.boot();
    for (let i = 0; i < STEPS; i++) {
      const before = this.stored();
      await this.step();
      this.checkNothingVanished(before);
      if (this.sendFailure) throw this.sendFailure;
      if (this.isResetOver) this.resetting.clear();
      this.isResetOver = false;
    }
    await this.finish();
    await this.client.close();
    this.counts.skippedReplays = this.server.skippedPruned.size;
  }

  private async step(): Promise<void> {
    const roll = this.random();
    if (roll < 0.14) this.localAdd();
    else if (roll < 0.21) this.localRemove();
    else if (roll < 0.26) await this.comeBack();
    else if (roll < 0.51) this.endStorageCall();
    else if (roll < 0.63) this.serverHandles();
    else if (roll < 0.76) await this.deliver();
    else if (roll < 0.82) this.foreignChange();
    else if (roll < 0.87) this.toggleConnection();
    else if (roll < 0.9) this.forget();
    else if (roll < 0.92) await this.elapse();
    else if (roll < 0.95) await this.crash();
    else if (roll < 0.97) await this.settleAll();
    else this.openMap();
    await settle(1);
  }

  // --- the device ---

  private async boot(): Promise<void> {
    this.sessions++;
    this.bootRow = this.disk.nextId;
    this.effects.clear();
    this.accepted.clear();
    this.dropped.clear();
    this.firstKnownRow = 0;
    this.hold(this.stored().ops);
    this.hasFailed = false;
    this.held = [];
    this.open.clear();
    this.storage = new Storage(this.disk);
    this.storage.gate = (call) => {
      if (this.isStorageFree) return;
      return new Promise<void>((resolve, reject) => {
        this.held.push({ call, end: (err) => (err ? reject(err) : resolve()) });
      });
    };
    this.wire = new Wire();
    this.wire.onSend = (frame) => {
      try {
        if (frame.type === 'CLIENT_APPLY_ACK') this.checkAck(frame.cursor);
        if (frame.type === 'ORMAP_SYNC_INIT') this.checkInit(frame.mapName);
      } catch (err) {
        // The client takes a throw here for a refused send; the step reports it.
        this.sendFailure ??= err as Error;
      }
      const isBatch = frame.type === 'OP_BATCH' && frame.payload.ops.length > 0;
      if (isBatch && !this.isStorageFree && this.chance(0.15)) {
        this.log('the transport refuses a batch');
        throw new Error('the buffer is full');
      }
    };
    Wire.next = this.wire;
    this.client = new TopGunClient({ nodeId: `device-${this.sessions}`, storage: this.storage });
    if (this.chance(0.6)) this.openMap();
    await settle(1);
  }

  private openMap(name = this.pick(MAPS)): void {
    if (this.open.has(name)) return;
    this.log(`open ${name}`);
    this.open.set(name, this.client.getORMap<string, string>(name));
  }

  private localAdd(): void {
    const name = this.pick(MAPS);
    const map = this.open.get(name);
    if (!map) return;
    const key = this.pick(KEYS);
    const { tag } = map.add(key, `mine${++this.values}`);
    this.log(`add ${name}/${key} mine${this.values} ${tag}`);
  }

  private localRemove(): void {
    const name = this.pick(MAPS);
    const map = this.open.get(name);
    const key = this.pick(KEYS);
    const shown = map?.get(key) ?? [];
    if (!map || shown.length === 0) return;
    const value = this.pick(shown);
    for (const tag of map.remove(key, value)) this.removing.add(tag);
    this.log(`remove ${name}/${key} ${value}`);
  }

  private endStorageCall(): void {
    if (this.held.length === 0) return;
    const [{ call, end }] = this.held.splice(Math.floor(this.random() * this.held.length), 1);
    const isDelete = call.op === 'deleteOps';
    const fails = this.hasFailures && !isDelete && this.chance(0.08);
    if (fails) this.isSound = !(this.hasFailed = true);
    if (fails && call.op === 'getPendingOps') {
      // The rows of earlier sessions stay stored, and unknown to this one.
      this.effects.clear();
      this.firstKnownRow = this.bootRow;
    }
    this.log(`${call.op} ${call.key} ${fails ? 'fails' : 'ends'}`);
    end(fails ? new Error('the storage failed') : undefined);
  }

  private async crash(): Promise<void> {
    this.log('crash');
    this.counts.crashes++;
    this.storage.cut();
    this.disconnect();
    await this.client.close();
    this.isResetOver = true;
    await this.boot();
    if (this.chance(0.5)) await this.checkRestart();
  }

  // --- the server ---

  private foreignAdd(name: string, key: string): void {
    const record = this.server.record(`theirs${++this.values}`);
    this.server.map(name).apply(key, record);
    this.added.set(record.tag, `${name}/${key} ${record.value}`);
    this.log(`theirs: add ${name}/${key} ${record.value} ${record.tag}`);
    this.broadcast({ mapName: name, eventType: 'OR_ADD', key, orRecord: record });
  }

  private foreignChange(): void {
    const name = this.pick(MAPS);
    const key = this.pick(KEYS);
    const records = this.server.map(name).getRecords(key);
    if (records.length === 0 || this.chance(0.5)) return this.foreignAdd(name, key);
    const { tag, value } = this.pick(records);
    this.log(`theirs: remove ${name}/${key} ${value}`);
    this.server.tombstone(name, key, tag);
    this.removed.add(tag);
    this.broadcast({ mapName: name, eventType: 'OR_REMOVE', key, orTag: tag });
  }

  private broadcast(payload: Frame): void {
    if (this.isOnline) this.toClient.push({ type: 'SERVER_EVENT', payload });
  }

  /** While the device is away: it is forgotten, and no tombstone waits for it any more. */
  private forget(): void {
    if (this.isOnline) return;
    this.log('the device is forgotten, the tombstones are pruned');
    this.isForgotten = true;
    this.prune(Infinity);
  }

  private prune(upTo: number): void {
    for (const [tag, { mapName, epoch }] of [...this.server.tombstoneEpochs]) {
      if (epoch <= upTo) this.server.prune(mapName, tag, epoch > this.cursor);
    }
  }

  private toggleConnection(): void {
    if (this.isOnline) return this.disconnect();
    this.log('connect');
    this.isOnline = true;
    this.isSound = true;
    this.taken = this.wire.sent.length;
    this.toClient = [];
    this.answers = [];
    this.synced.clear();
    this.server.newConnection();
    this.wire.admit();
  }

  private disconnect(): void {
    if (!this.isOnline) return;
    this.log('the connection is lost');
    this.isOnline = false;
    this.toClient = [];
    this.answers = [];
    this.wire.lose();
  }

  /** The server handles one of the oldest frames: those of one connection run side by side. */
  private serverHandles(): void {
    if (!this.isOnline) return;
    if (this.answers.length > 0 && this.chance(0.4)) {
      this.toClient.push(this.answers.shift());
      return;
    }
    if (this.taken >= this.wire.sent.length) return;
    const at =
      this.taken + Math.floor(this.random() * Math.min(3, this.wire.sent.length - this.taken));
    const [frame] = this.wire.sent.splice(at, 1);
    this.wire.sent.splice(this.taken++, 0, frame);
    if (frame.type !== 'OP_BATCH' || frame.payload.ops.length > 0) {
      this.log(`the server handles ${frame.type} ${JSON.stringify(summary(frame))}`);
    }
    switch (frame.type) {
      case 'OP_BATCH':
        return this.handleOps(frame.payload.ops);
      case 'ORMAP_SYNC_INIT': {
        const isBehind = this.isForgotten || frame.claimedEpoch < this.cursor;
        this.synced.add(frame.mapName);
        this.answers.push(this.server.init(frame, isBehind));
        return;
      }
      case 'ORMAP_MERKLE_REQ_BUCKET': {
        const answer = this.server.walk(frame);
        if (answer) this.answers.push(answer);
        return;
      }
      case 'ORMAP_PUSH_DIFF':
        if (!this.isForgotten) {
          this.countPushedBack(frame);
          this.server.push(frame);
        }
        return;
      case 'CLIENT_APPLY_ACK':
        this.cursor = Math.max(this.cursor, frame.cursor);
        this.isForgotten = false;
        if (this.chance(0.5)) this.prune(this.cursor);
    }
  }

  /**
   * A walk can push the value of a pending add before the resend that the server would
   * skip: the same residue as the skipped replay, and only for an op still stored here.
   */
  private countPushedBack({ payload: { entries } }: Frame): void {
    const pending = new Set(this.stored().ops.map((op) => op.orRecord?.tag));
    for (const { tag } of entries.flatMap((entry: Frame) => entry.records)) {
      if (this.server.forgotten.has(tag) && pending.has(tag)) this.server.skippedPruned.add(tag);
    }
  }

  private handleOps(ops: Frame[]): void {
    if (ops.length === 0) return;
    if (!this.isStorageFree && this.chance(0.1)) {
      for (const { id } of ops) {
        this.toClient.push({
          type: 'OP_REJECTED',
          payload: { opId: id, reason: 'busy', code: 500, permanent: false },
        });
      }
      return;
    }
    this.stand(ops);
    for (const op of ops) this.server.apply(op);
    this.toClient.push({
      type: 'OP_ACK',
      payload: {
        lastId: ops[ops.length - 1].id,
        results: ops.map(({ id }) => ({ opId: id, success: true, achievedLevel: 'APPLIED' })),
      },
    });
  }

  private async deliver(): Promise<void> {
    const frame = this.toClient.shift();
    if (!frame) return;
    this.log(`delivered: ${frame.type} ${JSON.stringify(summary(frame))}`);
    if (frame.type === 'OP_ACK') {
      for (const { opId } of frame.payload.results) this.accepted.add(opId);
    }
    if (frame.payload?.fullResync) {
      this.counts.resyncs++;
      this.resetting.add(frame.payload.mapName);
      for (const tag of this.server.appliedLate) this.droppedLate.add(tag);
      for (const [id, op] of this.effects) {
        // A pending one stays; an acknowledged one is in the snapshot or was noted, and
        // its row can still wait for its delete.
        if (op.mapName !== frame.payload.mapName || !this.accepted.has(String(op.id))) continue;
        this.effects.delete(id);
        this.dropped.add(id);
      }
    }
    this.wire.say(frame);
    if (frame.type === 'ORMAP_SYNC_RESP_LEAF' && !this.isStorageFree && this.chance(0.25)) {
      // While what it brought is being stored.
      await settle(1);
      this.disconnect();
      if (this.chance(0.5)) this.toggleConnection();
    }
  }

  /**
   * The device comes back to changes it missed, and the network is quicker than its
   * writes: only what the storage reads is answered, so the leaves of the walk arrive
   * while what they bring still waits to be stored.
   */
  private async comeBack(): Promise<void> {
    this.disconnect();
    this.foreignChange();
    this.foreignChange();
    this.toggleConnection();
    for (let i = 0; i < 40 && this.isOnline; i++) {
      for (const read of this.held.filter(({ call }) => call.op.startsWith('get'))) {
        this.held.splice(this.held.indexOf(read), 1);
        read.end();
      }
      this.serverHandles();
      await this.deliver();
      await settle(1);
    }
  }

  private async elapse(): Promise<void> {
    this.log('time passes');
    await jest.advanceTimersByTimeAsync(11_000);
  }

  // --- what must hold ---

  /** Tags stored in lists, tags stored as tombstones, tags of stored ops. */
  private stored() {
    const listed = new Map<string, string>();
    const dead = new Map<string, string>();
    const sets = new Map<string, string>();
    for (const [storageKey, list] of this.disk.kv) {
      for (const { tag } of list as ORMapRecord<string>[])
        listed.set(tag, storageKey.split(':')[0]);
    }
    for (const [metaKey, value] of this.disk.meta) {
      const [, name, kind] = metaKey.split(':');
      if (kind === 'tombstones') {
        for (const tag of value as string[]) {
          dead.set(tag, name);
          sets.set(tag, name);
        }
      }
      if (kind === 'keyTombstones') {
        for (const [, tags] of value as Array<[string, string[]]>) {
          for (const tag of tags) dead.set(tag, name);
        }
      }
    }
    const ops = [...this.disk.rows.values()] as Frame[];
    return { listed, dead, sets, ops };
  }

  /** These ops were committed: what they say holds from now on. */
  private stand(ops: Frame[]): void {
    for (const op of ops) {
      if (op.opType === 'OR_REMOVE') this.removed.add(op.orTag);
      else this.added.set(op.orRecord.tag, `${op.mapName}/${op.key} ${op.orRecord.value}`);
    }
  }

  private checkNothingVanished(before: ReturnType<Schedule['stored']>): void {
    const now = this.stored();
    this.stand(now.ops);
    this.hold(now.ops);
    for (const [tag, name] of before.listed) {
      if (now.listed.has(tag) || this.resetting.has(name)) continue;
      if (!this.removed.has(tag) && !this.removing.has(tag)) {
        this.fail(`the stored record ${tag} of ${name} is gone`);
      }
    }
    for (const [tag, name] of before.sets) {
      if (!now.sets.has(tag) && !this.resetting.has(name)) {
        this.fail(`the tombstone ${tag} is gone from the stored set of ${name}`);
      }
    }
    for (const [tag, name] of before.dead) {
      // The tombstone set, the lasting copy, may be an entry that could not be read.
      if (this.hasFailed) continue;
      if (!now.dead.has(tag) && !this.resetting.has(name)) {
        this.fail(`the stored tombstone ${tag} of ${name} is gone`);
      }
    }
  }

  /** The init describes the whole map, so no read of the map is still running. */
  private checkInit(name: string): void {
    const isOfMap = ({ call: { op, key } }: HeldCall) =>
      op.startsWith('get') && (key.startsWith(`${name}:`) || key.startsWith(`__sys__:${name}:`));
    if (this.held.some(isOfMap)) this.fail(`the init of ${name} is sent while the map loads`);
  }

  private hold(ops: Frame[]): void {
    for (const op of ops) {
      const id = `${op.opType} ${op.id}`;
      if (op.id >= this.firstKnownRow && !this.dropped.has(id)) this.effects.set(id, op);
    }
  }

  /** Every op this session loaded or made is in its map, acknowledged or not. */
  private checkEffects(): void {
    this.hold(this.stored().ops);
    for (const op of this.effects.values()) {
      const map = this.open.get(op.mapName)!;
      const tag = op.orTag ?? op.orRecord.tag;
      const isShown = map.getRecordsMap(op.key)?.has(tag) ?? false;
      if (isShown ? op.opType === 'OR_REMOVE' : !map.isTombstoned(tag)) {
        this.fail(`the ${op.opType} of ${tag} is not in its map`);
      }
    }
  }

  private checkAck(cursor: number): void {
    this.counts.acks++;
    const { dead } = this.stored();
    for (const [tag, { mapName, epoch }] of this.server.tombstoneEpochs) {
      // A map this device never held has nothing here for its tombstones to remove.
      const isHeld = this.open.has(mapName) || this.disk.meta.has(`__sys__:${mapName}:ormap`);
      if (isHeld && epoch <= cursor && !dead.has(tag)) {
        this.fail(`epoch ${cursor} confirmed, but the tombstone ${tag} of ${epoch} is not stored`);
      }
    }
  }

  /** Ends every storage call, now and until `isStorageFree` is unset. */
  private async freeStorage(): Promise<void> {
    this.isStorageFree = true;
    for (const { end } of this.held.splice(0)) end();
    await settle(3);
  }

  /** The state after a restart, with nothing but the disk to go by. */
  private async checkRestart(): Promise<void> {
    await this.freeStorage();
    const { ops } = this.stored();
    for (const name of MAPS) this.openMap(name);
    await settle(3);
    for (const op of ops) {
      const map = this.open.get(op.mapName)!;
      const tag = op.orTag ?? op.orRecord.tag;
      const isShown = map.getRecordsMap(op.key)?.has(tag) ?? false;
      const isDead = map.isTombstoned(tag);
      if (op.opType === 'OR_REMOVE' ? isShown || !isDead : !isShown && !isDead) {
        this.fail(`after a restart the stored ${op.opType} of ${tag} has no effect`);
      }
      if (op.opType === 'OR_REMOVE' && !map.getKeyTombstones(op.key).has(tag)) {
        this.fail(`after a restart the stored remove of ${tag} is not attributed`);
      }
    }
    this.log('restarted and loaded');
    this.isStorageFree = false;
  }

  private shownTags(name: string): Map<string, string> {
    const map = this.open.get(name)!;
    return new Map(
      map
        .allKeys()
        .flatMap((key) => map.getRecords(key))
        .map(({ tag, value }) => [tag, value]),
    );
  }

  /** Lets everything end; then checks the device against the server and the disk. */
  private async settleAll(): Promise<void> {
    this.log('everything settles');
    for (const name of MAPS) this.openMap(name);
    await this.freeStorage();
    for (let idle = 0; idle < 2; ) {
      idle++;
      while (
        this.isOnline &&
        (this.taken < this.wire.sent.length || this.answers.length + this.toClient.length > 0)
      ) {
        this.serverHandles();
        await this.deliver();
        await settle(2);
        idle = 0;
      }
      if (this.isOnline && this.disk.rows.size > 0) await this.elapse();
      await settle(3);
    }
    this.checkEffects();
    if (this.isOnline && this.isSound) {
      for (const name of this.synced) this.checkSame(name);
      // The walk is over and nothing waits: the resync was complete, acknowledged or not.
      this.isForgotten = false;
    }
    this.isResetOver = true;
    this.isStorageFree = false;
  }

  private checkSame(name: string): void {
    const shown = this.shownTags(name);
    const held = this.server.map(name);
    const live = new Map(
      held
        .allKeys()
        .flatMap((key) => held.getRecords(key))
        .map((r) => [r.tag, r]),
    );
    const { listed, dead, ops } = this.stored();
    for (const [tag, { mapName }] of this.server.tombstoneEpochs) {
      if (mapName === name && !this.hasFailed && !dead.has(tag)) {
        this.fail(`${name}: the tombstone ${tag} is not stored`);
      }
    }
    // Not sent when the read of the stored ops failed.
    const waiting = new Set(ops.map((op) => op.orRecord?.tag));
    for (const [tag, { value }] of live) {
      // Removed here and live there: the commit of the remove failed, or the add reached
      // the server after the tombstone was pruned. This device hands the tombstone back
      // on its next walk over the key.
      if (this.removing.has(tag) || this.removed.has(tag)) continue;
      if (!shown.has(tag)) this.fail(`${name}: the device lacks ${value} ${tag}`);
      if (!this.hasFailed && !listed.has(tag))
        this.fail(`${name}: ${value} ${tag} is shown and not stored`);
    }
    for (const [tag, value] of shown) {
      // A value whose commit failed is on this device alone, as it was made.
      if (!this.added.has(tag) || waiting.has(tag)) continue;
      if (!live.has(tag) && !this.server.skippedPruned.has(tag)) {
        this.fail(`${name}: the device shows ${value} ${tag}, which the server does not hold`);
      }
    }
  }

  private async finish(): Promise<void> {
    this.log('--- the end ---');
    // What a failed read left out is there after the next start.
    this.disconnect();
    this.storage.cut();
    await this.client.close();
    this.isStorageFree = true;
    await this.boot();
    for (let i = 0; i < 2; i++) {
      this.disconnect();
      this.toggleConnection();
      await this.settleAll();
    }
    if (this.sendFailure) throw this.sendFailure;
    if (this.disk.rows.size > 0) this.fail('stored ops are left over');
    const shown = new Map(MAPS.flatMap((name) => [...this.shownTags(name)]));
    for (const [tag, what] of this.added) {
      const isRemoved = this.removed.has(tag) || this.removing.has(tag);
      if (!isRemoved && !shown.has(tag)) this.fail(`nobody removed ${what} ${tag}, and it is gone`);
    }
    for (const [tag, value] of shown) {
      const isPruned =
        this.server.skippedPruned.has(tag) ||
        this.droppedLate.has(tag) ||
        (this.server.appliedLate.has(tag) && this.server.forgotten.has(tag));
      if (this.removed.has(tag) && !isPruned) {
        this.fail(`${value} ${tag} was removed and is back`);
      }
    }

    this.disconnect();
    this.storage.cut();
    await this.client.close();
    this.isStorageFree = true;
    await this.boot();
    for (const name of MAPS) this.openMap(name);
    await settle(3);
    const again = new Map(MAPS.flatMap((name) => [...this.shownTags(name)]));
    expect([...again].sort()).toEqual([...shown].sort());
  }
}

/** The part of a frame that explains a schedule. */
function summary({ type, payload, mapName, claimedEpoch, cursor }: Frame): unknown {
  if (type === 'OP_BATCH') {
    return payload.ops.map((op: Frame) => `${op.id} ${op.opType} ${op.orTag ?? op.orRecord?.tag}`);
  }
  if (type === 'OP_ACK') return payload.results.map((r: Frame) => r.opId);
  if (type === 'ORMAP_SYNC_INIT') return { mapName, claimedEpoch };
  if (type === 'CLIENT_APPLY_ACK') return cursor;
  return payload;
}

describe('the stored state of OR-Maps against a model of the server', () => {
  beforeAll(() => {
    jest.useFakeTimers({ doNotFake: ['setImmediate', 'nextTick', 'queueMicrotask'] });
    for (const level of ['info', 'warn', 'error', 'debug'] as const) {
      jest.spyOn(logger, level).mockImplementation(() => undefined as never);
    }
  });
  afterAll(() => {
    jest.restoreAllMocks();
    jest.useRealTimers();
  });

  test(`${SEEDS} schedules`, async () => {
    const total = { resyncs: 0, acks: 0, crashes: 0, skippedReplays: 0 };
    for (let seed = Number(process.env.OR_MODEL_FROM ?? 0), n = 0; n < SEEDS; seed++, n++) {
      const schedule = new Schedule(seed);
      try {
        await schedule.run();
      } catch (err) {
        const message = (err as Error).message;
        throw message.startsWith('seed ')
          ? err
          : new Error(`seed ${seed}: ${message}\n  ${schedule.trace.join('\n  ')}`);
      }
      for (const what of Object.keys(total) as Array<keyof typeof total>) {
        total[what] += schedule.counts[what];
      }
    }
    // The schedules reach what they are for.
    expect(total.resyncs).toBeGreaterThan(SEEDS);
    expect(total.acks).toBeGreaterThan(SEEDS);
    expect(total.crashes).toBeGreaterThan(SEEDS);
    expect(total.skippedReplays).toBeGreaterThan(0);
  }, 300_000);
});
