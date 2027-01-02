/**
 * Journal subscriptions across the connections of one client, over a single server and over a
 * cluster, and which listener gets which event. The client is real; the server is scripted and,
 * as the real one does, keeps subscriptions per connection and pushes an event once to each
 * connection that has one for it.
 */
import { deserialize, serialize } from '@topgunbuild/core';
import type { JournalEvent } from '@topgunbuild/core';
import { ClusterClient } from '../cluster';
import type { JournalSubscribeOptions } from '../EventJournalReader';
import { TopGunClient } from '../TopGunClient';
import { logger } from '../utils/logger';
import { Disk, Storage } from './helpers/orMapHarness';
import type { Frame } from './helpers/orMapHarness';

/** How long the server takes to admit a connection. */
const ADMISSION_MS = 100;
const NOW = Date.UTC(2026, 10, 28, 12, 0, 0);

let sockets: Socket[];
/** Whether the server asks for a login, or admits a client by its device. */
let asksLogin: boolean;
let sequence: number;

/** The client's end of a connection, with what the server keeps for it. */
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
  isAdmitted = false;
  /** Every journal request the client sent here, and whether it was admitted by then. */
  readonly requests: { isAdmitted: boolean; frame: Frame }[] = [];
  readonly tokens: string[] = [];
  private readonly subscriptions = new Map<string, Frame>();

  constructor(readonly url: string) {
    sockets.push(this);
    setTimeout(() => {
      if (this.readyState !== Socket.CONNECTING) return;
      this.readyState = Socket.OPEN;
      this.onopen?.();
      if (asksLogin) this.say({ type: 'AUTH_REQUIRED' });
    }, 1);
  }

  send(data: Uint8Array): void {
    if (this.readyState !== Socket.OPEN) return;
    const frame = deserialize<Frame>(data);
    if (frame.type === 'PING') this.say({ type: 'PONG', timestamp: frame.timestamp });
    if (frame.type === 'AUTH') {
      this.tokens.push(frame.token);
      this.admit({ type: 'AUTH_ACK' });
    }
    if (frame.type === 'DEVICE_HELLO' && !asksLogin) {
      this.admit({ type: 'DEVICE_ACK', deviceId: 'device' });
    }
    if (!/^JOURNAL_(UN)?SUBSCRIBE$/.test(frame.type)) return;
    this.requests.push({ isAdmitted: this.isAdmitted, frame });
    if (!this.isAdmitted) return;
    if (frame.type === 'JOURNAL_SUBSCRIBE') this.subscriptions.set(frame.requestId, frame);
    else this.subscriptions.delete(frame.subscriptionId);
  }

  private admit(answer: Frame): void {
    setTimeout(() => {
      this.isAdmitted = true;
      this.say(answer);
    }, ADMISSION_MS);
  }

  say(message: Frame): void {
    if (this.readyState !== Socket.OPEN) return;
    this.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
  }

  push(event: Frame): void {
    const isWanted = [...this.subscriptions.values()].some(
      ({ mapName, types }) =>
        (!mapName || mapName === event.mapName) && (!types || types.includes(event.type)),
    );
    if (isWanted) this.say({ type: 'JOURNAL_EVENT', event });
  }

  close(): void {
    if (this.readyState === Socket.CLOSED) return;
    this.readyState = Socket.CLOSED;
    setTimeout(() => this.onclose?.({ code: 1000 }), 1);
  }

  /** The connection is lost. */
  end(): void {
    this.readyState = Socket.CLOSED;
    this.onclose?.({ code: 1006 });
  }
}

/** A write reaches the server. */
function write(mapName: string, type = 'PUT'): string {
  const event = {
    sequence: String(++sequence),
    type,
    mapName,
    key: `k${sequence}`,
    timestamp: { millis: sequence, counter: 0, nodeId: 'server' },
    nodeId: 'server',
  };
  for (const socket of sockets) socket.push(event);
  return event.key;
}

const last = () => sockets[sockets.length - 1];
const pass = (ms: number) => jest.advanceTimersByTimeAsync(ms);

const realWebSocket = globalThis.WebSocket;
let client: TopGunClient;

beforeEach(() => {
  jest.useFakeTimers({ now: NOW });
  sockets = [];
  asksLogin = true;
  sequence = 0;
  (globalThis as { WebSocket: unknown }).WebSocket = Socket;
  for (const level of ['debug', 'info', 'warn', 'error'] as const) {
    jest.spyOn(logger, level).mockImplementation(() => undefined);
  }
});
afterEach(async () => {
  await client.close();
  jest.useRealTimers();
  jest.restoreAllMocks();
  globalThis.WebSocket = realWebSocket;
});

