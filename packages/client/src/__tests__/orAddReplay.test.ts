/**
 * An OR-Map add whose op has no answer leaves the device as that op and in no other way,
 * and the remove the server names ahead of the ack of a repeated add holds whenever it
 * comes (TG-OR-009). The real client runs on a scripted transport and on a storage whose
 * calls the test can hold or cut; the server is a model that keeps a mark of every op it
 * applied.
 */
import { ORMap, hashString } from '@topgunbuild/core';
import type { ORMapRecord } from '@topgunbuild/core';
import { TopGunClient } from '../TopGunClient';
import type { TopGunClientConfig } from '../TopGunClient';
import { MAX_OP_BYTES } from '../sync/opFrames';
import {
  orMapKeyTombstonesBucketKey,
  orMapKeyTombstonesBucketOf,
} from '../utils/orMapKeyTombstones';
import { logger } from '../utils/logger';
import { Disk, ServerModel, Storage, Wire, settle } from './helpers/orMapHarness';
import type { Frame } from './helpers/orMapHarness';

jest.mock('../connection/SingleServerProvider', () => ({
  get SingleServerProvider() {
    return jest.requireActual('./helpers/orMapHarness').Wire;
  },
}));

const MAP = 'm';
const K = 'key-0';
const pathOf = (key: string): string => hashString(key).toString(16).padStart(8, '0').slice(0, 3);
const keyWhere = (holds: (path: string) => boolean): string => {
  for (let i = 1; ; i++) if (holds(pathOf(`key-${i}`))) return `key-${i}`;
};
/** A key of the leaf that holds K, and one under another child of the root. */
const BESIDE = keyWhere((path) => path === pathOf(K));
const ELSEWHERE = keyWhere((path) => path[0] !== pathOf(K)[0]);

const clients: TopGunClient[] = [];

function start(disk: Disk, config: Partial<TopGunClientConfig> = {}) {
  const storage = new Storage(disk);
  const wire = new Wire();
  Wire.next = wire;
  const client = new TopGunClient({
    nodeId: `device-${clients.length}`,
    serverUrl: 'ws://wire',
    storage,
    ...config,
  });
  clients.push(client);
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine is private to the client
  return { disk, storage, wire, client, engine: (client as any).syncEngine };
}
type Session = ReturnType<typeof start>;

/** Opens an OR-Map and lets it load. */
async function opened({ client }: Session): Promise<ORMap<string, string>> {
  const map = client.getORMap<string, string>(MAP);
  await settle(8);
  return map;
}

/** One connection of a session: what the client sent on it, handled frame by frame. */
function connect({ wire }: Session, model: ServerModel, fullResync = false) {
  const from = wire.sent.length;
  let taken = from;
  let to: number | undefined;
  model.newConnection();
  wire.admit();
  const requests: Frame[] = [];
  const sent = (type: string) => wire.sent.slice(from, to).filter((frame) => frame.type === type);
  return {
    sent,
    ops: () => sent('OP_BATCH').flatMap((frame) => frame.payload.ops as Frame[]),
    /** Serves the walk to its end and leaves the ops to the test. */
    walk: async () => {
      for (let idle = 0; idle < 3; idle++) {
        await settle(4);
        for (; taken < wire.sent.length; taken++, idle = 0) {
          const frame = wire.sent[taken];
          if (frame.type === 'ORMAP_SYNC_INIT') wire.say(model.init(frame, fullResync));
          if (frame.type === 'ORMAP_PUSH_DIFF') model.push(frame);
          if (frame.type === 'ORMAP_MERKLE_REQ_BUCKET') {
            requests.push(frame);
            const answer = model.walk(frame);
            if (answer) wire.say(answer);
          }
          await settle();
        }
      }
    },
    end: async () => {
      to = wire.sent.length;
      wire.lose();
      await settle();
    },
  };
}

/** Handles ops as the server does: what it names as removed, then the ack. */
function answerOps(wire: Wire, model: ServerModel, ops: Frame[]): void {
  for (const op of ops) {
    const removed = model.apply(op);
    if (removed) wire.say(removed);
  }
  if (ops.length > 0) wire.accept(...ops.map((op) => op.id));
}

