/**
 * Each open map is asked for once per connection, whenever it is opened (TG-SYNC-006),
 * and an OR-Map opened late holds the confirmed epoch back until it is synced
 * (TG-MRK-002).
 */
import { LWWMap } from '@topgunbuild/core';
import { TopGunClient } from '../TopGunClient';
import { logger } from '../utils/logger';
import { Disk, ServerModel, Storage, Wire, settle } from './helpers/orMapHarness';
import type { Frame, StorageCall } from './helpers/orMapHarness';

jest.mock('../connection/SingleServerProvider', () => ({
  get SingleServerProvider() {
    return jest.requireActual('./helpers/orMapHarness').Wire;
  },
}));

type Kind = 'lww' | 'or';
const KINDS: Kind[] = ['lww', 'or'];
const INIT = { lww: 'SYNC_INIT', or: 'ORMAP_SYNC_INIT' };

interface Session {
  storage: Storage;
  wire: Wire;
  client: TopGunClient;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine is private to the client
  engine: any;
}

const sessions: Session[] = [];

function start(disk = new Disk()): Session {
  const storage = new Storage(disk);
  const wire = new Wire();
  Wire.next = wire;
  const client = new TopGunClient({ nodeId: 'device', serverUrl: 'ws://wire', storage });
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the engine is private to the client
  const session = { storage, wire, client, engine: (client as any).syncEngine };
  sessions.push(session);
  return session;
}

const open = ({ client }: Session, kind: Kind, name: string) =>
  kind === 'lww' ? client.getMap(name) : client.getORMap(name);

/** How many inits of `kind` were sent for `name`. */
const inits = ({ wire }: Session, kind: Kind, name: string): number =>
  wire.of(INIT[kind]).filter((frame) => frame.mapName === name).length;

/** Runs `then` once, in the listeners of the step that admits the next connection. */
function whenAdmitted({ engine }: Session, then: () => void): void {
  const off = engine.onConnectionStateChange((event: { to: string }) => {
    if (event.to !== 'SYNCING') return;
    off();
    then();
  });
}

const acks = ({ wire }: Session): number[] =>
  wire.of('CLIENT_APPLY_ACK').map((frame) => frame.cursor);

/** Answers the frames of the walks sent since the last call, but for those `keeps` takes. */
function server(session: Session, model: ServerModel) {
  let next = 0;
  let kept: Frame[] = [];
  const answer = (frame: Frame): void => {
    const said = frame.type === INIT.or ? model.init(frame, false) : model.walk(frame);
    if (said) session.wire.say(said);
  };
  const serve = async (keeps: (frame: Frame) => boolean = () => false): Promise<void> => {
    for (let quiet = 0; quiet < 3; quiet++) {
      await settle();
      for (; next < session.wire.sent.length; next++) {
        const frame = session.wire.sent[next];
        if (frame.type !== INIT.or && frame.type !== 'ORMAP_MERKLE_REQ_BUCKET') continue;
        quiet = 0;
        if (keeps(frame)) kept.push(frame);
        else answer(frame);
      }
    }
  };
  /** Answers what was kept and `which` takes, and all that follows from it. */
  const release = async (which: (frame: Frame) => boolean = () => true): Promise<void> => {
    const due = kept.filter(which);
    kept = kept.filter((frame) => !due.includes(frame));
    due.forEach(answer);
    await serve();
  };
  return { serve, release };
}

/** The read of the held maps, and of nothing a map's own load waits for. */
const readsHeldMaps = (call: StorageCall): boolean =>
  call.op === 'getMeta' && call.key === '__sys__:ormapBackfillDone';

const mapOf = (frame: Frame): string => frame.mapName ?? frame.payload.mapName;

beforeEach(() => {
  jest.useFakeTimers({ doNotFake: ['setImmediate', 'nextTick', 'queueMicrotask'] });
});

afterEach(async () => {
  for (const { storage, client } of sessions.splice(0)) {
    storage.cut();
    await client.close();
  }
  jest.restoreAllMocks();
  jest.useRealTimers();
});

