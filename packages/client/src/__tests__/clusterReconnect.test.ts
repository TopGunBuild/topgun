/**
 * What a cluster client does when it loses its connections: after a silent network, a login,
 * a refusal, an outage. The client and its `ClusterClient` are real, the nodes are scripted.
 *
 * `SEEDS=1-100` runs more of the random outages.
 */
import { deserialize, serialize } from '@topgunbuild/core';
import type { ClusterClientConfig } from '@topgunbuild/core';
import { TopGunClient } from '../TopGunClient';
import { ClusterClient } from '../cluster';
import { logger } from '../utils/logger';
import { Disk, Storage } from './helpers/orMapHarness';
import type { Frame } from './helpers/orMapHarness';

/** What an attempt to reach a node that is away comes to, in the order of the events. */
type Failure = ('error' | 'close')[];

/** One node: what it does with a connection, and the writes it has. */
class Node {
  static all: Node[] = [];
  static failure: Failure = ['error', 'close'];
  /** Connections made while the node had one already. */
  static doubles = 0;

  readonly host = `node-${Node.all.length}`;
  readonly url = `ws://${this.host}`;
  readonly sockets: Socket[] = [];
  /** When each attempt was made. */
  readonly tries: number[] = [];
  readonly keys = new Set<string>();
  /** `silent`: a connection neither opens nor fails. */
  mode: 'up' | 'away' | 'silent' = 'up';
  /** Hears nothing and says nothing, on a connection that stays open. */
  isMute = false;
  /** How many more `new WebSocket()` throw. */
  throws = 0;
  /** `close()` of a connection that is not open yet throws. */
  isCloseThrowing = false;
  onAuth?: (socket: Socket) => void;
  onOpen?: (socket: Socket) => void;

  constructor() {
    Node.all.push(this);
  }

  get live(): Socket[] {
    return this.sockets.filter((socket) => socket.readyState !== Socket.CLOSED);
  }
  say(message: Frame): void {
    for (const socket of this.live) socket.say(message);
  }
  cut(): void {
    for (const socket of this.live) socket.end();
  }
  leave(): void {
    this.mode = Node.failure.length > 0 ? 'away' : 'silent';
    this.cut();
  }
}

/** The client's end of a connection to a node. */
class Socket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 3;

  readyState = Socket.CONNECTING;
  binaryType = 'blob';
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer }) => void) | null = null;
  onerror: ((error: unknown) => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  /** Everything the client sent, heard or not. */
  readonly sent: Frame[] = [];
  closedAt?: number;
  private readonly node: Node;

  constructor(url: string) {
    // The single-server client adds a parameter to the address.
    this.node = Node.all.find((node) => node.host === new URL(url).host)!;
    this.node.tries.push(Date.now());
    if (this.node.throws > 0) {
      this.node.throws--;
      throw new Error('no WebSocket yet');
    }
    if (this.node.live.length > 0) Node.doubles++;
    this.node.sockets.push(this);
    setTimeout(() => {
      if (this.readyState !== Socket.CONNECTING || this.node.mode === 'silent') return;
      if (this.node.mode === 'away') return this.fail();
      this.readyState = Socket.OPEN;
      this.onopen?.();
      if (this.node.onAuth) this.say({ type: 'AUTH_REQUIRED' });
      this.node.onOpen?.(this);
    }, 1);
  }

  private shut(): void {
    this.readyState = Socket.CLOSED;
    this.closedAt = Date.now();
  }
  private fail(): void {
    this.shut();
    for (const event of Node.failure) this[`on${event}`]?.({ code: 1006 });
  }
  /** The node ends the connection. */
  end(): void {
    if (this.readyState === Socket.CLOSED) return;
    this.shut();
    this.onclose?.({ code: 1006 });
  }
  /** The client ends it, and is told so later, as in a browser. */
  close(): void {
    if (this.readyState === Socket.CLOSED) return;
    if (this.readyState === Socket.CONNECTING && this.node.isCloseThrowing) {
      this.shut();
      throw new Error('not open yet');
    }
    this.shut();
    setTimeout(() => this.onclose?.({ code: 1006 }), 1);
  }
  say(message: Frame): void {
    if (this.readyState !== Socket.OPEN || this.node.isMute) return;
    this.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
  }
  send(data: Uint8Array): void {
    if (this.readyState === Socket.CONNECTING) throw new Error('not open yet');
    if (this.readyState === Socket.CLOSED) return;
    const frame = deserialize<Frame>(data);
    this.sent.push(frame);
    if (this.node.isMute) return;
    if (frame.type === 'AUTH') this.node.onAuth?.(this);
    if (frame.type === 'PING') this.say({ type: 'PONG', timestamp: frame.timestamp });
    if (frame.type !== 'OP_BATCH' || frame.payload.ops.length === 0) return;
    const ops: { id: string; key: string }[] = frame.payload.ops;
    for (const { key } of ops) this.node.keys.add(key);
    this.say({
      type: 'OP_ACK',
      payload: {
        lastId: ops[ops.length - 1].id,
        achievedLevel: 'APPLIED',
        results: ops.map(({ id }) => ({ opId: id, success: true, achievedLevel: 'APPLIED' })),
      },
    });
  }
}

