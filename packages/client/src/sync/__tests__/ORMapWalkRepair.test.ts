/**
 * What a sync hands back to a server that lost it, and how a sync with a server that
 * holds nothing of a map ends (TG-MRK-002, TG-OR-010).
 *
 * The first half drives the handler alone against a model of the server, one response at
 * a time. The second runs the whole client on a scripted transport and a storage whose
 * calls it can hold, because which epoch is confirmed is decided over all maps.
 */
import { HLC, ORMap, hashString } from '@topgunbuild/core';
import { ORMapSyncHandler } from '../ORMapSyncHandler';
import { TopGunClient } from '../../TopGunClient';
import { Disk, ServerModel, Storage, Wire, settle } from '../../__tests__/helpers/orMapHarness';
import type { Frame } from '../../__tests__/helpers/orMapHarness';

jest.mock('../../connection/SingleServerProvider', () => ({
  get SingleServerProvider() {
    return jest.requireActual('../../__tests__/helpers/orMapHarness').Wire;
  },
}));

const MAP = 'tags';

/** The path of a key's leaf. */
const pathOf = (key: string): string => hashString(key).toString(16).padStart(8, '0').slice(0, 3);

const byLeaf = new Map<string, string[]>();
for (let i = 0; i < 12_000; i++) {
  const path = pathOf(`key-${i}`);
  byLeaf.set(path, [...(byLeaf.get(path) ?? []), `key-${i}`]);
}
/** `count` keys whose path shares exactly the first `shared` digits with that of `with_`. */
function keysSharing(shared: number, with_: string, count: number): string[] {
  const path = pathOf(with_);
  const keys = [...byLeaf]
    .filter(
      ([at]) =>
        at.startsWith(path.slice(0, shared)) && (shared === 3 || at[shared] !== path[shared]),
    )
    .flatMap(([, list]) => list)
    .filter((key) => key !== with_);
  return keys.slice(0, count);
}
const [ANCHOR] = [...byLeaf.values()].find((keys) => keys.length >= 4)!;

const isPush = (frame: Frame) => frame.type === 'ORMAP_PUSH_DIFF';

/** A client that is in sync with the server but for what a test changes on either side. */
function pair() {
  const server = new ServerModel();
  const map = new ORMap<string, string>(new HLC('client'));
  const sent: Frame[] = [];
  const persist = jest.fn(async () => undefined);
  const onFullResync = jest.fn<Promise<void>, [string]>().mockResolvedValue(undefined);
  const confirmed: number[] = [];
  const handler = new ORMapSyncHandler({
    getMap: () => map,
    sendMessage: (frame) => sent.push(frame) > 0,
    hlc: new HLC('client'),
    onTimestampUpdate: async () => undefined,
    persistKey: persist,
    persistTombstones: persist,
    persistKeyTombstones: persist,
    getPendingRemoveTagsByKey: () => new Map(),
    onCoveringEpochApplied: (_name, epoch) => confirmed.push(epoch),
    onFullResync,
    getClaimedEpoch: () => 0,
  });
  /** Records both sides hold. */
  const share = (...keys: string[]) => {
    for (const key of keys) server.map(MAP).apply(key, map.add(key, `${key} shared`));
  };
  /** The keys of a removed value whose tombstone the server does not hold either. */
  const holdTombstoneOnly = (key: string) => {
    map.add(key, 'removed');
    map.remove(key, 'removed');
  };
  const answer = async (frame: Frame): Promise<void> => {
    const { payload } = frame;
    if (frame.type === 'ORMAP_SYNC_RESP_ROOT') await handler.handleORMapSyncRespRoot(payload);
    else if (frame.type === 'ORMAP_SYNC_RESP_LEAF') await handler.handleORMapSyncRespLeaf(payload);
    else await handler.handleORMapSyncRespBuckets(payload);
  };
  /** One sync to its end; the pushes each response gave, by the kind and path of the response. */
  const sync = async (fullResync = false) => {
    sent.length = 0;
    handler.sendSyncInit(MAP, 0);
    const pushes: Record<string, Frame[]> = {};
    let next: Frame | undefined = server.init(sent.shift(), fullResync);
    while (next) {
      await answer(next);
      const given = sent.filter(isPush);
      for (const push of given) server.push(push);
      if (given.length > 0) pushes[next.payload.path ?? 'root'] = given;
      const request = sent.filter((frame) => !isPush(frame));
      sent.length = 0;
      requests.push(...request.map((frame) => frame.payload.path));
      waiting.push(...request.map((frame) => server.walk(frame)!));
      next = waiting.shift();
    }
    return pushes;
  };
  const waiting: Frame[] = [];
  const requests: string[] = [];
  return {
    server,
    map,
    sent,
    persist,
    handler,
    onFullResync,
    confirmed,
    requests,
    share,
    holdTombstoneOnly,
    answer,
    sync,
  };
}

