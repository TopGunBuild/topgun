/**
 * What the client says of its connection: without a server, over a login on an open
 * connection, and when the server never answers a login.
 */
import { HLC, deserialize, serialize } from '@topgunbuild/core';
import { HttpSyncProvider } from '../connection/HttpSyncProvider';
import { SingleServerProvider } from '../connection/SingleServerProvider';
import { SyncEngine } from '../SyncEngine';
import type { SyncState } from '../SyncState';
import { TopGunClient } from '../TopGunClient';
import type { TopGunClientConfig } from '../TopGunClient';
import type { IConnectionProvider } from '../types';
import { logger } from '../utils/logger';
import { Disk, Storage, Wire } from './helpers/orMapHarness';
import type { Frame } from './helpers/orMapHarness';

/** A socket whose other end the tests play. */
class FakeSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 3;
  static all: FakeSocket[] = [];
  /** While set, no connection opens. */
  static down = false;

  readyState = FakeSocket.CONNECTING;
  binaryType = 'blob';
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer }) => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  readonly sent: Frame[] = [];

  constructor(readonly url: string) {
    FakeSocket.all.push(this);
    setTimeout(() => {
      if (FakeSocket.down) return this.close();
      this.readyState = FakeSocket.OPEN;
      this.onopen?.();
    }, 1);
  }

  static get last(): FakeSocket {
    return FakeSocket.all[FakeSocket.all.length - 1];
  }

  send(data: Uint8Array): void {
    const frame = deserialize<Frame>(data);
    this.sent.push(frame);
    // The heartbeat of a client that is connected finds the server there.
    if (frame.type === 'PING') this.say({ type: 'PONG', timestamp: frame.timestamp });
  }
  close(): void {
    if (this.readyState === FakeSocket.CLOSED) return;
    this.readyState = FakeSocket.CLOSED;
    this.onclose?.({ code: 1006 });
  }
  say(message: Frame): void {
    this.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
  }
  of = (type: string): Frame[] => this.sent.filter((frame) => frame.type === type);
}

const realWebSocket = globalThis.WebSocket;
const closing: Array<() => unknown> = [];
let warnings: jest.SpyInstance;

beforeEach(() => {
  jest.useFakeTimers();
  FakeSocket.all = [];
  FakeSocket.down = false;
  (globalThis as { WebSocket: unknown }).WebSocket = FakeSocket;
  warnings = jest.spyOn(logger, 'warn').mockImplementation(() => undefined as never);
  jest.spyOn(logger, 'error').mockImplementation(() => undefined as never);
});
afterEach(async () => {
  for (const close of closing.splice(0)) await close();
  jest.useRealTimers();
  jest.restoreAllMocks();
  globalThis.WebSocket = realWebSocket;
});

const pass = (ms: number) => jest.advanceTimersByTimeAsync(ms);

function build(serverUrl?: string) {
  const storage = new Storage(new Disk());
  const client = new TopGunClient({ nodeId: 'device', storage, serverUrl });
  closing.push(() => client.close());
  return { client, states: record(client) };
}

function record(from: {
  onConnectionStateChange(listener: (event: { to: SyncState }) => void): unknown;
}): string[] {
  const states: string[] = [];
  from.onConnectionStateChange((event) => states.push(event.to));
  return states;
}

/** A client that is connected as the owner of the token `guest`. */
async function connected() {
  const { client, states } = build('ws://fake/ws');
  client.setAuthToken('guest');
  await pass(5);
  FakeSocket.last.say({ type: 'AUTH_ACK' });
  await pass(0);
  expect(client.getConnectionState()).toBe('CONNECTED');
  states.length = 0;
  return { client, states };
}

function throwsBeforeAnythingIsBegun(config: Partial<TopGunClientConfig>, message: string) {
  const storage = new Storage(new Disk());
  const initialize = jest.spyOn(storage, 'initialize');
  expect(() => new TopGunClient({ storage, ...config })).toThrow(message);
  expect(initialize).not.toHaveBeenCalled();
  expect(FakeSocket.all).toEqual([]);
  expect(jest.getTimerCount()).toBe(0);
}