const accept = (socket: Socket) => socket.say({ type: 'AUTH_ACK' });
const nodesOf = (count: number) => Array.from({ length: count }, () => new Node());
const mapOf = (version: number, nodes: Record<string, Node>, owner?: string): Frame => {
  const ids = Object.keys(nodes);
  return {
    type: 'PARTITION_MAP',
    payload: {
      version,
      partitionCount: 271,
      nodes: ids.map((nodeId) => ({
        nodeId,
        endpoints: { websocket: nodes[nodeId].url },
        status: 'ACTIVE',
      })),
      partitions: Array.from({ length: 271 }, (_, partitionId) => ({
        partitionId,
        ownerNodeId: owner ?? ids[partitionId % ids.length],
        backupNodeIds: [],
      })),
      generatedAt: 0,
    },
  };
};

const realWebSocket = globalThis.WebSocket;
const closing: Array<() => unknown> = [];
const pass = (ms: number) => jest.advanceTimersByTimeAsync(ms);

beforeEach(() => {
  jest.useFakeTimers();
  Node.all = [];
  Node.failure = ['error', 'close'];
  Node.doubles = 0;
  (globalThis as { WebSocket: unknown }).WebSocket = Socket;
  for (const level of ['debug', 'info', 'warn', 'error'] as const) {
    jest.spyOn(logger, level).mockImplementation(() => undefined);
  }
});
afterEach(async () => {
  for (const close of closing.splice(0)) await close();
  jest.useRealTimers();
  jest.restoreAllMocks();
  globalThis.WebSocket = realWebSocket;
});

/** A client with an open map and an open query, on a cluster or on the one server of `nodes`. */
function build(nodes: Node[], config: Partial<ClusterClientConfig> = {}, isCluster = true) {
  const cluster = isCluster
    ? new ClusterClient({ seedNodes: nodes.map((node) => node.url), ...config })
    : undefined;
  const client = new TopGunClient({
    nodeId: 'device',
    storage: new Storage(new Disk()),
    ...(cluster ? { connection: cluster } : { serverUrl: nodes[0].url }),
  });
  closing.push(() => client.close());
  const map = client.getMap<string, number>('m');
  client.query('q', {}).subscribe(() => undefined);

  const isUp = () => Node.all.some((node) => node.live.some((s) => s.readyState === Socket.OPEN));
  // Seen at a change of the state and between the changes.
  const world = { client, cluster, map, lies: 0, states: new Set<string>() };
  const look = () => {
    const state = client.getConnectionState();
    world.states.add(state);
    const hasNode = cluster ? cluster.getConnectedNodes().length > 0 : true;
    if (state === 'CONNECTED' && !(hasNode && isUp())) world.lies++;
  };
  client.onConnectionStateChange(look);
  const watch = setInterval(look, 50);
  closing.push(() => clearInterval(watch));
  return world;
}
type World = ReturnType<typeof build>;

