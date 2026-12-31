/**
 * A login, a loss, a network that goes and comes back, in any order: the client ends with
 * the one connection it owns, on the newest token, or, once closed, with none.
 */
import { deserialize, serialize } from '@topgunbuild/core';
import { SingleServerProvider } from '../connection/SingleServerProvider';
import { TopGunClient } from '../TopGunClient';
import { logger } from '../utils/logger';
import { Disk, Storage } from './helpers/orMapHarness';
import type { Frame } from './helpers/orMapHarness';

const HANDSHAKE_MS = 5_000;

/**
 * A socket and the server at its other end. It opens after `delay`, answers an AUTH after
 * 5 ms, acknowledges writes once it has admitted the socket, and closes a socket that does
 * not log in within its handshake time, as the real server does.
 */
class ScriptedSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;

  static all: ScriptedSocket[] = [];
  static delay = 1;
  static isUp = true;
  /** While set, a new connection waits for ever. */
  static isHung = false;
  /** Timers of the server, which are not the client's to end. */
  static timers = 0;

  static reset(): void {
    Object.assign(ScriptedSocket, { all: [], delay: 1, isUp: true, isHung: false, timers: 0 });
  }
  static live(): ScriptedSocket[] {
    return ScriptedSocket.all.filter((socket) => socket.readyState <= ScriptedSocket.OPEN);
  }
  static get last(): ScriptedSocket {
    return ScriptedSocket.all[ScriptedSocket.all.length - 1];
  }

  readyState = ScriptedSocket.CONNECTING;
  binaryType = 'blob';
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer }) => void) | null = null;
  onerror: ((error: unknown) => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  readonly sent: Frame[] = [];
  /** The token the server admitted this socket with. */
  token: string | null = null;

  constructor(readonly url: string) {
    ScriptedSocket.all.push(this);
    if (ScriptedSocket.isHung) return;
    this.later(ScriptedSocket.delay, () => {
      if (this.readyState !== ScriptedSocket.CONNECTING) return;
      if (!ScriptedSocket.isUp) return this.end();
      this.readyState = ScriptedSocket.OPEN;
      this.later(HANDSHAKE_MS, () => {
        if (this.token === null) this.end();
      });
      this.onopen?.();
    });
  }

  private later(ms: number, act: () => void): void {
    ScriptedSocket.timers += 1;
    setTimeout(() => {
      ScriptedSocket.timers -= 1;
      act();
    }, ms);
  }
  /** The end as the client sees it: the server, or the network, closed the socket. */
  end(): void {
    if (this.readyState === ScriptedSocket.CLOSED) return;
    this.readyState = ScriptedSocket.CLOSED;
    this.onclose?.({ code: 1006 });
  }
  /** Closing takes a handshake: the event comes later, and to whoever still listens. */
  close(): void {
    if (this.readyState >= ScriptedSocket.CLOSING) return;
    this.readyState = ScriptedSocket.CLOSING;
    this.later(20, () => this.end());
  }
  say(message: Frame): void {
    this.later(5, () => {
      if (this.readyState < ScriptedSocket.CLOSED) {
        this.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
      }
    });
  }
  send(data: Uint8Array): void {
    if (this.readyState !== ScriptedSocket.OPEN) throw new Error('not open');
    const frame = deserialize<Frame>(data);
    this.sent.push(frame);
    if (frame.type === 'AUTH') {
      this.token = frame.token;
      this.say({ type: 'AUTH_ACK' });
    } else if (frame.type === 'PING') {
      this.say({ type: 'PONG', timestamp: frame.timestamp });
    } else if (this.token === null) {
      return;
    } else if (frame.type === 'OP_BATCH' && frame.payload.ops.length > 0) {
      const { ops } = frame.payload;
      this.say({
        type: 'OP_ACK',
        payload: { lastId: ops[ops.length - 1].id, achievedLevel: 'APPLIED' },
      });
    }
  }
  of = (type: string): Frame[] => this.sent.filter((frame) => frame.type === type);
  /** The writes this socket carried. */
  get ops(): Frame[] {
    return this.of('OP_BATCH').flatMap((frame) => frame.payload.ops);
  }
}

