/**
 * Random schedules of writes, answers and faults (TG-SYNC-004 (f)). Two things are
 * checked: after every step, what the engine keeps about its unsent ops is what the op
 * log and the sent frames say; and at the end every key and tag of the server is on the
 * last write that was not refused for good, with nothing left to send.
 *
 * `SEEDS=1-500` runs more of them.
 */
import { deserialize, HLC, serialize } from '@topgunbuild/core';
import type { Timestamp } from '@topgunbuild/core';
import { HttpSyncProvider } from '../connection/HttpSyncProvider';
import { SingleServerProvider } from '../connection/SingleServerProvider';
import type { OpLogEntry } from '../SyncEngine';
import { SyncEngine } from '../SyncEngine';
import { encodedSize, orderSlot } from '../sync/opFrames';
import type { IConnectionProvider } from '../types';
import { logger } from '../utils/logger';
import { Disk, Storage } from './helpers/orMapHarness';
import { Socket, startServer } from './helpers/scriptedServer';
import type { Message, Server } from './helpers/scriptedServer';

const [FROM, TO] = (process.env.SEEDS ?? '1-6').split('-').map(Number);
const CHAOS_MS = 60_000;

/** mulberry32: a fraction from a seed. */
function randomOf(seed: number): () => number {
  let state = seed;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 2 ** 32;
  };
}

interface Kept {
  op: OpLogEntry;
  slot: string;
  order: number;
  standing: 'ready' | 'waiting' | 'framed' | 'over';
  frame?: { at: number; left: number };
}
interface KeptSlot {
  live: number;
  framed: number;
  setAside: boolean;
  waiting: Kept[];
}
interface Internals {
  opLog: OpLogEntry[];
  inFlightBatches: Map<string, Set<string>>;
  onWireMarks: WeakMap<OpLogEntry, { generation: number; sentAt: number; attempt: number }>;
  connectionGeneration: number;
  resendDueAt: number;
  isAuthenticated(): boolean;
  isLwwPending(mapName: string, key: string): boolean;
  inFlightLww: Map<string, unknown>;
  outgoing: {
    entries: Map<string, Kept>;
    slots: Map<string, KeptSlot>;
    ready: Kept[];
    openFrames: Set<{ at: number; left: number }>;
    needsCut: boolean;
  };
}