function build(isCluster = false, auth?: { getToken: () => Promise<string> }): void {
  const url = 'ws://server';
  client = new TopGunClient({
    nodeId: 'device',
    storage: new Storage(new Disk()),
    ...(isCluster ? { connection: new ClusterClient({ seedNodes: [url] }) } : { serverUrl: url }),
    ...(auth && { auth }),
  });
  if (asksLogin && !auth) client.setAuthToken('one');
}

/** Waits until the client is connected, on the `count`th connection. */
async function connected(count = 1): Promise<void> {
  for (let ms = 0; ms < 20_000; ms += 50) {
    if (client.getConnectionState() === 'CONNECTED' && sockets.length >= count) {
      expect(sockets).toHaveLength(count);
      return;
    }
    await pass(50);
  }
  throw new Error(`not connected: ${client.getConnectionState()}, ${sockets.length} sockets`);
}

/** Subscribes a listener that keeps the keys of its events. */
function subscribe(options?: JournalSubscribeOptions) {
  const keys: string[] = [];
  const stop = client.getEventJournal().subscribe(({ key }) => void keys.push(key), options);
  return { keys, stop };
}

/** The journal subscriptions the client asked for on a connection. */
const asked = (socket = last()) =>
  socket.requests
    .filter(({ frame }) => frame.type === 'JOURNAL_SUBSCRIBE')
    .map(({ isAdmitted, frame }) => ({
      isAdmitted,
      id: frame.requestId,
      mapName: frame.mapName,
      types: frame.types,
    }));
const unsubscribed = () =>
  sockets.flatMap((socket) =>
    socket.requests.filter(({ frame }) => frame.type === 'JOURNAL_UNSUBSCRIBE'),
  );

describe.each([
  ['a single server', false],
  ['a cluster', true],
])('a journal subscription over %s', (_, isCluster) => {
  describe.each([
    ['that asks for a login', true],
    ['that asks for none', false],
  ])('%s', (_, login) => {
    beforeEach(() => {
      asksLogin = login;
      build(isCluster);
    });

    /** Two of them, so that one which brings the other along is seen. */
    const open = () => [subscribe({ mapName: 'users' }), subscribe({ types: ['DELETE'] })];
    const expectAsked = (ids: unknown[] = [expect.any(String), expect.any(String)]) =>
      expect(asked()).toEqual([
        { isAdmitted: true, id: ids[0], mapName: 'users', types: undefined },
        { isAdmitted: true, id: ids[1], mapName: undefined, types: ['DELETE'] },
      ]);
    /** Each listener gets its own event of two, once. */
    const expectEvents = ([users, deletes]: ReturnType<typeof open>) => {
      users.keys.length = deletes.keys.length = 0;
      const put = write('users');
      const removed = write('orders', 'DELETE');
      write('orders');
      expect([users.keys, deletes.keys]).toEqual([[put], [removed]]);
    };

    it('works when it was made before the client is connected', async () => {
      const subscriptions = open();
      await connected();
      expectAsked();
      expectEvents(subscriptions);
    });

    it('works when it was made before the server admitted the connection', async () => {
      await pass(ADMISSION_MS / 2);
      expect(client.getConnectionState()).toBe('AUTHENTICATING');
      const subscriptions = open();
      await connected();
      expectAsked();
      expectEvents(subscriptions);
    });

    it.each([
      ['the connection is cut', () => last().end()],
      ['resetConnection()', () => client.resetConnection()],
      ['a new login', () => client.setAuthToken('two')],
    ])('goes on after %s, without the events of the meantime', async (_, disconnect) => {
      await connected();
      const subscriptions = open();
      expectAsked();
      const ids = asked().map(({ id }) => id);
      expectEvents(subscriptions);

      disconnect();
      const missed = write('users');
      await connected(2);
      expect(subscriptions[0].keys).not.toContain(missed);
      expectAsked(ids);
      expectEvents(subscriptions);
    });

    it('stays away when it was ended while disconnected', async () => {
      await connected();
      const [users, deletes] = open();
      const ids = asked().map(({ id }) => id);

      last().end();
      users.stop();
      await connected(2);
      expect(asked().map(({ id }) => id)).toEqual([ids[1]]);
      const removed = write('users', 'DELETE');
      expect([users.keys, deletes.keys]).toEqual([[], [removed]]);
    });
  });
});

describe('ending a journal subscription', () => {
  it('tells the server once, however often it is ended', async () => {
    build();
    await connected();
    const { stop } = subscribe();
    const [{ id }] = asked();
    stop();
    stop();
    expect(unsubscribed().map(({ frame }) => frame.subscriptionId)).toEqual([id]);
  });

  it('sends nothing before the server admitted the connection', async () => {
    build();
    await pass(ADMISSION_MS / 2);
    subscribe().stop();
    await connected();
    expect(last().requests).toEqual([]);
  });
});