const saved = {
  WebSocket: Object.getOwnPropertyDescriptor(globalThis, 'WebSocket'),
  navigator: Object.getOwnPropertyDescriptor(globalThis, 'navigator'),
  addEventListener: Object.getOwnPropertyDescriptor(globalThis, 'addEventListener'),
  removeEventListener: Object.getOwnPropertyDescriptor(globalThis, 'removeEventListener'),
};
const closing: Array<() => unknown> = [];
let isOnline = true;
let browser: EventTarget;

function define(name: string, value: unknown): void {
  Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
}
function network(on: boolean): void {
  if (isOnline === on) return;
  isOnline = on;
  browser.dispatchEvent(new Event(on ? 'online' : 'offline'));
}

beforeEach(() => {
  jest.useFakeTimers();
  ScriptedSocket.reset();
  isOnline = true;
  browser = new EventTarget();
  define('WebSocket', ScriptedSocket);
  define('navigator', {
    get onLine() {
      return isOnline;
    },
  });
  define('addEventListener', browser.addEventListener.bind(browser));
  define('removeEventListener', browser.removeEventListener.bind(browser));
  for (const level of ['info', 'warn', 'error', 'debug'] as const) {
    jest.spyOn(logger, level).mockImplementation(() => undefined as never);
  }
});
afterEach(async () => {
  for (const close of closing.splice(0)) await close();
  jest.useRealTimers();
  jest.restoreAllMocks();
  for (const [name, descriptor] of Object.entries(saved)) {
    if (descriptor) Object.defineProperty(globalThis, name, descriptor);
    else delete (globalThis as Record<string, unknown>)[name];
  }
});

const pass = (ms: number) => jest.advanceTimersByTimeAsync(ms);

/** Steps until `done`, and fails by its name when that does not come. */
async function until(what: string, done: () => boolean, limitMs = 60_000): Promise<void> {
  for (let waited = 0; !done(); waited += 10) {
    if (waited >= limitMs) throw new Error(`never came: ${what}`);
    await pass(10);
  }
}

function build() {
  const client = new TopGunClient({
    nodeId: 'device',
    storage: new Storage(new Disk()),
    serverUrl: 'ws://one',
  });
  closing.push(() => client.close());
  const states: string[] = [];
  client.onConnectionStateChange((event) => states.push(event.to));
  return { client, states };
}

const isConnected = (client: TopGunClient) => client.getConnectionState() === 'CONNECTED';

/** What every order has to end in. */
function expectOneConnection(client: TopGunClient, token: string): void {
  expect(client.getConnectionState()).toBe('CONNECTED');
  expect(ScriptedSocket.live().map((socket) => [socket.readyState, socket.token])).toEqual([
    [ScriptedSocket.OPEN, token],
  ]);
}