/** How a promise ended, or that it did not. */
function outcome(promise: Promise<unknown>) {
  const seen = { value: 'pending' as unknown };
  promise.then(
    (value) => (seen.value = value),
    (err) => (seen.value = err),
  );
  return seen;
}

describe('a client without a server', () => {
  it('is INITIAL from the first step to its end, and offline at once', async () => {
    const { client, states } = build();
    expect(client.getConnectionState()).toBe('INITIAL');
    client.setAuthToken('token');
    client.getMap<string, number>('m').set('k', 1);
    const calls = [
      outcome(client.confirmWrite('m', 'k', 5_000)),
      outcome(client.queryOnce('m', {})),
      outcome(client.queryOncePaged('m', {})),
    ];
    await pass(0);
    expect(calls.map((call) => call.value)).toEqual([
      'offline',
      expect.objectContaining({ name: 'QueryOnceUnsettledError', reason: 'offline' }),
      expect.objectContaining({ name: 'QueryOnceUnsettledError', reason: 'offline' }),
    ]);

    await pass(60_000);
    expect(client.getConnectionState()).toBe('INITIAL');
    expect(states).toEqual([]);
    client.close();
    expect(states).toEqual(['DISCONNECTED']);
    expect(warnings).not.toHaveBeenCalled();
    expect(FakeSocket.all).toEqual([]);
  });

  it.each([
    ['an empty', { serverUrl: '' }],
    ['a blank', { serverUrl: ' \t' }],
    ['an empty', { serverUrl: '', cluster: { seeds: ['ws://node'] } as never }],
  ])('is not what %s `serverUrl` makes: %j throws before anything is begun', (_name, config) => {
    throwsBeforeAnythingIsBegun(
      config,
      '`serverUrl` is empty: set it, or leave it out for a client without a server',
    );
  });

  it('is not what the removed `cluster` makes: it throws and says what to write', () => {
    // A caller without types: ignored, the option would leave a client that never syncs.
    throwsBeforeAnythingIsBegun(
      { cluster: { seeds: ['ws://node'] } as never },
      "`cluster` was removed in 3.0.0. Write: import { ClusterClient } from '@topgunbuild/client/cluster'; new TopGunClient({ connection: new ClusterClient({ seedNodes: [...] }), ... })",
    );
  });

  it('is INITIAL again after resetConnection()', () => {
    const { client } = build();
    (client as unknown as { syncEngine: SyncEngine }).syncEngine.resetConnection();
    expect(client.getConnectionState()).toBe('INITIAL');
  });
});

