/**
 * No request of a map's sync walk is lost (TG-SYNC-006): one the server names as failed is
 * sent again, and a remove that arrives while the walk of an LWW map runs is not undone by
 * a leaf read before it.
 */
import { HLC, LWWMap } from '@topgunbuild/core';
import type { LWWRecord } from '@topgunbuild/core';
import { TopGunClient } from '../TopGunClient';
import { logger } from '../utils/logger';
import { Disk, ServerModel, Storage, Wire, settle } from './helpers/orMapHarness';
import type { Frame, StorageCall } from './helpers/orMapHarness';

jest.mock('../connection/SingleServerProvider', () => ({
  get SingleServerProvider() {
    return jest.requireActual('./helpers/orMapHarness').Wire;
  },
}));

const LWW_BUCKET = 'MERKLE_REQ_BUCKET';
const OR_BUCKET = 'ORMAP_MERKLE_REQ_BUCKET';
const REQUESTS = ['SYNC_INIT', LWW_BUCKET, 'ORMAP_SYNC_INIT', OR_BUCKET];

interface Session {
  storage: Storage;
  wire: Wire;
  client: TopGunClient;
  /** The records of the LWW map `m` on the server. */
  lww: LWWMap<string, unknown>;
  /** The OR-Maps of the server. */
  or: ServerModel;
}

const sessions: Session[] = [];
const clock = new HLC('server', { clockSource: { now: () => Date.now() } });

function start(disk = new Disk()): Session {
  const storage = new Storage(disk);
  const wire = new Wire();
  Wire.next = wire;
  const client = new TopGunClient({ nodeId: 'device', serverUrl: 'ws://wire', storage });
  const lww = new LWWMap<string, unknown>(clock);
  const session: Session = { storage, wire, client, lww, or: new ServerModel() };
  sessions.push(session);
  return session;
}

/** The server's answer to a request of a walk. */
function answerTo({ lww, or }: Session, frame: Frame): Frame | undefined {
  if (frame.type === 'ORMAP_SYNC_INIT') return or.init(frame, false);
  if (frame.type === OR_BUCKET) return or.walk(frame);
  const tree = lww.getMerkleTree();
  if (frame.type === 'SYNC_INIT') {
    const { mapName } = frame;
    return { type: 'SYNC_RESP_ROOT', payload: { mapName, rootHash: tree.getRootHash() } };
  }
  const { mapName, path } = frame.payload;
  const node = tree.getNode(path);
  if (node && !node.entries) {
    const buckets = tree.getBuckets(path);
    return { type: 'SYNC_RESP_BUCKETS', payload: { mapName, path, buckets } };
  }
  const keys = [...(node?.entries?.keys() ?? [])];
  const records = keys.map((key) => ({ key, record: lww.getRecord(key) }));
  return { type: 'SYNC_RESP_LEAF', payload: { mapName, path, records } };
}

const nameOf = ({ type, mapName, payload }: Frame) =>
  payload ? { type, mapName: payload.mapName, path: payload.path } : { type, mapName };

const refusal = (frame: Frame, code: number): Frame => ({
  type: 'ERROR',
  payload: { code, message: 'refused', details: nameOf(frame) },
});

/**
 * Serves the requests of the walks as they come. `code` may refuse one, and `keeps` may
 * leave one unanswered: `release` then answers what was kept, as it was read before.
 */
function serve(
  session: Session,
  code: (frame: Frame) => number | undefined = () => undefined,
  keeps: (frame: Frame) => boolean = () => false,
) {
  const kept: Frame[] = [];
  let next = session.wire.sent.length;
  const run = async (): Promise<void> => {
    for (let quiet = 0; quiet < 3; quiet++) {
      await settle();
      for (; next < session.wire.sent.length; next++) {
        const frame = session.wire.sent[next];
        if (!REQUESTS.includes(frame.type)) continue;
        quiet = 0;
        const refused = code(frame);
        const said = refused ? refusal(frame, refused) : answerTo(session, frame);
        if (!refused && keeps(frame)) kept.push(said);
        else if (said) session.wire.say(said);
      }
    }
  };
  const release = async (): Promise<void> => {
    kept.splice(0).forEach((said) => session.wire.say(said));
    await run();
  };
  return { run, release, kept };
}