describe('a login while the client has no connection', () => {
  type Moment = [string, (client: TopGunClient) => Promise<void>];
  const moments: Moment[] = [
    ['just lost', async () => undefined],
    ['waiting for the next attempt', () => pass(300)],
    ['in the attempt', () => until('attempt', () => ScriptedSocket.live().length > 0)],
    [
      'just opened',
      () =>
        until('open', () =>
          ScriptedSocket.live().some((s) => s.readyState === ScriptedSocket.OPEN),
        ),
    ],
  ];
  const cases = [100, 900, 3_000].flatMap((delay) =>
    moments.map(([name, reach]) => [delay, name, reach] as const),
  );

  it.each(cases)('a socket that takes %i ms, %s', async (delay, _name, reach) => {
    // The attempts and their waits fall at the same moments in every run.
    jest.spyOn(Math, 'random').mockReturnValue(0.5);
    const { client } = build();
    client.setAuthToken('guest');
    await until('the first connection', () => isConnected(client));
    ScriptedSocket.delay = delay;
    ScriptedSocket.last.end();
    expect(client.getConnectionState()).toBe('DISCONNECTED');
    await reach(client);

    client.getMap<string, number>('m').set('k', 1);
    client.setAuthToken('user');
    await pass(30_000);
    expectOneConnection(client, 'user');
    expect(ScriptedSocket.live()[0].ops).toHaveLength(1);
    const made = ScriptedSocket.all.length;
    await pass(120_000);
    expectOneConnection(client, 'user');
    expect(ScriptedSocket.all).toHaveLength(made);
  });

  it('joins the attempt that runs: no second socket is made', async () => {
    const provider = new SingleServerProvider({ url: 'ws://one' });
    closing.push(() => provider.close());
    ScriptedSocket.delay = 900;
    const both = [provider.connect(), provider.connect()];
    expect(ScriptedSocket.all).toHaveLength(1);
    await pass(900);
    await Promise.all(both);
    expect(provider.isConnected()).toBe(true);
  });

  it('ends the wait for the next attempt: nothing of it is left once connected', async () => {
    const provider = new SingleServerProvider({ url: 'ws://one' });
    closing.push(() => provider.close());
    const reconnected = jest.fn();
    provider.on('reconnected', reconnected);
    await Promise.all([provider.connect(), pass(1)]);
    // The wait would run out while the new attempt is still opening.
    ScriptedSocket.delay = 3_000;
    ScriptedSocket.last.end();
    await Promise.all([provider.connect(), pass(3_000)]);
    expect(provider.isConnected()).toBe(true);
    expect(reconnected).not.toHaveBeenCalled();
    expect(provider.getReconnectAttempts()).toBe(0);
  });

  it('an attempt made in the step that tells of the loss keeps its time limit', async () => {
    const provider = new SingleServerProvider({ url: 'ws://one' });
    closing.push(() => provider.close());
    await Promise.all([provider.connect(), pass(1)]);
    provider.on('disconnected', () => void provider.connect().catch(() => undefined));
    ScriptedSocket.isHung = true;
    ScriptedSocket.last.end();
    ScriptedSocket.isHung = false;
    await pass(5_010);
    expect(provider.isConnected()).toBe(true);
    expect(ScriptedSocket.live()).toHaveLength(1);
  });

  it('a login in the step that tells of the loss is the only attempt', async () => {
    const { client } = build();
    client.setAuthToken('guest');
    await until('the first connection', () => isConnected(client));
    ScriptedSocket.delay = 3_000;
    const off = client.onConnectionStateChange((event) => {
      if (event.to === 'DISCONNECTED') client.setAuthToken('user');
    });
    ScriptedSocket.last.end();
    off();
    await pass(30_000);
    expect(ScriptedSocket.all).toHaveLength(2);
    expectOneConnection(client, 'user');
  });

  it('a socket given up tells nothing, whatever still comes on it', async () => {
    const provider = new SingleServerProvider({ url: 'ws://one' });
    closing.push(() => provider.close());
    const told: string[] = [];
    for (const event of ['connected', 'disconnected', 'message', 'error'] as const) {
      provider.on(event, () => told.push(event));
    }
    void provider.connect();
    await pass(10);
    const [old] = ScriptedSocket.all;
    // As the runtime holds them for events it has queued already.
    const { onopen, onmessage, onerror, onclose } = old;
    provider.forceReconnect();
    expect(told).toEqual(['connected', 'disconnected']);
    onopen?.();
    onmessage?.({ data: new ArrayBuffer(1) });
    onerror?.(new Error('late'));
    onclose?.({ code: 1006 });
    expect(told).toEqual(['connected', 'disconnected']);
    await pass(5_000);
    expect(told).toEqual(['connected', 'disconnected', 'connected']);
    expect(ScriptedSocket.live()).toHaveLength(1);
  });
});

describe('a login, then no network before the first attempt', () => {
  it.each([true, false])(
    'is DISCONNECTED, told once, and comes back (events: %s)',
    async (told) => {
      const { client, states } = build();
      client.setAuthToken('guest');
      await until('the first connection', () => isConnected(client));
      states.length = 0;
      client.setAuthToken('user');
      // Not every browser sends the event in time; the state holds without it.
      if (told) network(false);
      else isOnline = false;
      expect(states).toEqual(['CONNECTING']);
      await pass(1_500);
      expect(states).toEqual(['CONNECTING', 'DISCONNECTED']);
      expect(ScriptedSocket.all).toHaveLength(1);

      let reason: unknown;
      client.queryOnce('m', {}).catch((err) => (reason = err));
      await pass(0);
      expect(reason).toMatchObject({ name: 'QueryOnceUnsettledError', reason: 'offline' });

      await pass(3_600_000);
      expect(states).toEqual(['CONNECTING', 'DISCONNECTED']);
      isOnline = false;
      network(true);
      await pass(2_000);
      expectOneConnection(client, 'user');
    },
  );

  it('without the network events the attempts go on by themselves', async () => {
    const provider = new SingleServerProvider({ url: 'ws://one', listenNetworkEvents: false });
    closing.push(() => provider.close());
    isOnline = false;
    const refused = expect(provider.connect()).rejects.toThrow('offline');
    await pass(1);
    await refused;
    isOnline = true;
    await pass(5_000);
    expect(provider.isConnected()).toBe(true);
  });
});