describe('new credentials on an open connection', () => {
  const logins: Array<[string, (client: TopGunClient) => void]> = [
    ['setAuthToken', (client) => client.setAuthToken('user')],
    ['setAuthTokenProvider', (client) => client.setAuthTokenProvider(async () => 'user')],
  ];

  it.each(logins)('%s: CONNECTING in the same step, never DISCONNECTED', async (_name, login) => {
    const { client, states } = await connected();
    login(client);
    expect(states).toEqual(['CONNECTING']);

    // A read of the new session, made in that step, waits for its rows.
    const rows = outcome(client.queryOnce('m', {}));
    await pass(2_000);
    expect(FakeSocket.all).toHaveLength(2);
    expect(FakeSocket.last.of('AUTH').map((frame) => frame.token)).toEqual(['user']);
    FakeSocket.last.say({ type: 'AUTH_ACK' });
    await pass(0);
    const [query] = FakeSocket.last.of('QUERY_SUB');
    FakeSocket.last.say({
      type: 'QUERY_RESP',
      payload: { queryId: query.payload.queryId, results: [{ key: 'k', value: { of: 'user' } }] },
    });
    await pass(0);
    expect(rows.value).toEqual([{ _key: 'k', of: 'user' }]);
    expect(states).toEqual(['CONNECTING', 'AUTHENTICATING', 'SYNCING', 'CONNECTED']);
  });

  it('is DISCONNECTED once the new attempt failed, and so is a link that was lost', async () => {
    const { client, states } = await connected();
    FakeSocket.down = true;
    client.setAuthToken('user');
    await pass(1_600);
    expect(states).toEqual(['CONNECTING', 'DISCONNECTED']);

    FakeSocket.down = false;
    await pass(10_000);
    FakeSocket.last.say({ type: 'AUTH_ACK' });
    await pass(0);
    expect(client.getConnectionState()).toBe('CONNECTED');
    states.length = 0;
    FakeSocket.last.close();
    expect(states).toEqual(['DISCONNECTED']);
  });

  it('over HTTP: DISCONNECTED once the first request failed', async () => {
    let isUp = true;
    const hlc = new HLC('device');
    const body = new Uint8Array(serialize({ serverHlc: hlc.now() }));
    const provider = new HttpSyncProvider({
      url: 'http://fake',
      clientId: 'device',
      hlc,
      fetchImpl: async () => {
        if (!isUp) throw new Error('no network');
        return { ok: true, status: 200, arrayBuffer: async () => body.buffer } as Response;
      },
    });
    const engine = engineOver(provider);
    engine.setAuthToken('guest');
    await pass(0);
    const states = record(engine);
    // An engine with a token of its own hangs in AUTHENTICATING over HTTP, where nothing
    // answers the AUTH. That is a defect. Held here is only that no limit of the login
    // makes it reconnect again and again.
    await pass(60_000);
    expect(states).toEqual([]);
    isUp = false;
    engine.setAuthToken('user');
    expect(states).toEqual(['CONNECTING']);
    await pass(0);
    expect(states).toEqual(['CONNECTING', 'DISCONNECTED']);
  });

  it('is DISCONNECTED while the browser has no network, where no attempt is made', async () => {
    const saved = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
    const { client, states } = await connected();
    Object.defineProperty(globalThis, 'navigator', {
      configurable: true,
      value: { onLine: false },
    });
    try {
      client.setAuthToken('user');
      await pass(60_000);
      expect(states).toEqual(['DISCONNECTED']);
      expect(FakeSocket.all).toHaveLength(1);
    } finally {
      if (saved) Object.defineProperty(globalThis, 'navigator', saved);
      else delete (globalThis as { navigator?: unknown }).navigator;
    }
  });
});

it('a provider that throws at a login does not turn a later loss into CONNECTING', async () => {
  const wire = new Wire();
  Object.assign(wire, {
    forceReconnect: () => {
      throw new Error('provider');
    },
  });
  const engine = engineOver(wire);
  wire.admit();
  await pass(0);
  expect(() => engine.setAuthToken('user')).toThrow('provider');
  const states = record(engine);
  wire.lose();
  expect(states).toEqual(['DISCONNECTED']);
});

function engineOver(connectionProvider: unknown): SyncEngine {
  const engine = new SyncEngine({
    nodeId: 'device',
    connectionProvider: connectionProvider as IConnectionProvider,
    storageAdapter: new Storage(new Disk()),
    heartbeat: { enabled: false },
  });
  closing.push(() => engine.close());
  return engine;
}