describe('one sync init per open map and connection', () => {
  test.each(KINDS)('%s: opened before, during and after the admission', async (kind) => {
    const session = start();
    const { wire, storage } = session;
    open(session, kind, 'before');
    await settle(8);
    const hold = storage.hold(readsHeldMaps);
    whenAdmitted(session, () => open(session, kind, 'in-the-listener'));
    wire.admit();
    await hold.reached;
    open(session, kind, 'during-the-read');
    await settle();
    // An LWW map waits for nothing, an OR-Map for the maps this device holds.
    const early = kind === 'lww' ? 1 : 0;
    const names = ['before', 'in-the-listener', 'during-the-read'];
    for (const name of names) expect([name, inits(session, kind, name)]).toEqual([name, early]);

    hold.open();
    await settle(8);
    open(session, kind, 'after');
    open(session, kind, 'after');
    names.push('after');
    await settle(8);
    for (const name of names) expect([name, inits(session, kind, name)]).toEqual([name, 1]);
  });

  test.each(KINDS)('%s: once more on the next connection, in the same order', async (kind) => {
    const session = start();
    const { wire, storage } = session;
    open(session, kind, 'before');
    wire.admit();
    await settle(8);
    open(session, kind, 'after');
    await settle(8);

    wire.lose();
    open(session, kind, 'offline');
    await settle(8);
    expect(wire.of(INIT[kind])).toHaveLength(2);

    const hold = storage.hold(readsHeldMaps);
    whenAdmitted(session, () => open(session, kind, 'in-the-listener'));
    wire.admit();
    await hold.reached;
    await settle(8);
    // The maps held on the lost connection say nothing about this one.
    expect(wire.of(INIT[kind])).toHaveLength(kind === 'lww' ? 6 : 2);
    hold.open();
    await settle(8);
    const counts = { before: 2, after: 2, offline: 1, 'in-the-listener': 1 };
    for (const [name, count] of Object.entries(counts)) {
      expect([name, inits(session, kind, name)]).toEqual([name, count]);
    }
  });

  test.each(KINDS)(
    '%s: an init the transport did not take goes on the next connection',
    async (kind) => {
      const session = start();
      const { wire } = session;
      wire.admit();
      await settle(8);
      jest.spyOn(logger, 'warn').mockImplementation(() => undefined as never);
      wire.onSend = (frame) => {
        if (frame.type === INIT[kind]) throw new Error('not taken');
      };
      open(session, kind, 'm');
      await settle(8);
      expect(inits(session, kind, 'm')).toBe(0);

      wire.onSend = () => undefined;
      wire.lose();
      wire.admit();
      await settle(8);
      expect(inits(session, kind, 'm')).toBe(1);
    },
  );

  test.each(KINDS)(
    '%s: an init whose connection is lost while it is handed over goes on the next connection',
    async (kind) => {
      const session = start();
      const { wire, engine } = session;
      const map = open(session, kind, 'early');
      await settle(8);
      const beginNote = jest.spyOn(engine.orMapStorage, 'beginNote');
      let left = 1;
      wire.onSend = (frame) => {
        // The transport takes the frame and reports the loss before it returns.
        if (frame.type === INIT[kind] && left-- > 0) wire.lose();
      };
      wire.admit();
      await settle(8);
      expect(inits(session, kind, 'early')).toBe(1);
      expect(engine.askedMaps.has(map)).toBe(false);
      expect(beginNote).not.toHaveBeenCalled();
      wire.admit();
      await settle(8);
      expect(inits(session, kind, 'early')).toBe(2);

      left = 1;
      open(session, kind, 'late');
      await settle(8);
      expect(inits(session, kind, 'late')).toBe(1);
      wire.admit();
      await settle(8);
      expect(inits(session, kind, 'late')).toBe(2);
    },
  );

  test('an OR-Map opened after the read of the held maps failed is asked for, on the next connection only after its read', async () => {
    jest.spyOn(logger, 'error').mockImplementation(() => undefined as never);
    const session = start();
    const { wire, storage } = session;
    const failing = storage.hold(readsHeldMaps);
    failing.fail(new Error('no listing'));
    wire.admit();
    await settle(8);
    open(session, 'or', 'late');
    await settle(8);
    expect(inits(session, 'or', 'late')).toBe(1);

    storage.gate = () => undefined;
    const hold = storage.hold(readsHeldMaps);
    wire.lose();
    whenAdmitted(session, () => open(session, 'or', 'in-the-listener'));
    wire.admit();
    await hold.reached;
    await settle(8);
    expect(wire.of(INIT.or)).toHaveLength(1);
    hold.open();
    await settle(8);
    expect(inits(session, 'or', 'late')).toBe(2);
    expect(inits(session, 'or', 'in-the-listener')).toBe(1);
  });

  test('an LWW map that takes the name of a stored OR-Map gets an init of its own', async () => {
    const disk = new Disk();
    disk.seedMap('m', {});
    const session = start(disk);
    session.wire.admit();
    await settle(8);
    expect(inits(session, 'or', 'm')).toBe(1);
    expect(open(session, 'lww', 'm')).toBeInstanceOf(LWWMap);
    await settle(8);
    expect(inits(session, 'lww', 'm')).toBe(1);
  });

  test('an OR-Map opened at any step of the read of the held maps is asked for once and held', async () => {
    for (let steps = 0; steps < 24; steps++) {
      const session = start();
      const hold = session.storage.hold(readsHeldMaps);
      session.wire.admit();
      await hold.reached;
      hold.open();
      for (let step = 0; step < steps; step++) await null;
      open(session, 'or', 'm');
      await settle(8);
      expect([steps, inits(session, 'or', 'm')]).toEqual([steps, 1]);
      expect([steps, session.engine.heldOrMapNames.has('m')]).toEqual([steps, true]);
    }
  });
});