const sentOf = ({ wire }: Session, type: string): string[] =>
  wire.of(type).map((frame) => JSON.stringify(nameOf(frame)));

/** An event of the server for the LWW map. */
function event({ wire }: Session, key: string, record?: LWWRecord<unknown>): void {
  const eventType = record ? 'PUT' : 'REMOVE';
  const payload = { mapName: 'm', eventType, key, ...(record && { record }) };
  wire.say({ type: 'SERVER_EVENT', payload });
}

/** The walk of the LWW map, while it has a request out. */
const walkOf = ({ client }: Session) =>
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- private state of the engine
  (client as any).syncEngine.merkleSyncHandler.walks.get('m');

let errors: jest.SpyInstance;

beforeEach(() => {
  jest.useFakeTimers({ doNotFake: ['setImmediate', 'nextTick', 'queueMicrotask'] });
  jest.spyOn(Math, 'random').mockReturnValue(0);
  jest.spyOn(logger, 'warn').mockImplementation(() => undefined as never);
  errors = jest.spyOn(logger, 'error').mockImplementation(() => undefined as never);
});

afterEach(async () => {
  for (const { storage, client } of sessions.splice(0)) {
    storage.cut();
    await client.close();
  }
  jest.restoreAllMocks();
  jest.useRealTimers();
});