/** What the kept state says beside what the op log and the sent frames say. */
function differences(engine: SyncEngine): string[] {
  const it = engine as unknown as Internals;
  const { entries, slots, ready, openFrames, needsCut } = it.outgoing;
  const now = performance.now();
  const wrong: string[] = [];
  const same = (what: string, kept: unknown, derived: unknown) => {
    if (kept === derived) return;
    const name = what.replace(/\0/g, '/');
    wrong.push(`${name}: kept ${String(kept)}, derived ${String(derived)}`);
  };

  const named = new Set([...it.inFlightBatches.values()].flatMap((batch) => [...batch]));
  const isOnWire = (op: OpLogEntry) => {
    const mark = it.onWireMarks.get(op);
    if (mark?.generation !== it.connectionGeneration) return false;
    return now < mark.sentAt + [10_000, 20_000, 40_000, 60_000][Math.min(mark.attempt, 3)];
  };
  const live = new Map<string, number>();
  const framed = new Map<string, number>();
  const count = (of: Map<string, number>, slot: string) => of.set(slot, (of.get(slot) ?? 0) + 1);
  for (const op of it.opLog) {
    if (op.synced || op.rejected) continue;
    count(live, orderSlot(op));
    // One that was sent and that no entry names is in its frame until it is due.
    if (named.has(op.id) || isOnWire(op)) count(framed, orderSlot(op));
  }

  same('entries', entries.size, it.opLog.length);
  same('slots', slots.size, live.size);
  let order = 0;
  const framedOf = new Map<unknown, number>();
  for (const op of it.opLog) {
    const entry = entries.get(op.id);
    if (!entry || entry.op !== op) {
      wrong.push(`op ${op.id} is not kept`);
      continue;
    }
    if (entry.order <= order) wrong.push(`op ${op.id} is out of order`);
    order = entry.order;
    const isOver = op.synced || op.rejected === true;
    same(`op ${op.id} over`, entry.standing === 'over', isOver);
    if (isOver) continue;
    const slot = slots.get(entry.slot);
    if (!slot) continue;
    same(`op ${op.id} framed`, entry.standing === 'framed', named.has(op.id) || isOnWire(op));
    if (entry.standing === 'framed') {
      framedOf.set(entry.frame, (framedOf.get(entry.frame) ?? 0) + 1);
    } else if (entry.standing === 'waiting') {
      if (!slot.waiting.includes(entry)) wrong.push(`op ${op.id} waits in no list`);
      if (slot.framed === 0 && !slot.setAside) wrong.push(`op ${op.id} waits for nothing`);
    } else same(`op ${op.id} ready`, ready.filter((other) => other === entry).length, 1);
    if (op.opType === 'PUT') same(`${op.key} pending`, it.isLwwPending(op.mapName, op.key), true);
  }
  for (const [name, slot] of slots) {
    same(`live of ${name}`, slot.live, live.get(name) ?? 0);
    same(`framed of ${name}`, slot.framed, framed.get(name) ?? 0);
  }
  for (const [frame, left] of framedOf) {
    const { at, left: kept } = frame as { at: number; left: number };
    same('left of a frame', kept, left);
    if (now - at < 30_000 && !openFrames.has({ at, left: kept }) && !openFrames.has(frame as never))
      wrong.push('an open frame takes no place');
  }
  for (const frame of openFrames) if (!framedOf.has(frame)) wrong.push('a place of no frame');
  if (ready.some((entry, i) => i > 0 && ready[i - 1].order >= entry.order)) {
    wrong.push('ready is out of order');
  }
  for (const key of ['a', 'bb', 'c', 'dd', 'e']) {
    if (it.inFlightLww.has(`m\0${key}`)) continue;
    const isPending = it.opLog.some(
      (op) => op.mapName === 'm' && op.key === key && !op.synced && !op.rejected,
    );
    same(`${key} pending`, it.isLwwPending('m', key), isPending);
  }

  const free = ready.filter(({ standing, slot: name }) => {
    const slot = slots.get(name);
    return standing === 'ready' && slot?.framed === 0 && !slot.setAside;
  });
  const bytes = free.reduce((sum, { op }) => sum + encodedSize(op), 35);
  if (needsCut && free.length <= 500 && bytes <= 128 * 1024) wrong.push('it needs no cut');
  if (it.isAuthenticated() && live.size > 0 && it.resendDueAt > now + 60_000) {
    wrong.push('nothing will send the rest');
  }
  return wrong;
}

type Transport = 'a WebSocket' | 'a cluster of two nodes' | 'HTTP';

describe.each<Transport>(['a WebSocket', 'a cluster of two nodes', 'HTTP'])(
  'random schedules over %s',
  (transport) => {
    const realWebSocket = globalThis.WebSocket;

    beforeEach(() => {
      jest.useFakeTimers({ doNotFake: ['setImmediate', 'nextTick', 'queueMicrotask'] });
      for (const level of ['debug', 'info', 'warn', 'error'] as const) {
        jest.spyOn(logger, level).mockImplementation(() => undefined);
      }
      globalThis.WebSocket = Socket as unknown as typeof WebSocket;
    });

    afterEach(() => {
      globalThis.WebSocket = realWebSocket;
      jest.useRealTimers();
      jest.restoreAllMocks();
    });

    test('end on the last write of every key and tag, and keep what they would derive', async () => {
      const failures: string[] = [];
      for (let seed = FROM; seed <= TO; seed++) {
        const wrong = await run(seed, transport);
        // The logger's calls hold every op logged.
        jest.clearAllMocks();
        if (wrong.length > 0) failures.push(`seed ${seed}: ${wrong.slice(0, 5).join('; ')}`);
      }
      expect(failures).toEqual([]);
    }, 3_000_000);
  },
);