const count = (type: string) =>
  Node.all
    .flatMap((node) => node.live)
    .flatMap((socket) => socket.sent)
    .filter((frame) => frame.type === type).length;
const lastToken = () =>
  Node.all
    .flatMap((node) => node.sockets)
    .flatMap((socket) => socket.sent)
    .filter((frame) => frame.type === 'AUTH')
    .pop()?.token;
const pool = (world: World) =>
  world.cluster!.getConnectionPool() as unknown as {
    connections: Map<string, { pendingMessages: unknown[] }>;
  };

/** Connected with a socket to each node, everything open asked for once, and a write answered. */
async function expectWorking(world: World, nodes: Node[], token?: string) {
  world.map.set('k', 1);
  await pass(4_000);
  expect({
    state: world.client.getConnectionState(),
    sockets: nodes.map((node) => node.live.length),
    connected: world.cluster!.getConnectedNodes().length,
    pending: world.client.getPendingOpsCount(),
    isWritten: nodes.some((node) => node.keys.has('k')),
    token: lastToken(),
    SYNC_INIT: count('SYNC_INIT'),
    QUERY_SUB: count('QUERY_SUB'),
    connectedWithoutANode: world.lies,
    doubles: Node.doubles,
  }).toEqual({
    state: 'CONNECTED',
    sockets: nodes.map(() => 1),
    connected: nodes.length,
    pending: 0,
    isWritten: true,
    token,
    SYNC_INIT: 1,
    QUERY_SUB: 1,
    connectedWithoutANode: 0,
    doubles: 0,
  });
}

/** How long it takes until the client is connected, at most `limit` ms. */
async function connects(world: World, limit = 50_000): Promise<number> {
  for (let ms = 0; ms <= limit; ms += 50) {
    if (world.client.getConnectionState() === 'CONNECTED') return ms;
    await pass(50);
  }
  throw new Error(`not connected within ${limit} ms: ${world.client.getConnectionState()}`);
}

/** No socket is left and none is made in the next two minutes. */
async function expectOver() {
  const tries = () => Node.all.map((node) => node.tries.length);
  const before = tries();
  expect(Node.all.flatMap((node) => node.live)).toEqual([]);
  await pass(120_000);
  expect(tries()).toEqual(before);
  expect(Node.all.flatMap((node) => node.live)).toEqual([]);
}

async function connected(count = 1, config?: Partial<ClusterClientConfig>) {
  const nodes = nodesOf(count);
  const world = build(nodes, config);
  await pass(2_500);
  expect(world.client.getConnectionState()).toBe('CONNECTED');
  return { nodes, node: nodes[0], world };
}

async function loggedIn() {
  const node = new Node();
  node.onAuth = accept;
  const world = build([node]);
  world.client.setAuthToken('one');
  await pass(2_500);
  expect(world.client.getConnectionState()).toBe('CONNECTED');
  return { node, world };
}