/** Logs in with a new token on every loss; at most 2,000 times, so that a loop ends. */
function loginOnLoss(client: TopGunClient, run: (login: () => void) => unknown) {
  const seen = { logins: 0, depth: 0, deepest: 0 };
  client.onConnectionStateChange((event) => {
    if (event.to !== 'DISCONNECTED' || seen.logins >= 2_000) return;
    run(() => {
      seen.logins += 1;
      seen.depth += 1;
      seen.deepest = Math.max(seen.deepest, seen.depth);
      client.setAuthToken(`user-${seen.logins}`);
      seen.depth -= 1;
    });
  });
  return seen;
}

describe('an application that logs in on every DISCONNECTED', () => {
  const ways: Array<[string, (login: () => void) => unknown]> = [
    ['in the same step', (login) => login()],
    ['a microtask later', (login) => Promise.resolve().then(login)],
    ['a timer later', (login) => setTimeout(login, 0)],
  ];

  it.each(ways)('without a network logs in once a loss, %s', async (_name, run) => {
    const { client, states } = build();
    client.setAuthToken('guest');
    await until('the first connection', () => isConnected(client));
    states.length = 0;
    const seen = loginOnLoss(client, run);
    network(false);
    await pass(60_000);
    expect(states).toEqual(['DISCONNECTED']);
    expect(seen).toMatchObject({ logins: 1, deepest: 1 });
    network(true);
    await pass(5_000);
    expectOneConnection(client, 'user-1');
  });

  it.each(ways)('the network goes right after a login, %s', async (_name, run) => {
    const { client, states } = build();
    client.setAuthToken('guest');
    await until('the first connection', () => isConnected(client));
    states.length = 0;
    const seen = loginOnLoss(client, run);
    client.setAuthToken('user');
    isOnline = false;
    await pass(60_000);
    expect(states).toEqual(['CONNECTING', 'DISCONNECTED']);
    expect(seen).toMatchObject({ logins: 1, deepest: 1 });
  });

  it.each(ways)('with no way to make a socket does not hang, %s', async (_name, run) => {
    delete (globalThis as { WebSocket?: unknown }).WebSocket;
    const { client } = build();
    const seen = loginOnLoss(client, run);
    await pass(100);
    // Each login makes one attempt, and each attempt ends in a later step.
    expect(seen.deepest).toBe(1);
    expect(seen.logins).toBeGreaterThan(0);
    expect(seen.logins).toBeLessThanOrEqual(101);
    define('WebSocket', ScriptedSocket);
    await pass(5_000);
    expectOneConnection(client, `user-${seen.logins}`);
  });
});

describe('the global WebSocket', () => {
  it('may be set after the client was made: the client tries until it is there', async () => {
    delete (globalThis as { WebSocket?: unknown }).WebSocket;
    const { client, states } = build();
    client.setAuthToken('user');
    await pass(3_000);
    expect(states[0]).toBe('DISCONNECTED');
    define('WebSocket', ScriptedSocket);
    await pass(30_000);
    expectOneConnection(client, 'user');
  });

  it('may be a replacement without the constants', async () => {
    define('WebSocket', function (url: string) {
      return new ScriptedSocket(url);
    });
    const { client } = build();
    client.setAuthToken('user');
    client.getMap<string, number>('m').set('k', 1);
    await pass(5_000);
    expectOneConnection(client, 'user');
    expect(client.getPendingOpsCount()).toBe(0);
  });
});

/** A small generator with a seed, so that an order that fails can be run again. */
function generator(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6d2b79f5) >>> 0;
    let mixed = Math.imul(state ^ (state >>> 15), state | 1);
    mixed ^= mixed + Math.imul(mixed ^ (mixed >>> 7), mixed | 61);
    return ((mixed ^ (mixed >>> 14)) >>> 0) / 2 ** 32;
  };
}