/** The values each push carries for a key. */
const pushedValues = (pushes: Frame[], key: string): string[][] =>
  pushes
    .flatMap((push) => push.payload.entries)
    .filter((entry: Frame) => entry.key === key)
    .map((entry: Frame) => entry.records.map((r: ORMapRecord<string>) => r.value).sort());

const listOf = (disk: Disk, key: string): string[] =>
  ((disk.kv.get(`${MAP}:${key}`) as ORMapRecord<string>[] | undefined) ?? [])
    .map((record) => record.value)
    .sort();

beforeEach(() => {
  for (const level of ['info', 'warn', 'error', 'debug'] as const) {
    jest.spyOn(logger, level).mockImplementation(() => undefined as never);
  }
});
afterEach(async () => {
  for (const client of clients.splice(0)) await client.close();
  jest.restoreAllMocks();
});

describe('a walk pushes no add whose op has no answer', () => {
  /** A device that has `acked` in K as a stored value the server lacks, and adds `mine`. */
  async function device(config: Partial<TopGunClientConfig> = {}) {
    const model = new ServerModel();
    const disk = new Disk();
    disk.seedMap(MAP, { [K]: [model.record('acked')] });
    const session = start(disk, config);
    const map = await opened(session);
    map.add(K, 'mine');
    await settle();
    return { model, disk, session, map };
  }

  test.each<[string, string | undefined]>([
    ['from a leaf that lists the key', K],
    ['from a leaf that leaves the key out', BESIDE],
    ['from a child the server does not list', ELSEWHERE],
    ['from a root of 0', undefined],
  ])('%s: pushed only once it was accepted and the server lost it', async (_where, serverKey) => {
    const { model, session, map } = await device();
    if (serverKey) model.map(MAP).apply(serverKey, model.record('theirs'));
    // Alone in its key: there is nothing to push of it.
    map.add('alone', 'mine too');
    await settle();

    const first = connect(session, model);
    await first.walk();
    const listed = serverKey === K ? ['theirs'] : [];
    expect(pushedValues(first.sent('ORMAP_PUSH_DIFF'), K)).toEqual([['acked', ...listed]]);
    expect(pushedValues(first.sent('ORMAP_PUSH_DIFF'), 'alone')).toEqual([]);
    expect(first.ops().map((op) => op.orRecord.value)).toEqual(['mine', 'mine too']);

    // Acknowledged, and lost before it was durable.
    session.wire.accept(...first.ops().map((op) => op.id));
    await settle();
    expect(session.disk.rows.size).toBe(0);
    await first.end();

    const second = connect(session, model);
    await second.walk();
    const pushes = second.sent('ORMAP_PUSH_DIFF');
    expect(pushedValues(pushes, K).flat()).toContain('mine');
    expect(pushedValues(pushes, 'alone')).toEqual([['mine too']]);
    expect(model.map(MAP).get(K).sort()).toEqual(map.get(K).sort());
    expect(model.map(MAP).get('alone')).toEqual(['mine too']);
  });

  test('a listed key whose only record waits is left out with its tombstones', async () => {
    const model = new ServerModel();
    const disk = new Disk();
    const gone = model.record('gone');
    model.map(MAP).apply(K, gone);
    model.tombstone(MAP, K, gone.tag);
    disk.seedMap(MAP, {}, { [K]: [gone.tag] }, (key) =>
      orMapKeyTombstonesBucketKey(MAP, orMapKeyTombstonesBucketOf(key)),
    );
    const session = start(disk);
    const map = await opened(session);
    map.add(K, 'mine');
    await settle();
    const connection = connect(session, model);
    await connection.walk();
    expect(map.getKeyTombstones(K)).toEqual(new Set([gone.tag]));
    expect(connection.sent('ORMAP_PUSH_DIFF')).toEqual([]);
  });

  test('a lost remove of the same key is handed back without it', async () => {
    const { model, session, map } = await device();
    const [served] = map.getRecords(K).filter((record) => record.value === 'acked');
    model.map(MAP).apply(K, served);
    map.applyTombstone(served.tag, K);
    const connection = connect(session, model);
    await connection.walk();
    const pushes = connection.sent('ORMAP_PUSH_DIFF');
    expect(pushes.flatMap((push) => push.payload.entries)).toEqual([
      { key: K, records: [], tombstones: [served.tag] },
    ]);
    expect(model.map(MAP).get(K)).toEqual([]);
  });

  /** Every way an op ends, so that none keeps its record on the device for good. */
  const ends: Array<[string, Partial<TopGunClientConfig>, (s: Session, op: Frame) => void]> = [
    ['accepted by an ack that lists it', {}, ({ wire }, op) => wire.accept(op.id)],
    [
      'accepted by the ack of its batch',
      {},
      ({ wire }, op) =>
        wire.say({ type: 'OP_ACK', payload: { lastId: op.id, achievedLevel: 'APPLIED' } }),
    ],
    [
      'refused for good',
      {},
      ({ wire }, op) =>
        wire.say({
          type: 'OP_REJECTED',
          payload: { opId: op.id, reason: 'no', code: 403, permanent: true },
        }),
    ],
    [
      'refused for good while its row cannot be deleted',
      {},
      ({ wire, storage }, op) => {
        storage.gate = ({ op: call }) => {
          if (call === 'deleteOps') throw new Error('the storage failed');
        };
        wire.say({
          type: 'OP_REJECTED',
          payload: { opId: op.id, reason: 'no', code: 403, permanent: true },
        });
      },
    ],
    [
      'dropped by drop-oldest',
      { backpressure: { maxPendingOps: 1, strategy: 'drop-oldest' } },
      ({ client }) => void client.getMap<string, number>('other').set('newer', 1),
    ],
  ];
  test.each(ends)('%s: the next walk pushes the record', async (_how, config, end) => {
    const { model, session } = await device(config);
    const first = connect(session, model);
    await first.walk();
    const [op] = first.ops();
    // For the moment only: it has no answer yet and is still held back.
    session.wire.say({
      type: 'OP_REJECTED',
      payload: { opId: op.id, reason: 'busy', code: 500, permanent: false },
    });
    await first.end();
    const second = connect(session, model);
    await second.walk();
    end(session, op);
    await settle();
    await second.end();
    const third = connect(session, model);
    await third.walk();

    expect(first.sent('ORMAP_PUSH_DIFF')).toHaveLength(1);
    expect(
      [first, second].flatMap((c) => pushedValues(c.sent('ORMAP_PUSH_DIFF'), K)).flat(),
    ).not.toContain('mine');
    expect(model.map(MAP).get(K).sort()).toEqual(['acked', 'mine']);
    expect(pushedValues(third.sent('ORMAP_PUSH_DIFF'), K)).toEqual([['acked', 'mine']]);
  });

  test('refused here as too large: from then on it is its size that keeps it from the push', async () => {
    const { model, session, map } = await device();
    map.add(K, 'x'.repeat(MAX_OP_BYTES));
    await settle();
    const connection = connect(session, model);
    await connection.walk();
    expect(connection.ops().map((op) => op.orRecord.value)).toEqual(['mine']);
    expect(pushedValues(connection.sent('ORMAP_PUSH_DIFF'), K)).toEqual([['acked']]);
    expect(logger.warn).toHaveBeenCalledWith(
      expect.objectContaining({ mapName: MAP, key: K }),
      expect.stringContaining('was left out of the sync'),
    );
  });

  test('the stored ops cannot be read: an add of this session is sent, and pushed once accepted', async () => {
    const model = new ServerModel();
    const disk = new Disk();
    disk.seedMap(MAP, { [K]: [model.record('acked')] });
    const session = start(disk);
    session.storage.gate = ({ op }) => {
      if (op === 'getPendingOps') throw new Error('unreadable');
    };
    const map = await opened(session);
    map.add(K, 'mine');
    await settle();
    const first = connect(session, model);
    await first.walk();
    expect(pushedValues(first.sent('ORMAP_PUSH_DIFF'), K)).toEqual([['acked']]);
    session.wire.accept(...first.ops().map((op) => op.id));
    await first.end();
    const second = connect(session, model);
    await second.walk();
    expect(model.map(MAP).get(K).sort()).toEqual(['acked', 'mine']);
  });
});