describe('a cluster client', () => {
  it('connects, and a write is acknowledged', async () => {
    const { nodes, world } = await connected(2);
    expect(world.cluster!.getConnectedNodes()).toEqual(['seed-0', 'seed-1']);
    await expectWorking(world, nodes);
  });

  it('sends a write to the owner of its key without being told to', async () => {
    const { nodes, node, world } = await connected(2);
    node.say(mapOf(1, { a: nodes[0], b: nodes[1] }, 'b'));
    world.map.set('k', 1);
    await pass(1_000);
    expect(nodes.map((each) => [...each.keys])).toEqual([[], ['k']]);
  });

  it('keeps an idle connection', async () => {
    const { nodes, world } = await connected();
    await pass(40_000);
    expect(nodes[0].tries).toHaveLength(1);
    await expectWorking(world, nodes);
  });

  it.each([1, 2])('connects again after a silent network, %d seeds', async (seeds) => {
    const { nodes, world } = await connected(seeds);
    for (const node of nodes) node.isMute = true;
    await pass(25_000);
    for (const node of nodes) node.isMute = false;
    await pass(40_000);
    await expectWorking(world, nodes);
  });

  it('connects again when its attempts met a silent network too', async () => {
    const { nodes, node, world } = await connected();
    node.isMute = true;
    node.mode = 'silent';
    await pass(30_000);
    node.isMute = false;
    node.mode = 'up';
    await connects(world);
    await expectWorking(world, nodes);
  });

  it('connects again after a broken CHUNK sequence', async () => {
    const { nodes, node, world } = await connected();
    node.say({ type: 'CHUNK', payload: { seq: 5, last: false, data: new Uint8Array(3) } });
    await pass(5_000);
    expect(node.tries).toHaveLength(2);
    await expectWorking(world, nodes);
  });

  it('connects at once after resetConnection()', async () => {
    const { nodes, node, world } = await connected();
    world.client.resetConnection();
    expect(node.tries).toHaveLength(2);
    await pass(1_000);
    await expectWorking(world, nodes);
  });

  it('is DISCONNECTED after a map whose only node cannot be reached', async () => {
    const { node, world } = await connected();
    const gone = new Node();
    gone.mode = 'away';
    node.say(mapOf(1, { gone }));
    expect(world.client.getConnectionState()).toBe('DISCONNECTED');
    await pass(8_000);
    expect(world.client.getConnectionState()).toBe('DISCONNECTED');
    expect(node.live).toEqual([]);
    expect(world.lies).toBe(0);
  });

  it('writes to the second seed while the first is away', async () => {
    const { nodes, node, world } = await connected(2);
    node.leave();
    await pass(1_000);
    world.map.set('k', 1);
    await pass(1_000);
    expect(world.client.getPendingOpsCount()).toBe(0);
    expect([...nodes[1].keys]).toEqual(['k']);
  });
});

describe('a login in a cluster client', () => {
  it('on an open connection: with the new token, after the first back-off', async () => {
    const { node, world } = await loggedIn();
    world.client.setAuthToken('two');
    expect(node.live).toEqual([]);
    await pass(499);
    expect(node.tries).toHaveLength(1);
    await pass(5_000);
    await expectWorking(world, [node], 'two');
  });

  it('twice in one step: with the newest token', async () => {
    const { node, world } = await loggedIn();
    world.client.setAuthToken('two');
    world.client.setAuthToken('three');
    await pass(5_000);
    expect(node.tries).toHaveLength(2);
    await expectWorking(world, [node], 'three');
  });

  it('that no one answers is given up after 15 s', async () => {
    const { node, world } = await loggedIn();
    node.onAuth = () => undefined;
    world.client.setAuthToken('two');
    await pass(10_000);
    expect(world.client.getConnectionState()).toBe('AUTHENTICATING');
    node.onAuth = accept;
    await pass(25_000);
    expect(node.tries).toHaveLength(3);
    await expectWorking(world, [node], 'two');
  });

  it('while the node takes no connection: DISCONNECTED once the attempt failed', async () => {
    const { node, world } = await loggedIn();
    node.mode = 'away';
    world.client.setAuthToken('two');
    world.states.clear();
    await pass(8_000);
    expect([...world.states]).toEqual(['CONNECTING', 'DISCONNECTED']);
    node.mode = 'up';
    await connects(world);
    await expectWorking(world, [node], 'two');
  });

  it('refused with 4409 on an open connection: connects again', async () => {
    const { node, world } = await loggedIn();
    node.say({ type: 'AUTH_FAIL', code: 4409, error: 'another principal' });
    await pass(8_000);
    expect(node.tries).toHaveLength(2);
    await expectWorking(world, [node], 'one');
  });

  it('made by a listener of the loss: with its token', async () => {
    const { node, world } = await loggedIn();
    let isDone = false;
    world.client.onConnectionStateChange(({ to }) => {
      if (to !== 'DISCONNECTED' || isDone) return;
      isDone = true;
      world.client.setAuthToken('two');
    });
    node.cut();
    await pass(8_000);
    expect(node.tries).toHaveLength(2);
    await expectWorking(world, [node], 'two');
  });

  it.each<[string, (node: Node) => void]>([
    [
      'answers every AUTH with 4409',
      (node) => {
        node.onAuth = (socket) => socket.say({ type: 'AUTH_FAIL', code: 4409, error: 'no' });
      },
    ],
    [
      'breaks a CHUNK sequence on every connection',
      (node) => {
        node.onOpen = (socket) =>
          socket.say({ type: 'CHUNK', payload: { seq: 5, last: false, data: new Uint8Array(3) } });
      },
    ],
  ])('a server that %s gets at most two connections per second', async (_name, script) => {
    const node = new Node();
    script(node);
    const world = build([node]);
    world.client.setAuthToken('one');
    for (let second = 0; second < 10 && node.tries.length <= 20; second++) await pass(1_000);
    expect(node.tries.length).toBeGreaterThanOrEqual(5);
    expect(node.tries.length).toBeLessThanOrEqual(20);
    expect(world.lies + Node.doubles).toBe(0);
  });
});