describe('a login the server never answers', () => {
  /** A client that has sent its token and waits for the answer. */
  async function waiting() {
    const { client, states } = build('ws://fake/ws');
    client.setAuthToken('user');
    await pass(1);
    expect(FakeSocket.last.of('AUTH')).toHaveLength(1);
    expect(client.getConnectionState()).toBe('AUTHENTICATING');
    return { client, states };
  }

  it('is given up after 15 s, and the client connects on the next attempt', async () => {
    const { client } = await waiting();
    await pass(14_999);
    expect(client.getConnectionState()).toBe('AUTHENTICATING');
    expect(FakeSocket.last.readyState).toBe(FakeSocket.OPEN);
    await pass(1);
    expect(client.getConnectionState()).toBe('DISCONNECTED');
    await pass(2_000);
    expect(FakeSocket.all).toHaveLength(2);
    FakeSocket.last.say({ type: 'AUTH_ACK' });
    await pass(60_000);
    expect(FakeSocket.all).toHaveLength(2);
    expect(client.getConnectionState()).toBe('CONNECTED');
  });

  it.each<[string, Frame]>([
    ['an acknowledgement', { type: 'AUTH_ACK' }],
    ['a refusal', { type: 'AUTH_FAIL', error: 'no' }],
  ])('an answer in time, %s, leaves the connection alone', async (_name, answer) => {
    const { client } = await waiting();
    await pass(14_000);
    FakeSocket.last.say(answer);
    await pass(0);
    const state = client.getConnectionState();
    await pass(10_000);
    expect(FakeSocket.all).toHaveLength(1);
    expect(client.getConnectionState()).toBe(state);
  });

  it('a connection that took the place of the first has 15 s of its own', async () => {
    const { client } = await waiting();
    await pass(10_000);
    FakeSocket.last.close();
    await pass(1_502);
    expect(FakeSocket.all).toHaveLength(2);
    expect(client.getConnectionState()).toBe('AUTHENTICATING');
    await pass(13_000);
    expect(client.getConnectionState()).toBe('AUTHENTICATING');
    expect(FakeSocket.all).toHaveLength(2);
  });

  it('a connection that is lost ends it: the attempts after it are not disturbed', async () => {
    await waiting();
    await pass(10_000);
    const forceReconnect = jest.spyOn(SingleServerProvider.prototype, 'forceReconnect');
    FakeSocket.down = true;
    FakeSocket.last.close();
    await pass(20_000);
    expect(FakeSocket.all.length).toBeGreaterThan(2);
    expect(forceReconnect).not.toHaveBeenCalled();
  });

  it('no timer of it is left after close()', async () => {
    const { client } = await waiting();
    client.close();
    await pass(0);
    expect(jest.getTimerCount()).toBe(0);
  });

  it.each<[string, (engine: SyncEngine, wire: Wire) => void]>([
    ['closed', (engine) => engine.close()],
    ['answered', (_engine, wire) => wire.say({ type: 'AUTH_ACK' })],
  ])('does nothing to a client that is %s while the AUTH is handed over', async (_name, act) => {
    const wire = new Wire();
    const forceReconnect = jest.fn();
    Object.assign(wire, { forceReconnect });
    const engine = engineOver(wire);
    engine.setAuthToken('user');
    wire.onSend = (frame) => {
      if (frame.type === 'AUTH') act(engine, wire);
    };
    wire.openSocket();
    await pass(60_000);
    expect(wire.of('AUTH')).toHaveLength(1);
    expect(forceReconnect).not.toHaveBeenCalled();
  });

  // Its pool does not connect again after a forced reconnect.
  it('does not end the connections of a cluster', async () => {
    const wire = new Wire();
    const forceReconnect = jest.fn();
    Object.assign(wire, { forceReconnect, sendBatch: () => new Map() });
    const engine = engineOver(wire);
    engine.setAuthToken('user');
    wire.openSocket();
    await pass(60_000);
    expect(wire.of('AUTH')).toHaveLength(1);
    expect(forceReconnect).not.toHaveBeenCalled();
  });
});

it('a node that joins the cluster does not make a connected client connect again', async () => {
  const wire = new Wire();
  Object.assign(wire, { sendBatch: () => new Map() });
  const engine = engineOver(wire);
  wire.admit();
  await pass(0);
  expect(engine.getConnectionState()).toBe('CONNECTED');
  const states = record(engine);
  wire.openSocket();
  await pass(0);
  expect(states).toEqual([]);
});