const pushedKeys = (pushes: Frame[]): string[] =>
  pushes.flatMap((push) => push.payload.entries.map((entry: Frame) => entry.key)).sort();

describe('a walk pushes everything the server lacks', () => {
  /** What the server lacks beside ANCHOR, a key held only by a tombstone, and the response that shows it. */
  const cases: Array<[string, string[], string, string]> = [
    ['a branch at depth 1', keysSharing(0, ANCHOR, 2), keysSharing(0, ANCHOR, 3)[2], ''],
    [
      'a branch at depth 2',
      keysSharing(1, ANCHOR, 2),
      keysSharing(1, ANCHOR, 3)[2],
      pathOf(ANCHOR).slice(0, 1),
    ],
    [
      'a branch at depth 3',
      keysSharing(2, ANCHOR, 2),
      keysSharing(2, ANCHOR, 3)[2],
      pathOf(ANCHOR).slice(0, 2),
    ],
    [
      'keys of a leaf it has',
      keysSharing(3, ANCHOR, 2),
      keysSharing(3, ANCHOR, 3)[2],
      pathOf(ANCHOR),
    ],
  ];

  test.each(cases)(
    '%s: every live record goes in one push of one response, and the next walk pushes nothing',
    async (_what, lost, removed, at) => {
      const { server, map, share, holdTombstoneOnly, sync } = pair();
      share(ANCHOR);
      for (const key of lost) {
        map.add(key, 'one');
        map.add(key, 'two');
      }
      holdTombstoneOnly(removed);

      const pushes = await sync();

      expect(Object.keys(pushes)).toEqual([at]);
      expect(pushes[at]).toHaveLength(1);
      // Not the anchor: both sides hold it, also where its leaf is walked.
      expect(pushedKeys(pushes[at])).toEqual([...lost].sort());
      for (const key of lost) expect(server.map(MAP).get(key).sort()).toEqual(['one', 'two']);
      expect(server.map(MAP).getMerkleTree().getRootHash()).toBe(map.getMerkleTree().getRootHash());
      expect(await sync()).toEqual({});
    },
  );

  test('the whole map: a zero root is answered with one push and with no request', async () => {
    const { server, map, confirmed, requests, holdTombstoneOnly, sync } = pair();
    const lost = [ANCHOR, ...keysSharing(0, ANCHOR, 2), ...keysSharing(2, ANCHOR, 1)].sort();
    for (const key of lost) map.add(key, 'one');
    holdTombstoneOnly('removed-only');

    const pushes = await sync();

    expect(Object.keys(pushes)).toEqual(['root']);
    expect(pushes.root).toHaveLength(1);
    expect(pushedKeys(pushes.root)).toEqual(lost);
    expect(requests).toEqual([]);
    expect(confirmed).toEqual([server.epoch]);
    expect(server.map(MAP).getMerkleTree().getRootHash()).toBe(map.getMerkleTree().getRootHash());
    expect(await sync()).toEqual({});
  });

  test('three children of one response go in one push', async () => {
    const { map, share, sync } = pair();
    share(ANCHOR);
    const children = new Map<string, string>();
    for (const key of keysSharing(0, ANCHOR, 200)) children.set(pathOf(key)[0], key);
    const lost = [...children.values()].slice(0, 3).sort();
    for (const key of lost) map.add(key, 'one');

    const pushes = await sync();

    expect(Object.keys(pushes)).toEqual(['']);
    expect(pushes['']).toHaveLength(1);
    expect(pushedKeys(pushes[''])).toEqual(lost);
  });

  test.each([
    ['a zero root', 0, false],
    ['a branch', 0, true],
    ['a leaf that leaves the keys out', 3, true],
  ])('%s: a record whose TTL has passed is not pushed', async (_what, shared, hasAnchor) => {
    const { server, map, share, sync } = pair();
    if (hasAnchor) share(ANCHOR);
    const [mixed, expiredOnly] = keysSharing(shared, ANCHOR, 2);
    const past = new HLC('client', { clockSource: { now: () => Date.now() - 10_000 } });
    const expire = (key: string) => {
      const timestamp = past.now();
      map.apply(key, { value: 'old', timestamp, tag: HLC.toString(timestamp), ttlMs: 1_000 });
    };
    expire(mixed);
    expire(expiredOnly);
    // The TTL of this one still runs.
    map.add(mixed, 'live', 60_000);

    const pushes = Object.values(await sync()).flat();

    expect(pushes).toHaveLength(1);
    expect(pushedKeys(pushes).filter((key) => key !== ANCHOR)).toEqual([mixed]);
    expect(server.map(MAP).getRecords(mixed)).toHaveLength(1);
    expect(server.map(MAP).get(mixed)).toEqual(['live']);
  });

  test('a listed key goes without its expired records, and a lost remove is still handed back', async () => {
    const { server, map, share, sync } = pair();
    share(ANCHOR);
    const served = map.getRecords(ANCHOR)[0];
    map.applyTombstone(served.tag, ANCHOR);
    const timestamp = { ...served.timestamp, millis: served.timestamp.millis - 10_000 };
    map.apply(ANCHOR, { value: 'old', timestamp, tag: HLC.toString(timestamp), ttlMs: 1_000 });

    const pushes = Object.values(await sync()).flat();

    expect(pushes.map((push) => push.payload.entries)).toEqual([
      [{ key: ANCHOR, records: [], tombstones: [served.tag] }],
    ]);
    expect(server.map(MAP).get(ANCHOR)).toEqual([]);
  });

  test('a device that pulls a whole map sends none of it back', async () => {
    const { server, map, sync } = pair();
    const keys = [...byLeaf.keys()].slice(0, 300).map((path) => byLeaf.get(path)![0]);
    for (const key of keys) server.map(MAP).apply(key, server.record(`${key} served`));
    server.tombstone(MAP, keys[0], 'a-removed-tag');

    expect(await sync()).toEqual({});
    expect(map.allKeys().sort()).toEqual([...keys].sort());
    expect(map.getMerkleTree().getRootHash()).toBe(server.map(MAP).getMerkleTree().getRootHash());
  });

  test('a listed key of which the device holds one more record goes whole, its leaf neighbour not', async () => {
    const { server, map, share, sync } = pair();
    const [neighbour] = keysSharing(3, ANCHOR, 1);
    share(ANCHOR, neighbour);
    map.add(ANCHOR, 'own');

    const pushes = Object.values(await sync()).flat();

    expect(pushes.map((push) => push.payload.entries)).toEqual([
      [{ key: ANCHOR, records: map.getRecords(ANCHOR), tombstones: [] }],
    ]);
    expect(map.getRecords(ANCHOR)).toHaveLength(2);
    expect(server.map(MAP).get(ANCHOR).sort()).toEqual([`${ANCHOR} shared`, 'own']);
  });

  /**
   * A walk of a server whose push was cut after it had changed the memory: the root and the
   * buckets come from the index, which lacks the change, the leaves from memory, which has it.
   * A push that is not cut puts its keys into both.
   */
  async function walkOverIndex(
    { server, sent, handler, answer }: ReturnType<typeof pair>,
    index: ServerModel,
  ): Promise<Frame[]> {
    sent.length = 0;
    handler.sendSyncInit(MAP, 0);
    const pushes: Frame[] = [];
    const replies: Frame[] = [index.init(sent.shift(), false)];
    for (let next = replies.shift(); next; next = replies.shift()) {
      await answer(next);
      for (const frame of sent.splice(0)) {
        if (isPush(frame)) {
          pushes.push(frame);
          server.push(frame);
          index.push(frame);
          continue;
        }
        const reply = index.walk(frame);
        for (const entry of reply?.payload.entries ?? []) {
          entry.records = server.map(MAP).getRecords(entry.key);
          entry.tombstones = [...server.map(MAP).getKeyTombstones(entry.key)];
        }
        if (reply) replies.push(reply);
      }
    }
    return pushes;
  }

  test.each(['record', 'remove'])(
    'a %s whose push was cut in the server goes again, and the other devices can find it',
    async (what) => {
      const both = pair();
      const { server, map, share } = both;
      const index = new ServerModel();
      const [neighbour] = keysSharing(3, ANCHOR, 1);
      share(ANCHOR, neighbour);
      for (const key of [ANCHOR, neighbour]) index.map(MAP).apply(key, map.getRecords(key)[0]);
      if (what === 'record') {
        server.map(MAP).apply(ANCHOR, map.add(ANCHOR, 'cut'));
      } else {
        const [tag] = map.remove(ANCHOR, `${ANCHOR} shared`);
        server.tombstone(MAP, ANCHOR, tag);
      }
      const rootOf = (of: ORMap<string, unknown>) => of.getMerkleTree().getRootHash();
      expect(rootOf(index.map(MAP))).not.toBe(rootOf(map));

      const pushes = await walkOverIndex(both, index);
      expect(pushedKeys(pushes)).toEqual([ANCHOR, neighbour].sort());
      expect(rootOf(index.map(MAP))).toBe(rootOf(map));
      expect(index.map(MAP).get(ANCHOR)).toHaveLength(what === 'record' ? 2 : 0);
      expect(await walkOverIndex(both, index)).toEqual([]);
    },
  );

  test('a full resync pushes nothing', async () => {
    const { map, share, onFullResync, sync } = pair();
    share(ANCHOR);
    // What outlives the reset: a write the server has not answered, or an event it sent.
    onFullResync.mockImplementation(async () => {
      map.add(keysSharing(0, ANCHOR, 1)[0], 'kept');
      map.add(keysSharing(3, ANCHOR, 1)[0], 'kept');
      map.add(ANCHOR, 'a second value of a listed key');
    });

    expect(await sync(true)).toEqual({});
  });

  test.each([
    ['root', 0, 0],
    ['bucket', 1, 0],
    ['leaf', 4, 3],
  ])(
    'nothing is pushed or confirmed for a %s response whose connection is lost while it is stored',
    async (_kind, responsesBefore, shared) => {
      const h = pair();
      if (responsesBefore > 0) h.share(ANCHOR);
      const [lost] = keysSharing(shared, ANCHOR, 1);
      h.map.add(lost, 'one');
      // An attribution to clear, so that every response has something to store.
      h.map.add(lost, 'gone');
      h.map.remove(lost, 'gone');
      h.handler.sendSyncInit(MAP, 0);
      let frame = h.server.init(h.sent.shift(), false);
      for (let i = 0; i < responsesBefore; i++) {
        await h.answer(frame);
        frame = h.server.walk(h.sent.pop())!;
      }
      h.sent.length = 0;
      let stored!: () => void;
      const parked = new Promise<undefined>((resolve) => (stored = () => resolve(undefined)));
      h.persist.mockClear();
      h.persist.mockReturnValue(parked);
      const handled = h.answer(frame);
      expect(h.persist).toHaveBeenCalled();

      h.handler.onConnectionLost();
      stored();
      await handled;

      expect(h.sent.filter(isPush)).toEqual([]);
      expect(h.confirmed).toEqual([]);
    },
  );

  test('a zero root whose push loses the connection confirms nothing', async () => {
    const h = pair();
    h.map.add(ANCHOR, 'one');
    h.handler.sendSyncInit(MAP, 0);
    const root = h.server.init(h.sent.shift(), false);
    h.sent.push = (...frames: Frame[]) => {
      h.handler.onConnectionLost();
      return Array.prototype.push.apply(h.sent, frames);
    };

    await h.answer(root);

    expect(h.sent.filter(isPush)).toHaveLength(1);
    expect(h.confirmed).toEqual([]);
  });
});