// The server closes only after a while: until then the refused socket is open.
describe('a refusal on an open connection, which the server closes 2 s later', () => {
  async function refused(isCluster: boolean, code: number | undefined, hasProvider: boolean) {
    Node.all = [];
    const node = new Node();
    node.onAuth = accept;
    const world = build([node], {}, isCluster);
    let issued = 0;
    if (hasProvider) world.client.setAuthTokenProvider(async () => `token ${++issued}`);
    else world.client.setAuthToken('one');
    await pass(2_500);
    node.say({ type: 'AUTH_FAIL', error: 'no', ...(code && { code }) });
    await pass(2_000);
    node.leave();
    world.states.clear();
    await pass(8_000);
    const away = [...world.states];
    node.mode = 'up';
    await pass(45_000);
    return {
      away,
      back: world.client.getConnectionState(),
      SYNC_INIT: count('SYNC_INIT'),
      QUERY_SUB: count('QUERY_SUB'),
      lies: world.lies,
    };
  }

  // With a token that can still be used, everything open is asked for again, once.
  it.each<[string, number | undefined, boolean, number]>([
    ['4401, the one token there is', 4401, false, 0],
    ['4401, a token provider', 4401, true, 1],
    ['4409', 4409, false, 1],
    ['no code, a token provider', undefined, true, 1],
  ])('%s: as with a single server', async (_name, code, hasProvider, asked) => {
    jest.spyOn(Math, 'random').mockReturnValue(0.5);
    const cluster = await refused(true, code, hasProvider);
    expect(cluster).toEqual(await refused(false, code, hasProvider));
    expect(cluster).toMatchObject({
      away: ['DISCONNECTED'],
      SYNC_INIT: asked,
      QUERY_SUB: asked,
      lies: 0,
    });
  });
});