describe('any order of login, loss, open, network and close', () => {
  const ORDERS = 1_000;
  /** More than any order has, so that a loop ends in a failure. */
  const MOST_LOSSES = 40_000;
  const base = Number(process.env.LOGIN_ORDER_SEED ?? Date.now() % 1_000_000_000);

  it(`${ORDERS} orders from LOGIN_ORDER_SEED=${base}`, async () => {
    for (let order = 0; order < ORDERS; order++) {
      const steps: string[] = [];
      try {
        await runOrder(generator(base + order), steps);
      } catch (err) {
        const again = `LOGIN_ORDER_SEED=${base + order}`;
        throw new Error(`${again}: ${steps.join(', ')}\n${(err as Error).message}`);
      }
    }
  }, 120_000);

  async function runOrder(random: () => number, steps: string[]): Promise<void> {
    const pick = <T>(from: readonly T[]): T => from[Math.floor(random() * from.length)];
    jest.spyOn(Math, 'random').mockImplementation(random);
    ScriptedSocket.reset();
    network(true);
    ScriptedSocket.delay = pick([20, 100, 900, 3_000]);
    const { client } = build();
    let token = 'user-0';
    let writes = 0;
    let isClosed = false;
    client.setAuthToken(token);
    let losses = 0;
    if (random() < 0.5) {
      const isLater = random() < 0.5;
      const login = () => client.setAuthToken((token = `loss-${losses++}`));
      client.onConnectionStateChange((event) => {
        if (event.to !== 'DISCONNECTED' || isClosed || losses > MOST_LOSSES) return;
        if (isLater) void Promise.resolve().then(login);
        else login();
      });
      steps.push(`logs in ${isLater ? 'after' : 'in the step of'} each loss`);
    }

    const actions: Record<string, () => unknown> = {
      login: () => client.setAuthToken((token = `user-${steps.length}`)),
      write: () => client.getMap<string, number>('m').set(`k${writes++}`, 1),
      lose: () => ScriptedSocket.live().forEach((socket) => socket.end()),
      off: () => network(false),
      on: () => network(true),
      down: () => (ScriptedSocket.isUp = false),
      up: () => (ScriptedSocket.isUp = true),
      slow: () => (ScriptedSocket.delay = 3_000),
      quick: () => (ScriptedSocket.delay = 100),
      close: () => {
        isClosed = true;
        return client.close();
      },
    };
    const names = Object.keys(actions).filter((name) => name !== 'close');
    const count = 4 + Math.floor(random() * 10);
    for (let step = 0; step < count; step++) {
      const isLast = step === count - 1 && random() < 0.3;
      const name = isLast ? 'close' : pick(['login', 'login', 'lose', ...names]);
      steps.push(name);
      actions[name]();
      expect(ScriptedSocket.live().length).toBeLessThanOrEqual(1);
      const wait = pick([0, 0, 1, 50, 400, 1_000, 3_000, 7_000]);
      steps.push(`${wait} ms`);
      await pass(wait);
      expect(ScriptedSocket.live().length).toBeLessThanOrEqual(1);
    }

    expect(losses).toBeLessThan(MOST_LOSSES);
    if (!isClosed) {
      ScriptedSocket.isUp = true;
      network(true);
      await pass(60_000);
      expectOneConnection(client, token);
      const carried = ScriptedSocket.all.map((socket) => socket.ops.map((op) => op.key));
      expect(new Set(carried.flat()).size).toBe(writes);
      // None twice on one connection. A second connection may repeat what the first
      // did not acknowledge.
      for (const keys of carried) expect(new Set(keys).size).toBe(keys.length);
      expect(client.getPendingOpsCount()).toBe(0);
      await client.close();
    }
    expect(ScriptedSocket.live()).toEqual([]);
    expect(jest.getTimerCount()).toBe(ScriptedSocket.timers);
    const made = ScriptedSocket.all.length;
    client.setAuthToken('late');
    network(false);
    network(true);
    await pass(60_000);
    expect(ScriptedSocket.all).toHaveLength(made);
    closing.length = 0;
  }
});