describe('a request of a walk that failed', () => {
  const filled = (session: Session): Session => {
    for (let i = 0; i < 40; i++) {
      session.lww.set(`k${i}`, i);
      session.or.map('o').apply(`k${i}`, session.or.record(i));
    }
    session.or.epoch = 7;
    return session;
  };
  const sizes = ({ client }: Session) => [
    client.getMap('m').size,
    client.getORMap('o').allKeys().length,
  ];
  const acks = ({ wire }: Session) => wire.of('CLIENT_APPLY_ACK').map((frame) => frame.cursor);

  test.each(REQUESTS)(
    '%s: refused once, it is sent again and the map is complete',
    async (type) => {
      const session = filled(start());
      session.client.getMap('m');
      session.client.getORMap('o');
      await settle(8);
      const refused = new Set<string>();
      const { run } = serve(session, (frame) => {
        const name = JSON.stringify(nameOf(frame));
        if (frame.type !== type || refused.has(name)) return undefined;
        refused.add(name);
        return 429;
      });
      session.wire.admit();
      await run();
      expect(refused.size).toBeGreaterThan(0);
      expect(sizes(session)).not.toEqual([40, 40]);
      if (type.startsWith('ORMAP')) expect(acks(session)).toEqual([]);

      // One round for each level of the walk, each after the shortest delay: the
      // requests in between are answered.
      for (let level = 0; level < 5; level++) {
        await jest.advanceTimersByTimeAsync(500);
        await run();
      }
      expect(sizes(session)).toEqual([40, 40]);
      expect(acks(session)).toEqual([7]);
      const counts = new Map<string, number>();
      for (const name of sentOf(session, type)) counts.set(name, (counts.get(name) ?? 0) + 1);
      for (const [name, count] of counts) expect([name, count]).toEqual([name, 2]);
      expect(errors).not.toHaveBeenCalled();
    },
  );

  test('refused always: the delay grows to 30 s, with one request per delay', async () => {
    const session = filled(start());
    session.client.getMap('m');
    session.client.getORMap('o');
    await settle(8);
    jest.mocked(Math.random).mockReturnValue(1);
    const { run } = serve(session, () => 500);
    session.wire.admit();
    await run();
    let sent = 1;
    for (const seconds of [1, 2, 4, 8, 16, 30, 30, 30]) {
      await jest.advanceTimersByTimeAsync(seconds * 1000 - 1);
      await run();
      const before = [sentOf(session, 'SYNC_INIT').length, session.wire.inits().length];
      expect([seconds, before]).toEqual([seconds, [sent, sent]]);
      await jest.advanceTimersByTimeAsync(1);
      await run();
      sent += 1;
      const after = [sentOf(session, 'SYNC_INIT').length, session.wire.inits().length];
      expect([seconds, after]).toEqual([seconds, [sent, sent]]);
    }
    expect(errors).not.toHaveBeenCalled();
  });

  test('an answered sync request makes the next delay the shortest again', async () => {
    const session = filled(start());
    session.client.getMap('m');
    await settle(8);
    let isDown = true;
    const { run } = serve(session, (frame) =>
      isDown || frame.type === LWW_BUCKET ? 503 : undefined,
    );
    session.wire.admit();
    await run();
    await jest.advanceTimersByTimeAsync(500 + 1000);
    await run();
    await jest.advanceTimersByTimeAsync(2000);
    await run();
    isDown = false;
    await jest.advanceTimersByTimeAsync(4000);
    await run();
    expect(sentOf(session, LWW_BUCKET)).toHaveLength(1);
    await jest.advanceTimersByTimeAsync(500);
    await run();
    expect(sentOf(session, LWW_BUCKET)).toHaveLength(2);
  });

  test.each([400, 403, 413, 422, 501])(
    '%d: it is not sent again and is one line per map',
    async (code) => {
      const session = filled(start());
      session.client.getMap('m');
      await settle(8);
      const { run } = serve(session, (frame) => (frame.type === LWW_BUCKET ? code : undefined));
      for (let connection = 1; connection < 3; connection++) {
        session.wire.admit();
        await run();
        await jest.advanceTimersByTimeAsync(600_000);
        await run();
        expect(sentOf(session, LWW_BUCKET)).toHaveLength(connection);
        session.wire.lose();
      }
      expect(errors).toHaveBeenCalledTimes(1);
      expect(errors.mock.calls[0][0]).toEqual({ code, mapName: 'm' });
    },
  );

  test('a refusal for good in the middle of a walk ends it: no remove is remembered after it', async () => {
    const session = filled(start());
    session.client.getMap('m');
    await settle(8);
    const { run } = serve(session, (frame) => (frame.type === LWW_BUCKET ? 403 : undefined));
    session.wire.admit();
    await run();
    expect(sentOf(session, LWW_BUCKET)).toHaveLength(1);
    expect(walkOf(session)).toBeUndefined();
    event(session, 'k1');
    await settle();
    expect(walkOf(session)).toBeUndefined();
  });

  test('a closed client repeats nothing and says nothing of it', async () => {
    const session = filled(start());
    session.client.getMap('m');
    await settle(8);
    const { run } = serve(session, () => 429);
    session.wire.admit();
    await run();
    await session.client.close();
    const lines = jest.mocked(logger.warn).mock.calls.length;
    await jest.advanceTimersByTimeAsync(60_000);
    expect(jest.mocked(logger.warn).mock.calls.slice(lines)).toEqual([]);
  });

  test('the loss of the connection ends the repeats and their delay', async () => {
    const session = filled(start());
    session.client.getMap('m');
    session.client.getORMap('o');
    await settle(8);
    let code: number | undefined = 500;
    const { run } = serve(session, (frame) => (frame.type.endsWith('INIT') ? undefined : code));
    session.wire.admit();
    await run();
    session.wire.lose();
    code = undefined;
    const sent = session.wire.sent.length;
    // The next connection is there before the delay of the lost one has run out.
    session.wire.admit();
    await run();
    const inNextConnection = session.wire.sent.slice(sent).filter((f) => REQUESTS.includes(f.type));
    await jest.advanceTimersByTimeAsync(60_000);
    await run();
    const names = inNextConnection.map((frame) => JSON.stringify(nameOf(frame)));
    expect(new Set(names).size).toBe(names.length);
    expect(session.wire.sent.slice(sent).filter((f) => REQUESTS.includes(f.type))).toHaveLength(
      names.length,
    );
    expect(sizes(session)).toEqual([40, 40]);
  });
});