/**
 * The epoch a device confirms, over all its maps, when it is answered with a full resync.
 * The server admits it by the ACK that reaches the epoch of that connection, and gates it
 * at every init until then.
 */
describe('a full resync of a server that holds nothing of one map', () => {
  const FULL = 'full';
  const EMPTY = 'empty';
  let client: TopGunClient;

  afterEach(async () => {
    await client.close();
  });

  function device(lists: Record<string, string[]>) {
    const server = new ServerModel();
    server.map(FULL).apply('k', server.record('theirs'));
    const gone = server.record('gone');
    server.map(FULL).apply('k', gone);
    server.tombstone(FULL, 'k', gone.tag);

    const disk = new Disk();
    for (const [name, keys] of Object.entries(lists)) {
      disk.seedMap(name, Object.fromEntries(keys.map((key) => [key, [server.record('old')]])));
    }
    const storage = new Storage(disk);
    const wire = new Wire();
    Wire.next = wire;
    client = new TopGunClient({ serverUrl: 'ws://wire', nodeId: 'device', storage });
    let taken = 0;
    let cursor = 0;
    const gated: Record<string, boolean> = {};
    const connect = () => {
      server.newConnection();
      taken = wire.sent.length;
      wire.admit();
    };
    /** Handles what the client sends until it sends nothing more. */
    const serve = async (losesAck = false) => {
      await settle();
      while (taken < wire.sent.length) {
        const frame = wire.sent[taken++];
        if (frame.type === 'ORMAP_SYNC_INIT') {
          gated[frame.mapName] = cursor === 0 || frame.claimedEpoch < cursor;
          wire.say(server.init(frame, gated[frame.mapName]));
        } else if (frame.type === 'ORMAP_MERKLE_REQ_BUCKET') {
          // A path of an empty tree gets no answer.
          const answer = server.walk(frame);
          if (answer) wire.say(answer);
        } else if (frame.type === 'CLIENT_APPLY_ACK') {
          if (losesAck) return wire.lose();
          cursor = frame.cursor;
        }
        await settle();
      }
    };
    const acks = () => wire.of('CLIENT_APPLY_ACK').map((frame) => frame.cursor);
    return { server, storage, wire, gated, connect, serve, acks };
  }

  test.each([
    ['the snapshot of the full map', (op: string, key: string) => op === 'put' && key === 'full:k'],
    [
      'the removal of what the empty map held',
      (op: string, key: string) => op === 'remove' && key === 'empty:lost',
    ],
  ])(
    'the epoch is confirmed once both maps are stored (%s held), without a request for the empty one',
    async (_what, isHeld) => {
      const { server, storage, wire, gated, connect, serve, acks } = device({
        [FULL]: ['k'],
        [EMPTY]: ['lost'],
      });
      const hold = storage.hold(({ op, key }) => isHeld(op, key));
      connect();
      await serve();
      expect(gated).toEqual({ [FULL]: true, [EMPTY]: true });
      expect(hold.held).toHaveLength(1);
      expect(acks()).toEqual([]);

      hold.open();
      await serve();
      const requested = wire.of('ORMAP_MERKLE_REQ_BUCKET').map((frame) => frame.payload.mapName);
      expect(new Set(requested)).toEqual(new Set([FULL]));
      expect(acks()).toEqual([server.epoch]);
      expect(client.getORMap(EMPTY).allKeys()).toEqual([]);

      wire.lose();
      connect();
      await serve();
      expect(gated).toEqual({ [FULL]: false, [EMPTY]: false });
    },
  );

  test('an ACK lost with its connection is sent again by the resync of the next one', async () => {
    const { server, wire, gated, connect, serve, acks } = device({ [FULL]: ['k'] });
    connect();
    await serve(true);
    expect(acks()).toEqual([server.epoch]);

    connect();
    await serve();
    expect(gated).toEqual({ [FULL]: true });
    expect(acks()).toEqual([server.epoch, server.epoch]);

    wire.lose();
    connect();
    await serve();
    expect(gated).toEqual({ [FULL]: false });
  });
});