describe('close() of a cluster client leaves no socket and no attempt', () => {
  it.each<[string, (world: World, node: Node) => void]>([
    ['after a login in the same step', ({ client }) => client.setAuthToken('two')],
    ['after resetConnection() in the same step', ({ client }) => client.resetConnection()],
    ['after a loss', (_world, node) => node.leave()],
  ])('%s', async (_name, act) => {
    const { node, world } = await loggedIn();
    act(world, node);
    void world.client.close();
    node.mode = 'up';
    await expectOver();
  });

  it('with two seeds, right after the client was made', async () => {
    const world = build(nodesOf(2));
    void world.client.close();
    await expectOver();
  });

  it.each<[string, (node: Node) => void]>([
    ['a cut', (node) => node.cut()],
    ['a forced reconnect', (node) => node.say({ type: 'AUTH_FAIL', code: 4409, error: 'no' })],
    // The pool takes up the new address of a node it knows in the step of the map.
    ['a map that moves the node', (node) => node.say(mapOf(2, { a: new Node() }))],
  ])('by a listener of the loss, after %s', async (_name, lose) => {
    const { node, world } = await loggedIn();
    node.say(mapOf(1, { a: node }));
    world.client.onConnectionStateChange(({ to }) => {
      if (to === 'DISCONNECTED') void world.client.close();
    });
    lose(node);
    await pass(0);
    await expectOver();
  });

  it('resetConnection() by a listener of the loss leaves one socket', async () => {
    const { node, world } = await loggedIn();
    node.say(mapOf(1, { a: node }));
    let isDone = false;
    world.client.onConnectionStateChange(({ to }) => {
      if (to !== 'DISCONNECTED' || isDone) return;
      isDone = true;
      world.client.resetConnection();
    });
    node.cut();
    expect(node.tries).toHaveLength(2);
    await pass(60_000);
    expect(node.tries).toHaveLength(2);
    await expectWorking(world, [node], 'one');
    await world.client.close();
    await expectOver();
  });
});