describe('a remove while the walk of an LWW map runs', () => {
  const isLeaf = ({ type, payload }: Frame) => type === LWW_BUCKET && payload.path.length === 3;

  /** A session whose walk has all but its leaves, read while the server held `k`. */
  async function atItsLeaves() {
    const session = start();
    session.lww.set('k', 'old');
    session.lww.set('other', 1);
    const map = session.client.getMap<string, unknown>('m');
    await settle(8);
    const server = serve(session, undefined, isLeaf);
    session.wire.admit();
    await server.run();
    expect(server.kept).toHaveLength(2);
    return { session, map, server };
  }

  test('a leaf read before the remove and delivered after its event does not bring the key back', async () => {
    const { session, map, server } = await atItsLeaves();
    event(session, 'k');
    await settle();
    await server.release();
    expect([map.get('other'), map.get('k')]).toEqual([1, undefined]);
    expect(session.storage.disk.kv.has('m:k')).toBe(false);
    expect(walkOf(session)).toBeUndefined();
  });

  test('a write of the key after its remove stands, and an older leaf does not undo it', async () => {
    const { session, map, server } = await atItsLeaves();
    event(session, 'k');
    event(session, 'k', { value: 'new', timestamp: clock.now() });
    await server.release();
    expect(map.get('k')).toBe('new');
  });

  test('a key written again and read by a leaf is taken from the leaf', async () => {
    const session = start();
    session.lww.set('k', 'old');
    const map = session.client.getMap<string, unknown>('m');
    await settle(8);
    const server = serve(session, undefined, isLeaf);
    session.wire.admit();
    await server.run();
    event(session, 'k');
    const again = { value: 'again', timestamp: clock.now() };
    event(session, 'k', again);
    await settle();
    // The leaf was read after a third write, whose own event is still to come.
    server.kept[0].payload.records = [
      { key: 'k', record: { value: 'newest', timestamp: clock.now() } },
    ];
    await server.release();
    expect(map.get('k')).toBe('newest');
  });

  test('with a pending write that is then refused, the record of the leaf does not come back', async () => {
    const { session, map, server } = await atItsLeaves();
    map.set('k', 'mine');
    await settle(8);
    const op = session.wire.ops().find(({ key }) => key === 'k');
    event(session, 'k');
    await server.release();
    expect(map.get('k')).toBe('mine');
    const refused = { opId: String(op.id), reason: 'no', code: 403, permanent: true };
    session.wire.say({ type: 'OP_REJECTED', payload: refused });
    await settle(8);
    expect(map.get('k')).not.toBe('old');
    expect(session.storage.disk.kv.get('m:k')).not.toMatchObject({ value: 'old' });
  });

  test("the device's own acknowledged remove stands against an older leaf", async () => {
    const { session, map, server } = await atItsLeaves();
    map.remove('k');
    await settle(8);
    const op = session.wire.ops().find(({ key }) => key === 'k');
    const opId = String(op.id);
    const payload = {
      lastId: opId,
      results: [{ opId, success: true, achievedLevel: 'APPLIED' }],
      stamps: [{ opId, ...clock.now() }],
    };
    session.wire.say({ type: 'OP_ACK', payload });
    await settle(8);
    await server.release();
    expect(map.get('k')).toBeUndefined();
  });

  test('a server root of 0 ends the walk of a map with a row: nothing is asked and nothing remembered', async () => {
    const disk = new Disk();
    disk.kv.set('m:row', { value: 1, timestamp: clock.now() });
    const session = start(disk);
    const map = session.client.getMap('m');
    await settle(8);
    const { run } = serve(session);
    session.wire.admit();
    await run();
    expect(sentOf(session, 'SYNC_INIT')).toHaveLength(1);
    expect(sentOf(session, LWW_BUCKET)).toEqual([]);
    expect(walkOf(session)).toBeUndefined();
    event(session, 'row');
    await settle();
    expect(map.get('row')).toBeUndefined();
    expect(walkOf(session)).toBeUndefined();
  });
});