describe('the remove that precedes an ack holds whenever it comes', () => {
  type Walk = 'a full resync' | 'an ordinary walk';
  const BEFORE_INIT = 'before the init';
  const BEFORE_ROOT = 'between the init and the root';
  const IN_RESET = 'during the reset';
  const BETWEEN_LEAVES = 'between two leaves';
  const AFTER_WALK = 'after the walk';
  const AFTER_BACKLOG = 'after the walk, held back by a cut backlog';
  const moments = [BEFORE_INIT, BEFORE_ROOT, BETWEEN_LEAVES, AFTER_WALK, AFTER_BACKLOG];
  /** Two frames of them are open at once, and no third is sent. */
  const BACKLOG = 1_000;

  interface Plan {
    walk: Walk;
    moment: string;
    /** `kept`: the server applies the add for the first time, after its snapshot. */
    add: 'removed' | 'kept';
    device: 'same session' | 'restarted' | 'restarted, map not opened';
    /** The process ends at this storage call, counted from the event on. */
    cutAt?: number;
  }

  /** Carol's part of the story up to the last frame of one connection. */
  async function play({ walk, moment, add, device, cutAt }: Plan) {
    const model = new ServerModel();
    const disk = new Disk();
    const shared = model.record('theirs');
    const lacking = model.record('missed');
    model.map(MAP).apply(K, shared);
    model.map(MAP).apply(ELSEWHERE, lacking);
    disk.seedMap(MAP, { [K]: [shared] });
    if (moment === AFTER_BACKLOG) {
      for (let id = 1; id <= BACKLOG; id++) {
        const record = { value: 1, timestamp: { millis: id, counter: 0, nodeId: 'device' } };
        const key = `b${id}`;
        disk.rows.set(id, { id, mapName: 'backlog', key, opType: 'PUT', record, opOrigin: 'old' });
      }
      disk.nextId = BACKLOG + 1;
    }

    // The backlog must not hold up the add.
    const config = { backpressure: { maxPendingOps: 2 * BACKLOG } };
    let session = start(disk, config);
    let map = await opened(session);
    const { tag } = map.add(K, 'x');
    await settle();
    const row = [...disk.rows.values()].find((op) => op.key === K)!;
    if (add === 'removed') {
      // The ack was lost; another device removed the value, and the tombstone was pruned.
      model.apply(row);
      model.tombstone(MAP, K, tag);
      model.prune(MAP, tag);
    }
    if (device !== 'same session') {
      session.storage.cut();
      await session.client.close();
      session = start(disk, config);
      if (device === 'restarted') map = await opened(session);
      else await settle(8);
    }
    const { wire, storage } = session;

    let calls = 0;
    let isAnswered = false;
    const answerAt = async (now: string) => {
      if (now !== moment) return;
      const op = connection.ops().find((sent) => sent.key === K);
      // What the test says of the moment is true: the op had its turn, and no answer.
      expect(op).toBeDefined();
      isAnswered = true;
      const next = storage.gate;
      storage.gate = (call) => {
        if (calls++ === cutAt) storage.cut();
        return next(call);
      };
      answerOps(wire, model, [op!]);
      await settle(8);
    };

    // The init waits for the list of the stored maps, the ops do not.
    const listing = storage.hold(
      ({ op }) => moment === BEFORE_INIT && op === 'getAllMetaKeys' && !isAnswered,
    );
    const connection = connect(session, model);
    await settle(8);
    if (moment === BEFORE_INIT) {
      expect(connection.sent('ORMAP_SYNC_INIT')).toEqual([]);
      await answerAt(BEFORE_INIT);
      listing.open();
      await settle(8);
    }
    const [init] = connection.sent('ORMAP_SYNC_INIT');
    if (init) {
      const root = model.init(init, walk === 'a full resync');
      await answerAt(BEFORE_ROOT);
      if (moment === IN_RESET) {
        const reset = storage.hold(({ op }) => op === 'getAllKeys' && !isAnswered);
        wire.say(root);
        await reset.reached;
        await answerAt(IN_RESET);
        reset.open();
      } else wire.say(root);
      await settle(8);
      const leaves: Frame[] = [];
      for (let taken = 0; ; ) {
        const request = connection.sent('ORMAP_MERKLE_REQ_BUCKET')[taken];
        if (!request) break;
        taken++;
        const answer = model.walk(request)!;
        if (answer.type === 'ORMAP_SYNC_RESP_LEAF') leaves.push(answer);
        else wire.say(answer);
        await settle(4);
      }
      leaves.sort(({ payload }) => (payload.path === pathOf(K) ? -1 : 1));
      for (const [at, leaf] of leaves.entries()) {
        if (at === 1) await answerAt(BETWEEN_LEAVES);
        wire.say(leaf);
        await settle(8);
      }
    }
    await answerAt(AFTER_WALK);
    if (moment === AFTER_BACKLOG) {
      const ops = connection.ops();
      expect(ops.some((op) => op.key === K)).toBe(false);
      wire.accept(...ops.map((op) => op.id));
      await settle(8);
      await answerAt(AFTER_BACKLOG);
    }
    expect(isAnswered).toBe(true);
    for (const push of connection.sent('ORMAP_PUSH_DIFF')) model.push(push);
    await settle(8);
    return { model, disk, session, connection, map, tag, row, calls: () => calls };
  }
  type Played = Awaited<ReturnType<typeof play>>;

  const hasPushed = ({ session: { wire }, tag }: Played) =>
    wire
      .of('ORMAP_PUSH_DIFF')
      .flatMap((push) => push.payload.entries)
      .some((entry: Frame) => entry.records.some((r: ORMapRecord<string>) => r.tag === tag));

  /** One more connection of `session`, everything answered. */
  async function syncAgain(session: Session, model: ServerModel, fullResync = false) {
    const connection = connect(session, model, fullResync);
    await settle(8);
    answerOps(session.wire, model, connection.ops());
    await connection.walk();
    await connection.end();
  }

  function expectGone({ model, disk, tag }: Played, map: ORMap<string, string>): void {
    expect(map.get(K)).toEqual(['theirs']);
    expect(map.isLive(tag)).toBe(false);
    expect(listOf(disk, K)).toEqual(['theirs']);
    expect(model.map(MAP).get(K)).toEqual(['theirs']);
    expect(disk.rows.size).toBe(0);
  }

  const cases = (['a full resync', 'an ordinary walk'] as const).flatMap((walk) =>
    [...moments, ...(walk === 'a full resync' ? [IN_RESET] : [])].map(
      (moment) => [walk, moment] as [Walk, string],
    ),
  );

  describe.each(cases)('%s, %s', (walk, moment) => {
    test.each(['same session', 'restarted', 'restarted, map not opened'] as const)(
      '%s: the value is gone here, on disk and on the server, and no push had it',
      async (device) => {
        const played = await play({ walk, moment, add: 'removed', device });
        const { session, connection, model, row } = played;
        expect(session.engine.getPendingOpsCount()).toBe(0);
        if (device === 'same session') {
          const floors = session.engine.opOrigins.floors();
          expect(floors).toEqual({ [row.opOrigin as string]: (row.id as number) + 1 });
        }
        await connection.end();
        await syncAgain(session, model);
        expect(hasPushed(played)).toBe(false);
        expectGone(played, await opened(session));
      },
    );

    test('a crash at any storage call after the event: gone after the next start', async () => {
      const plan = { walk, moment, add: 'removed', device: 'restarted' } as const;
      const calls = (await play(plan)).calls();
      expect(calls).toBeGreaterThan(2);
      for (let cutAt = 0; cutAt < calls; cutAt++) {
        const played = await play({ ...plan, cutAt });
        await played.session.client.close();
        const again = { ...played, session: start(played.disk) };
        const map = await opened(again.session);
        // It confirmed nothing yet, and something was pruned.
        await syncAgain(again.session, played.model, true);
        await syncAgain(again.session, played.model);
        expect([hasPushed(played), hasPushed(again)]).toEqual([false, false]);
        expectGone(again, map);
      }
    });

    test('an add the server had not seen stays, though its snapshot lacks it', async () => {
      const played = await play({ walk, moment, add: 'kept', device: 'same session' });
      const { model, disk, map, session, connection } = played;
      expect(map.get(K).sort()).toEqual(['theirs', 'x']);
      expect(listOf(disk, K)).toEqual(['theirs', 'x']);
      expect(disk.rows.size).toBe(0);
      await connection.end();
      await syncAgain(session, model);
      expect(map.get(K).sort()).toEqual(['theirs', 'x']);
      expect(listOf(disk, K)).toEqual(['theirs', 'x']);
      expect(model.map(MAP).get(K).sort()).toEqual(['theirs', 'x']);
    });
  });
});