describe('an outage of all nodes', () => {
  const kinds: [string, Failure][] = [
    ['fire error and close', ['error', 'close']],
    // Node's own WebSocket, for a connection that never opened.
    ['fire error alone', ['error']],
    ['fire nothing', []],
  ];
  const outages = kinds.flatMap(([name, failure]) =>
    [1, 3].flatMap((seeds) => [90, 600].map((seconds) => [name, seeds, seconds, failure] as const)),
  );

  it.each(outages)('attempts that %s, %d nodes, %d s', async (_name, seeds, seconds, failure) => {
    Node.failure = failure;
    const { nodes, world } = await connected(seeds);
    for (const node of nodes) node.leave();
    world.states.clear();
    await pass(seconds * 1_000);
    expect([...world.states]).toEqual(['DISCONNECTED']);
    for (const connection of pool(world).connections.values()) {
      expect(connection.pendingMessages).toEqual([]);
    }

    for (const node of nodes) node.mode = 'up';
    await connects(world);
    // The rest of the nodes have waits of their own.
    await pass(50_000);
    await expectWorking(world, nodes);
  });

  it.each<[number, Failure]>([
    [1, ['error', 'close']],
    [0.5, ['error', 'close']],
    [1.5, ['error', 'close']],
    // An error alone ends the attempt too, before the limit for the opening does.
    [1, ['error']],
  ])('the waits grow as for a single server, times %d, after %j', async (factor, failure) => {
    Node.failure = failure;
    jest.spyOn(Math, 'random').mockReturnValue(factor - 0.5);
    const { node } = await connected();
    const from = Date.now();
    node.leave();
    await pass(200_000);
    // An attempt fails 1 ms after it was made.
    const failures = [from, ...node.tries.slice(1).map((at) => at + 1)];
    const waits = node.tries.slice(1).map((at, i) => (at - failures[i]) / factor / 1_000);
    expect(waits.slice(0, 7)).toEqual([1, 2, 4, 8, 16, 30, 30]);
  });

  it('a node that was renamed while it waited comes back', async () => {
    const { nodes, world } = await connected(2);
    nodes[0].leave();
    await pass(300);
    nodes[1].say(mapOf(1, { a: nodes[0], b: nodes[1] }));
    nodes[0].mode = 'up';
    await pass(5_000);
    expect(world.cluster!.getConnectedNodes().sort()).toEqual(['a', 'b']);
    expect(Node.doubles).toBe(0);
  });

  it('resetConnection() connects at once when the node is back', async () => {
    const { nodes, node, world } = await connected();
    node.leave();
    await pass(40_000);
    node.mode = 'up';
    world.client.resetConnection();
    expect(await connects(world)).toBeLessThanOrEqual(1_000);
    await expectWorking(world, nodes);
  });

  // The seed is a stable name; the nodes behind it are replaced, as containers are.
  it('a cluster that comes back under other addresses is found through its seed', async () => {
    jest.spyOn(Math, 'random').mockReturnValue(0.5);
    const { node: seed, world } = await connected();
    const [old, next] = nodesOf(2);
    seed.say(mapOf(5, { old }));
    await pass(1_000);
    expect(world.cluster!.getConnectedNodes()).toEqual(['old']);

    const lost = jest.fn();
    world.cluster!.on('disconnected', lost);
    seed.mode = 'away';
    const from = Date.now();
    old.leave();
    expect(lost).toHaveBeenCalledTimes(1);
    await pass(100_000);
    // No rhythm of its own: the waits at the seed grow as in any outage.
    const tries = seed.tries.slice(1).map((at) => Math.round((at - from) / 1_000));
    expect(tries).toEqual([1, 3, 7, 15, 31, 61, 91]);
    expect(old.tries).toHaveLength(1);

    seed.mode = 'up';
    seed.onOpen = (socket) => socket.say(mapOf(1, { next }));
    await connects(world);
    await pass(1_000);
    expect(world.cluster!.getConnectedNodes()).toEqual(['next']);
    await expectWorking(world, [next]);
  });

  it.each<[string, Failure, number]>([
    ['refuses', ['error', 'close'], 0],
    ['does not answer', [], 0],
    ['cannot even be tried', ['error', 'close'], Infinity],
  ])('that lasts at the start: as with a single server when it %s', async (_name, failure, n) => {
    jest.spyOn(Math, 'random').mockReturnValue(0.5);
    Node.failure = failure;
    const start = async (isCluster: boolean, seeds: number) => {
      Node.all = [];
      const nodes = nodesOf(seeds);
      for (const node of nodes) {
        node.leave();
        node.throws = n;
      }
      const { client } = build(nodes, {}, isCluster);
      const states: string[] = [client.getConnectionState()];
      client.onConnectionStateChange(({ to }) => states.push(to));
      await pass(20_000);
      return states;
    };
    const single = await start(false, 1);
    expect(single).toEqual(['CONNECTING', 'DISCONNECTED']);
    expect(await start(true, 1)).toEqual(single);
    expect(await start(true, 3)).toEqual(single);
  });

  it('one seed that refuses is no outage while another is being opened', async () => {
    const nodes = nodesOf(2);
    nodes[0].leave();
    const world = build(nodes);
    await pass(2_500);
    expect([...world.states]).not.toContain('DISCONNECTED');
    expect(world.client.getConnectionState()).toBe('CONNECTED');
  });

  it('a node that was away for long is tried again soon after the next loss', async () => {
    const { nodes, node } = await connected(2);
    node.leave();
    await pass(90_000);
    node.mode = 'up';
    await pass(50_000);
    expect(node.live).toHaveLength(1);
    node.cut();
    await pass(1_600);
    expect(nodes.map((each) => each.live.length)).toEqual([1, 1]);
  });

  it('an attempt that was given up and opens late is not a connection', async () => {
    Node.failure = [];
    const { node, world } = await connected();
    node.leave();
    await pass(6_600);
    const [, late] = node.sockets;
    expect(late.closedAt).toBeDefined();
    late.onopen?.();
    await pass(1_000);
    expect(world.client.getConnectionState()).toBe('DISCONNECTED');
    expect(world.cluster!.getConnectedNodes()).toEqual([]);
    node.mode = 'up';
    await connects(world);
  });

  it('a socket whose close() throws before it is open does not end the attempts', async () => {
    Node.failure = [];
    const { nodes, node, world } = await connected();
    node.isCloseThrowing = true;
    node.leave();
    await pass(30_000);
    node.mode = 'up';
    await connects(world);
    await expectWorking(world, nodes);
  });

  it('close() in it: no attempt after it', async () => {
    const { nodes, world } = await connected(3);
    for (const node of nodes) node.leave();
    await pass(5_000);
    await world.client.close();
    for (const node of nodes) node.mode = 'up';
    await expectOver();
  });

  it('a `new WebSocket()` that throws three times is one more failed attempt', async () => {
    const node = new Node();
    node.throws = 3;
    const world = build([node]);
    await connects(world);
    expect(node.tries).toHaveLength(4);
    await expectWorking(world, [node]);
  });

  it('a wait for the nodes that no map ends leaves no listener behind', async () => {
    const { node, world } = await connected();
    const router = world.cluster!.getPartitionRouter() as unknown as {
      listeners: Map<string, Set<unknown>>;
    };
    const waiting = () => router.listeners.get('partitionMap:updated')!.size;
    await pass(15_000);
    const before = waiting();
    for (let i = 0; i < 5; i++) {
      node.cut();
      await pass(15_000);
    }
    expect(waiting()).toBe(before);
  });

  it('`maxReconnectAttempts` ends the attempts, `connectionTimeoutMs` one of them', async () => {
    Node.failure = [];
    const connectionPool = { maxReconnectAttempts: 2, connectionTimeoutMs: 1_000 };
    const { node } = await connected(1, { connectionPool });
    node.leave();
    await pass(300_000);
    expect(node.sockets).toHaveLength(3);
    const [, ...attempts] = node.sockets;
    expect(attempts.map((socket, i) => socket.closedAt! - node.tries[i + 1])).toEqual([
      1_000, 1_000,
    ]);
  });
});