describe('an LWW map opened on an open connection', () => {
  const KEYS = ['a', 'k', 'z'];

  /**
   * The map of a device that has `KEYS` stored, as the server has them beside `more`, opened
   * while `held` waits.
   */
  async function opened(held: (call: StorageCall) => boolean, more: string[] = []) {
    const disk = new Disk();
    const session = start(disk);
    for (const key of KEYS) {
      const record = { value: key, timestamp: clock.now() };
      disk.kv.set(`m:${key}`, record);
      session.lww.merge(key, record);
    }
    for (const key of more) session.lww.set(key, key);
    const server = serve(session);
    session.wire.admit();
    await server.run();
    const hold = session.storage.hold(held);
    const map = session.client.getMap<string, unknown>('m');
    await hold.reached;
    await server.run();
    expect(sentOf(session, 'SYNC_INIT')).toHaveLength(1);
    expect(sentOf(session, LWW_BUCKET)).toEqual([]);
    return { session, server, hold, map, disk };
  }
  const firstRow = (call: StorageCall) => call.op === 'get' && call.key === 'm:a';

  test('is asked for at once and compared when it is loaded: what the device holds is not pulled', async () => {
    const { session, server, hold, map } = await opened(firstRow);
    hold.open();
    await server.run();
    expect(map.size).toBe(3);
    expect(sentOf(session, LWW_BUCKET)).toEqual([]);
    expect(walkOf(session)).toBeUndefined();
  });

  test('a key removed by another client while it is loaded does not stay on the device', async () => {
    const { session, server, hold, map, disk } = await opened(firstRow);
    const without = new LWWMap<string, unknown>(clock);
    for (const key of ['a', 'z']) without.merge(key, session.lww.getRecord(key)!);
    session.lww = without;
    // The server tells those that follow the map, which an init makes of this device.
    if (sentOf(session, 'SYNC_INIT').length > 0) event(session, 'k');
    await server.run();
    hold.open();
    await server.run();
    expect([map.get('a'), map.get('k')]).toEqual(['a', undefined]);
    expect(disk.kv.has('m:k')).toBe(false);
  });

  test('is compared after a load that failed', async () => {
    const { server, hold, map } = await opened(firstRow);
    hold.fail(new Error('unreadable'));
    await server.run();
    expect(KEYS.map((key) => map.get(key))).toEqual(KEYS);
  });

  test('is compared after 5 s of a load that does not end', async () => {
    const { session, server, map } = await opened((call) => call.op === 'getAllKeys');
    await jest.advanceTimersByTimeAsync(4_999);
    await server.run();
    expect(sentOf(session, LWW_BUCKET)).toEqual([]);
    await jest.advanceTimersByTimeAsync(1);
    await server.run();
    expect(KEYS.map((key) => map.get(key))).toEqual(KEYS);
  });

  test('a connection lost during the load ends its walk: the next one sends an init and asks once', async () => {
    const { session, server, hold, map } = await opened(firstRow, ['more']);
    session.wire.lose();
    session.wire.admit();
    await server.run();
    expect(sentOf(session, 'SYNC_INIT')).toHaveLength(2);
    hold.open();
    await server.run();
    expect(map.get('more')).toBe('more');
    const requests = sentOf(session, LWW_BUCKET);
    expect(new Set(requests).size).toBe(requests.length);
    expect(walkOf(session)).toBeUndefined();
  });
});