describe('the confirmed epoch and an OR-Map opened late', () => {
  /** A server that holds a value and `epoch` for each of `names`. */
  function model(epoch: number, ...names: string[]): ServerModel {
    const at = new ServerModel();
    for (const name of names) at.map(name).apply('k', at.record(`of ${name}`));
    at.epoch = epoch;
    return at;
  }

  test.each(['a', 'c'])(
    'opened while another walk is out, the walk of %s the last to drain: nothing is confirmed before, then the lower epoch',
    async (last) => {
      const session = start();
      const at = model(5, 'a', 'c');
      const { serve, release } = server(session, at);
      const isWalk = (frame: Frame, name: string) =>
        frame.type !== INIT.or && mapOf(frame) === name;
      const a = session.client.getORMap<string, string>('a');
      await settle(8);
      session.wire.admit();
      await serve((frame) => isWalk(frame, 'a'));
      expect(session.wire.of('ORMAP_MERKLE_REQ_BUCKET')).toHaveLength(1);

      at.epoch = 9;
      const c = session.client.getORMap<string, string>('c');
      await serve((frame) => isWalk(frame, 'c'));
      expect(acks(session)).toEqual([]);
      await release((frame) => mapOf(frame) !== last);
      expect([a.get('k'), c.get('k')]).toEqual(last === 'a' ? [[], ['of c']] : [['of a'], []]);
      expect(acks(session)).toEqual([]);

      await release();
      expect([a.get('k'), c.get('k')]).toEqual([['of a'], ['of c']]);
      expect(acks(session)).toEqual([5]);
    },
  );

  test('the first OR-Map of the device, opened on an open connection, is confirmed after its walk', async () => {
    const session = start();
    const { serve } = server(session, model(4, 'c'));
    session.wire.admit();
    await serve();
    const c = session.client.getORMap<string, string>('c');
    await serve();
    expect(c.get('k')).toEqual(['of c']);
    expect(acks(session)).toEqual([4]);
  });

  test('opened after an epoch was confirmed: no later and no lower one follows', async () => {
    const session = start();
    const at = model(5, 'a', 'c');
    const { serve } = server(session, at);
    session.client.getORMap('a');
    await settle(8);
    session.wire.admit();
    await serve();
    expect(acks(session)).toEqual([5]);

    at.epoch = 9;
    const c = session.client.getORMap<string, string>('c');
    await serve();
    expect(c.get('k')).toEqual(['of c']);
    expect(acks(session)).toEqual([5]);
  });

  test('an epoch whose tombstone is only in an unanswered leaf is never confirmed', async () => {
    const session = start();
    const at = new ServerModel();
    // Two keys of different top buckets: one leaf is answered, the other is not.
    const removed = at.record('removed');
    at.map('c').apply('a', at.record('kept'));
    at.map('c').apply('x', removed);
    const epoch = at.tombstone('c', 'x', removed.tag);
    const tree = at.map('c').getMerkleTree();
    const paths = Object.keys(tree.getBuckets(''));
    expect(paths).toHaveLength(2);
    const pathOfRemoved = paths.find((path) => holdsKey(tree, path, 'x'))!;

    const { serve, release } = server(session, at);
    session.wire.admit();
    await serve();
    const c = session.client.getORMap<string, string>('c');
    await serve((frame) => frame.type !== INIT.or && frame.payload.path.startsWith(pathOfRemoved));
    expect(c.get('a')).toEqual(['kept']);
    expect(c.isTombstoned(removed.tag)).toBe(false);
    expect(acks(session)).toEqual([]);

    await release();
    expect(c.isTombstoned(removed.tag)).toBe(true);
    expect(acks(session)).toEqual([epoch]);
  });

  /** Whether the tree has `key` in a leaf below `path`. */
  function holdsKey(
    tree: ReturnType<ReturnType<ServerModel['map']>['getMerkleTree']>,
    path: string,
    key: string,
  ): boolean {
    const node = tree.getNode(path);
    if (node?.entries) return node.entries.has(key);
    return Object.keys(tree.getBuckets(path)).some((child) => holdsKey(tree, path + child, key));
  }
});