describe('random outages', () => {
  const [FROM, TO] = (process.env.SEEDS ?? '1-9').split('-').map(Number);
  const seeds = Array.from({ length: TO - FROM + 1 }, (_, i) => FROM + i);

  it.each(seeds)('seed %d ends with one socket per node and every write', async (seed) => {
    let state = seed;
    const random = (below: number) => (state = (state * 48_271) % 2_147_483_647) % below;
    Node.failure = ([['error', 'close'], ['error'], []] as Failure[])[seed % 3];
    const { nodes, world } = await connected(3, {
      connectionPool: { reconnectDelayMs: 20, maxReconnectDelayMs: 80, connectionTimeoutMs: 50 },
    });
    const written: string[] = [];
    for (let step = 0; step < 400; step++) {
      const node = nodes[random(3)];
      const act = random(7);
      if (act === 0) node.leave();
      if (act === 1 || act === 2) node.mode = 'up';
      if (act === 3) world.cluster!.forceReconnect();
      if (act === 4) world.client.resetConnection();
      if (act === 5) {
        written.push(`k${step}`);
        world.map.set(`k${step}`, step);
      }
      if (act === 6) node.cut();
      await pass(random(30));
    }
    for (const node of nodes) node.mode = 'up';
    await pass(2_500);
    world.map.set('last', 1);
    for (let i = 0; i < 60 && (i === 0 || world.client.getPendingOpsCount() > 0); i++) {
      await pass(1_000);
    }
    const arrived = new Set(nodes.flatMap((node) => [...node.keys]));
    expect({
      state: world.client.getConnectionState(),
      sockets: nodes.map((node) => node.live.length),
      missing: [...written, 'last'].filter((key) => !arrived.has(key)),
      pending: world.client.getPendingOpsCount(),
      connectedWithoutANode: world.lies,
      doubles: Node.doubles,
    }).toEqual({
      state: 'CONNECTED',
      sockets: [1, 1, 1],
      missing: [],
      pending: 0,
      connectedWithoutANode: 0,
      doubles: 0,
    });
    await world.client.close();
    await expectOver();
  });
});