async function run(seed: number, transport: Transport): Promise<string[]> {
  const random = randomOf(seed);
  const chance = (p: number) => random() < p;
  const start = performance.now();
  const isChaos = () => performance.now() - start < CHAOS_MS;
  const wrong: string[] = [];
  const server: Server = startServer();
  const disk = new Disk();
  let engine: SyncEngine;

  const [pError, pRefused, pLostAck] = [random() * 0.4, random() * 0.2, random() * 0.3];
  const pRefusedForGood = chance(0.3) ? 0.05 : 0;
  const hasDeadNode = chance(0.5);
  const limit = chance(0.15) ? 20 : 100_000;
  const strategy = limit === 20 && chance(0.3) ? 'drop-oldest' : 'pause';
  // Above what one frame of several ops takes, or such a frame would never pass.
  const bodyLimit = transport === 'HTTP' && chance(0.3) ? 200_000 : Infinity;
  const pad = chance(0.4) ? 'p'.repeat(30_000) : '';
  server.reversed = chance(0.7);

  const check = (when: string) => {
    if (wrong.length === 0) wrong.push(...differences(engine).map((what) => `${when}: ${what}`));
  };

  /** What the server holds, by slot: a value, a tag's presence, or nothing. */
  const state = new Map<string, unknown>();
  const refusedForGood = new Set<string>();
  const take = (ops: OpLogEntry[]) => {
    for (const op of ops) {
      const mark = `${op.opOrigin}/${op.id}`;
      if (server.applied.has(mark)) continue;
      server.applied.add(mark);
      state.set(orderSlot(op), op.opType === 'PUT' ? op.record?.value : op.opType);
    }
  };
  const verdictsOn = (ops: OpLogEntry[]) => {
    for (const op of ops) {
      if (isChaos() && chance(pRefusedForGood) && !server.applied.has(`${op.opOrigin}/${op.id}`)) {
        refusedForGood.add(op.id);
      }
    }
    return ops.filter((op) => refusedForGood.has(op.id));
  };

  server.answer = (frame) => {
    const { ops, socket } = frame;
    if (isChaos() && chance(pError)) {
      socket.say({ type: 'ERROR', payload: { code: 429, message: 'rate limit exceeded' } });
      return check('an ERROR');
    }
    const forGood = verdictsOn(ops);
    // Not where a later op of its slot shares the frame: that order is the server's.
    const isAlone = new Set(ops.map(orderSlot)).size === ops.length;
    const later = isChaos() && isAlone && chance(pRefused) ? [ops[0]] : [];
    const taken = ops.filter((op) => !forGood.includes(op) && !later.includes(op));
    take(taken);
    if (isChaos() && chance(pLostAck)) return;
    for (const op of [...later, ...forGood]) {
      const permanent = forGood.includes(op);
      socket.say({
        type: 'OP_REJECTED',
        payload: { opId: op.id, reason: 'no', code: permanent ? 403 : 500, permanent },
      });
      check('a refusal');
    }
    if (taken.length === 0) return;
    const results = taken.map(({ id }) => ({ opId: id, success: true, achievedLevel: 'APPLIED' }));
    const isPartial = taken.length < ops.length;
    socket.say({
      type: 'OP_ACK',
      payload: {
        lastId: taken[taken.length - 1].id,
        achievedLevel: 'APPLIED',
        ...(isPartial && { results }),
      },
    });
    check('an ack');
  };

  const hlc = new HLC('server');
  const fetchImpl = (async (_url: string, init: { body: ArrayBuffer }) => {
    const { operations = [] } = deserialize<Message>(new Uint8Array(init.body));
    await new Promise((done) => setTimeout(done, isChaos() ? random() ** 2 * 35_000 : 5));
    const fail = (status: number) => ({ ok: false, status, statusText: 'x' });
    if (init.body.byteLength > bodyLimit) return fail(413);
    const x = isChaos() ? random() : 1;
    if (x < pError / 2) return fail(429);
    const forGood = verdictsOn(operations);
    const taken = operations.filter((op: OpLogEntry) => !forGood.includes(op));
    if (x < pError) return answer({ errors: [{ code: 500, message: 'later' }] });
    take(taken);
    if (x < pError + pLostAck / 2) return fail(502);
    return answer({
      errors: forGood.map(({ id }) => ({ code: 403, message: 'no', context: id })),
      ...(taken.length > 0 && {
        ack: {
          lastId: taken[taken.length - 1].id,
          ...(forGood.length > 0 && {
            results: taken.map(({ id }: OpLogEntry) => ({ opId: id, success: true })),
          }),
        },
      }),
    });
  }) as unknown as typeof fetch;
  const answer = (body: Record<string, unknown>) => {
    const data = new Uint8Array(serialize({ serverHlc: hlc.now(), ...body }));
    return { ok: true, status: 200, arrayBuffer: async () => data.buffer };
  };

  const providerOf = (): IConnectionProvider => {
    if (transport === 'HTTP') {
      return new HttpSyncProvider({ url: 'http://x', clientId: 'c', hlc, fetchImpl });
    }
    const provider: IConnectionProvider = new SingleServerProvider({
      url: 'ws://server',
      reconnectDelayMs: 5,
      maxReconnectDelayMs: 5,
    });
    if (transport === 'a WebSocket') return provider;
    provider.sendBatch = (operations, onBatchSent) => {
      const results = new Map<string, boolean>();
      for (const node of [0, 1]) {
        const ops = operations.map((o) => o.message).filter((op) => op.key.length % 2 === node);
        if (ops.length === 0) continue;
        const isDown = node === 1 && hasDeadNode && isChaos() && chance(0.5);
        if (!isDown) {
          provider.send(serialize({ type: 'OP_BATCH', payload: { ops } }));
          onBatchSent?.(ops.map((op) => op.id));
        }
        for (const op of ops) results.set(op.key, !isDown);
      }
      return results;
    };
    return provider;
  };
  const engines: SyncEngine[] = [];
  const open = () => {
    engine = new SyncEngine({
      nodeId: 'device',
      connectionProvider: providerOf(),
      storageAdapter: new Storage(disk),
      backpressure: { maxPendingOps: limit, strategy },
    });
    engines.push(engine);
    engine.onWriteRejected(({ id }) => refusedForGood.add(id));
    // Over HTTP the token goes in a header, and no AUTH is answered.
    if (transport !== 'HTTP') engine.setAuthToken('token');
  };
  open();

  // Every write of a slot, in the order they were made.
  const writes = new Map<string, { value: unknown; id?: string }[]>();
  let waiting = 0;
  let n = 0;
  const write = (opType: OpLogEntry['opType'], key: string, tag?: string) => {
    const timestamp: Timestamp = { millis: ++n, counter: 0, nodeId: 'device' };
    const isTooLarge = bodyLimit < Infinity && chance(0.03);
    const value = opType === 'PUT' ? `${n}${isTooLarge ? 'x'.repeat(bodyLimit) : pad}` : opType;
    const mapName = tag === undefined ? 'm' : 'tags';
    const orRecord = opType === 'OR_ADD' ? { value, timestamp, tag: tag! } : undefined;
    const record = tag ? undefined : { value: opType === 'PUT' ? value : null, timestamp };
    const made = { value } as { value: unknown; id?: string };
    const slot = orderSlot({ mapName, key, orRecord, orTag: tag });
    writes.set(slot, [...(writes.get(slot) ?? []), made]);
    waiting++;
    void engine
      .recordOperation(mapName, opType, key, { record, orRecord, orTag: tag, timestamp })
      .then((id) => {
        made.id = id;
        waiting--;
        check('a write');
      });
  };
  const tags: [string, string][] = [];

  while (isChaos() && wrong.length === 0) {
    for (let burst = chance(0.1) ? 40 : 1; burst > 0; burst--) {
      const x = random();
      const key = ['a', 'bb', 'c', 'dd', 'e'][Math.floor(random() * 5)];
      if (x < 0.65) write('PUT', key);
      else if (x < 0.8) write('REMOVE', key);
      else if (x < 0.95 || tags.length === 0) {
        tags.push([key, `t${n}`]);
        write('OR_ADD', key, `t${n}`);
      } else write('OR_REMOVE', ...tags[Math.floor(random() * tags.length)]);
    }
    await jest.advanceTimersByTimeAsync(Math.floor(random() ** 2 * 3_000) + 1);
    check('a while');
    server.latency = Math.floor(random() * 400) + 1;
    const event = random();
    if (event < 0.04) server.sockets[server.sockets.length - 1]?.end();
    else if (event < 0.06) engine!.resetConnection();
    else if (event < 0.09 && !engine!.isBackpressurePaused()) {
      await jest.advanceTimersByTimeAsync(20);
      engine!.close();
      open();
    } else if (event < 0.11) server.down = !server.down;
    check('an event');
  }

  server.down = false;
  server.latency = 5;
  for (let i = 0; i < 1_000 && disk.rows.size + waiting > 0 && wrong.length === 0; i++) {
    await jest.advanceTimersByTimeAsync(500);
    check('the end');
  }
  if (wrong.length === 0) {
    if (disk.rows.size + waiting > 0) wrong.push(`${disk.rows.size} rows are left`);
    // `drop-oldest` gives up the order of a key, and writes.
    for (const [slot, made] of strategy === 'pause' ? writes : []) {
      const last = made.filter(({ id }) => !refusedForGood.has(id!)).pop();
      if (state.get(slot) === last?.value) continue;
      const shown = [state.get(slot), last?.value].map((value) => String(value).slice(0, 9));
      wrong.push(`${slot.replace(/\0/g, '/')} ends on ${shown[0]} and not on ${shown[1]}`);
    }
  }
  for (const each of engines) each.close();
  await jest.advanceTimersByTimeAsync(50);
  return wrong;
}