describe('the listeners of journal events', () => {
  beforeEach(async () => {
    build();
    await connected();
  });

  it('get each event that matches once, also after a reconnect and beside one that throws', async () => {
    const all = subscribe();
    const thrown: string[] = [];
    client.getEventJournal().subscribe(
      ({ key }) => {
        thrown.push(key);
        throw new Error('a listener fails');
      },
      { mapName: 'users' },
    );
    const deletes = subscribe({ types: ['DELETE'] });

    for (const count of [2, 3]) {
      all.keys.length = thrown.length = deletes.keys.length = 0;
      const keys = [write('users'), write('orders'), write('users', 'DELETE')];
      expect(all.keys).toEqual(keys);
      expect(thrown).toEqual([keys[0], keys[2]]);
      expect(deletes.keys).toEqual([keys[2]]);

      last().end();
      await connected(count);
    }
  });

  it('do not get the event during which they were made', () => {
    const late: string[] = [];
    let isMade = false;
    client.getEventJournal().subscribe(() => {
      if (isMade) return;
      isMade = true;
      client.getEventJournal().subscribe(({ key }) => void late.push(key));
    });
    write('users');
    expect(late).toEqual([]);
    const next = write('users');
    expect(late).toEqual([next]);
  });

  it('get an event once if they end themselves and subscribe again', () => {
    const calls: string[] = [];
    const renew = (): void => {
      const stop = client.getEventJournal().subscribe(({ key }: JournalEvent) => {
        calls.push(key);
        // Without an end the test would hang instead of failing.
        if (calls.length > 50) return;
        stop();
        renew();
      });
    };
    renew();
    const keys = [write('users')];
    expect(calls).toEqual(keys);
    keys.push(write('users'));
    expect(calls).toEqual(keys);
  });

  it('get an event of their own, which another listener cannot change', () => {
    client.getEventJournal().subscribe((event) => {
      event.mapName = 'changed';
      event.key = 'changed';
    });
    const users = subscribe({ mapName: 'users' });
    const key = write('users');
    expect(users.keys).toEqual([key]);
  });

  it('do not get an event during which another listener ended them', () => {
    let stop = (): void => undefined;
    client.getEventJournal().subscribe(() => stop());
    const ended = subscribe();
    stop = ended.stop;
    write('users');
    expect(ended.keys).toEqual([]);
  });
});

it('a refreshed token does not send the journal subscriptions again', async () => {
  const part = (value: unknown) => Buffer.from(JSON.stringify(value)).toString('base64url');
  let issued = 0;
  const getToken = async () =>
    `${part({ alg: 'HS256' })}.${part({ sub: 'u', jti: ++issued, exp: Date.now() / 1000 + 300 })}.s`;
  build(false, { getToken });
  await connected();
  const { keys } = subscribe();
  await pass(300_000);

  expect(sockets).toHaveLength(1);
  expect(last().tokens.length).toBeGreaterThan(1);
  expect(asked()).toHaveLength(1);
  expect(keys).toEqual([]);
  const key = write('users');
  expect(keys).toEqual([key]);
});

/** The handlers at the engine: of messages, and of changes of the connection state. */
const handlers = () => {
  const { messageListeners, stateMachine } = (
    client as unknown as {
      syncEngine: {
        messageListeners: Set<unknown>;
        stateMachine: { listeners: Set<unknown> };
      };
    }
  ).syncEngine;
  return { messages: messageListeners.size, states: stateMachine.listeners.size };
};

it('the journal of a client keeps one handler, whatever comes and goes', async () => {
  build();
  const without = handlers();
  const one = { messages: without.messages + 1, states: without.states + 1 };
  const stops = Array.from({ length: 10 }, () => subscribe().stop);
  expect(handlers()).toEqual(one);

  for (const count of [1, 2, 3]) {
    await connected(count);
    for (const stop of stops.splice(0, 5)) stop();
    for (let n = 0; n < 5; n++) stops.push(subscribe().stop);
    expect(handlers()).toEqual(one);
    last().end();
  }
  await connected(4);
  for (const stop of stops) stop();
  expect(handlers()).toEqual(one);
});

it('a journal read that times out leaves no listener behind', async () => {
  build();
  await connected();
  const journal = client.getEventJournal();
  const before = handlers().messages;

  for (const read of [() => journal.readFrom(1n), () => journal.readMapEvents('users')]) {
    const outcome = read().catch((error: Error) => error.message);
    expect(handlers().messages).toBe(before + 1);
    await pass(10_000);
    expect(await outcome).toBe('Journal read timeout');
    expect(handlers().messages).toBe(before);
  }
});
