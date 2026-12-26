import { deserialize, PNCounterImpl, serialize } from '@topgunbuild/core';
import type { PNCounterStateObject } from '@topgunbuild/core';
import { TopGunClient } from '../TopGunClient';
import { Disk, settle, Storage } from './helpers/orMapHarness';

jest.mock('../utils/logger', () => ({
  logger: { debug: jest.fn(), info: jest.fn(), warn: jest.fn(), error: jest.fn() },
}));

// The client, its engine and the counter manager are the real ones: tests with a
// mocked handle once hid that no increment ever reached a server. Only the socket,
// the storage and the clock are fake, and the test plays the server.
class FakeSocket {
  static OPEN = 1;
  static last: FakeSocket;
  readyState = FakeSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer }) => void) | null = null;
  onclose: ((event: { code: number; reason: string }) => void) | null = null;
  onerror: ((error: unknown) => void) | null = null;
  sent: any[] = [];

  constructor(public url: string) {
    FakeSocket.last = this;
    setTimeout(() => this.onopen?.(), 0);
  }

  send(data: Uint8Array) {
    this.sent.push(deserialize(data));
  }

  close() {
    this.readyState = 3;
    this.onclose?.({ code: 1000, reason: '' });
  }

  receive(message: unknown) {
    this.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
  }
}

const NAME = 'votes';
const KEY = `__counter__:${NAME}`;

describe('PNCounterHandle (TG-CNT-001)', () => {
  const clients: TopGunClient[] = [];
  let realWebSocket: unknown;

  /** Lets the storage and the promises run, and the clock by `ms`. */
  async function flush(ms = 0) {
    await settle();
    await jest.advanceTimersByTimeAsync(ms);
    await settle();
  }

  function open(disk: Disk, config: object = {}): { client: TopGunClient; storage: Storage } {
    const storage = new Storage(disk);
    const client = new TopGunClient({ storage, ...config } as any);
    clients.push(client);
    return { client, storage };
  }

  /** Opens the socket the client asked for and authenticates on it. */
  async function admit() {
    const before = FakeSocket.last;
    for (let i = 0; i < 100 && FakeSocket.last === before && before.readyState !== 1; i++) {
      await flush(100);
    }
    // A socket made at the very end of a step opens one tick later.
    await flush(1);
    FakeSocket.last.receive({ type: 'AUTH_ACK' });
    await flush();
  }

  async function connect(disk = new Disk(), config: object = {}) {
    const opened = open(disk, { serverUrl: 'ws://localhost:1', ...config });
    opened.client.setAuthToken('t');
    await admit();
    return opened;
  }

  const counterFrames = () => FakeSocket.last.sent.filter((m) => m.type.startsWith('COUNTER_'));
  const request = (name = NAME) => ({ type: 'COUNTER_REQUEST', payload: { name } });

  async function answer(
    type: 'COUNTER_RESPONSE' | 'COUNTER_UPDATE',
    state: PNCounterStateObject,
    name = NAME,
  ) {
    FakeSocket.last.receive({ type, payload: { name, state } });
    await flush();
  }

  const stored = (p: Record<string, number>, n: Record<string, number> = {}) => {
    const disk = new Disk();
    disk.meta.set(KEY, { p, n });
    return disk;
  };

  beforeEach(() => {
    jest.useFakeTimers({ doNotFake: ['setImmediate'] });
    jest.clearAllMocks();
    realWebSocket = (global as any).WebSocket;
    (global as any).WebSocket = FakeSocket;
  });

  afterEach(async () => {
    await Promise.all(clients.splice(0).map((client) => client.close()));
    jest.restoreAllMocks();
    jest.useRealTimers();
    (global as any).WebSocket = realWebSocket;
  });

  describe('what is sent, and when', () => {
    test('a change sends the own entry only, as a total', async () => {
      const { client } = await connect();
      const counter = client.getPNCounter(NAME);
      await answer('COUNTER_RESPONSE', { p: { other: 7 }, n: { other: 1 } });
      expect(counter.get()).toBe(6);

      const frames = counterFrames().length;
      counter.addAndGet(3);
      counter.increment();
      await flush(50);
      counter.addAndGet(-2);
      await flush(50);

      const sent = counterFrames().slice(frames);
      expect(sent).toHaveLength(2);
      const [writer] = Object.keys(sent[0].payload.state.p);
      expect(sent.map((m) => m.payload)).toEqual([
        { name: NAME, state: { p: { [writer]: 4 }, n: {} } },
        { name: NAME, state: { p: { [writer]: 4 }, n: { [writer]: 2 } } },
      ]);
    });

    test('an answer is met with the entries that are higher here, and with those alone', async () => {
      const { client } = await connect(stored({ a: 5, b: 2, c: 1 }, { a: 1 }));
      client.getPNCounter(NAME);
      await flush();
      await answer('COUNTER_RESPONSE', { p: { a: 3, b: 2, c: 4 }, n: { a: 1 } });

      const sent = counterFrames().filter((m) => m.type === 'COUNTER_SYNC');
      expect(sent.map((m) => m.payload)).toEqual([{ name: NAME, state: { p: { a: 5 }, n: {} } }]);
    });

    test('in sync, a reconnect sends one request per counter and nothing else', async () => {
      const { client } = await connect(stored({ a: 5 }));
      client.getPNCounter(NAME);
      client.getPNCounter('other');
      await flush();

      FakeSocket.last.close();
      await admit();
      await answer('COUNTER_RESPONSE', { p: { a: 5 }, n: {} });
      await answer('COUNTER_RESPONSE', { p: {}, n: {} }, 'other');
      await flush(1000);
      expect(counterFrames()).toEqual([request(), request('other')]);
    });

    test('an update causes no frame, also when more is known here', async () => {
      const { client } = await connect(stored({ a: 5 }));
      const counter = client.getPNCounter(NAME);
      await flush();
      const before = counterFrames();
      await answer('COUNTER_UPDATE', { p: { b: 1 }, n: {} });
      await flush(1000);
      expect(counter.get()).toBe(6);
      expect(counterFrames()).toEqual(before);
    });

    test('a storage that answers after the server causes a second request', async () => {
      const { client, storage } = await connect(stored({ a: 5 }));
      let release!: () => void;
      const held = new Promise<void>((resolve) => (release = resolve));
      storage.gate = ({ op, key }) => (op === 'getMeta' && key === KEY ? held : undefined);
      client.getPNCounter(NAME);
      await answer('COUNTER_RESPONSE', { p: {}, n: {} });
      expect(counterFrames()).toEqual([request()]);

      release();
      await flush();
      expect(counterFrames()).toEqual([request(), request()]);
      await answer('COUNTER_RESPONSE', { p: {}, n: {} });
      expect(
        counterFrames()
          .slice(2)
          .map((m) => m.payload.state),
      ).toEqual([{ p: { a: 5 }, n: {} }]);
    });

    test('a request that cannot be sent does not keep the next counter from asking', async () => {
      const { client } = await connect();
      client.getPNCounter(NAME);
      client.getPNCounter('other');
      await flush();

      // An error of the socket itself is caught below the engine and would prove nothing.
      const manager = (client as any).syncEngine.webSocketManager;
      const send = manager.sendMessage.bind(manager);
      jest.spyOn(manager, 'sendMessage').mockImplementation((message: any, key) => {
        if (message.payload?.name === NAME) throw new Error('not sent');
        return send(message, key);
      });
      FakeSocket.last.close();
      await admit();
      expect(counterFrames()).toEqual([request('other')]);
      expect(client.getConnectionState()).toBe('CONNECTED');
    });
  });

  describe('the writer id', () => {
    test('two clients with one nodeId count apart', async () => {
      const server = new PNCounterImpl({ nodeId: 'server' });
      for (const delta of [5, 3]) {
        const { client } = await connect(new Disk(), { nodeId: 'x' });
        client.getPNCounter(NAME).addAndGet(delta);
        await flush(50);
        for (const { type, payload } of counterFrames()) {
          if (type === 'COUNTER_SYNC') server.merge(PNCounterImpl.objectToState(payload.state));
        }
      }
      expect(server.get()).toBe(8);
    });

    test('an increment before the stored state was read is not lost', async () => {
      const disk = new Disk();
      const before = open(disk, { nodeId: 'x' });
      before.client.getPNCounter(NAME).addAndGet(5);
      await flush(200);
      await before.client.close();

      const { client, storage } = open(disk, { nodeId: 'x' });
      let release!: () => void;
      const held = new Promise<void>((resolve) => (release = resolve));
      storage.gate = ({ op }) => (op === 'getMeta' ? held : undefined);
      const counter = client.getPNCounter(NAME);
      expect(counter.increment()).toBe(1);
      await flush();
      release();
      await flush();
      expect(counter.get()).toBe(6);
    });

    test('outside a secure context a client with a nodeId can be created, and counts', () => {
      const randomUUID = Object.getOwnPropertyDescriptor(Crypto.prototype, 'randomUUID')!;
      delete (Crypto.prototype as any).randomUUID;
      try {
        expect(typeof crypto.randomUUID).toBe('undefined');
        const { client } = open(new Disk(), { nodeId: 'x' });
        expect(client.getPNCounter(NAME).increment()).toBe(1);
      } finally {
        Object.defineProperty(Crypto.prototype, 'randomUUID', randomUUID);
      }
    });
  });

  describe('the local storage', () => {
    test('two tabs do not overwrite each other', async () => {
      const disk = new Disk();
      const [tab1, tab2] = [open(disk), open(disk)].map((tab) => tab.client.getPNCounter(NAME));
      await flush();
      tab1.addAndGet(3);
      await flush(200);
      tab2.addAndGet(2);
      await flush(200);

      const reloaded = open(disk).client.getPNCounter(NAME);
      await flush();
      expect(reloaded.get()).toBe(5);
    });

    test('a change is stored at once, and a thousand cause at most two store steps', async () => {
      const { client, storage } = open(new Disk());
      const counter = client.getPNCounter(NAME);
      await settle();
      for (let i = 0; i < 1000; i++) counter.increment();
      // No timer fires here.
      await settle(20);

      const state = storage.disk.meta.get(KEY) as PNCounterStateObject;
      expect(Object.values(state?.p ?? {})).toEqual([1000]);
      const steps = storage.calls.filter((call) => call.op === 'setMeta' && call.key === KEY);
      expect(steps.length).toBeLessThanOrEqual(2);
    });

    describe('a stored entry that cannot be read is not overwritten', () => {
      const total = () => {
        const { p } = disk.meta.get(KEY) as PNCounterStateObject;
        return Object.values(p).reduce((sum, count) => sum + count, 0);
      };
      const unreadable = ({ op, key }: { op: string; key: string }) => {
        if (op === 'getMeta' && key === KEY) throw new Error('unreadable');
      };
      let disk: Disk;

      /** A session whose reads fail while its writes succeed, as with a wrong passphrase. */
      async function openUnreadable() {
        const { client, storage } = await connect(disk);
        storage.gate = unreadable;
        const counter = client.getPNCounter(NAME);
        await flush(200);
        return { client, storage, counter };
      }

      beforeEach(() => {
        disk = stored({ old: 7 });
      });

      test('by opening the counter alone', async () => {
        const { counter } = await openUnreadable();
        expect(counter.get()).toBe(0);
        await flush();
        expect(total()).toBe(7);
      });

      test('by an answer or an update of the server', async () => {
        await openUnreadable();
        await answer('COUNTER_RESPONSE', { p: {}, n: {} });
        await answer('COUNTER_UPDATE', { p: { z: 1 }, n: {} });
        await flush(200);

        const next = open(disk).client.getPNCounter(NAME);
        await flush();
        expect(next.get()).toBe(7);
      });

      test('by a change, which reaches the server all the same', async () => {
        const { client, counter } = await openUnreadable();
        counter.addAndGet(2);
        await flush(200);
        const { state } = counterFrames().at(-1)!.payload;
        expect(Object.values(state.p)).toEqual([2]);
        await client.close();

        const next = (await connect(disk)).client.getPNCounter(NAME);
        await flush();
        expect(next.get()).toBe(7);
        await answer('COUNTER_RESPONSE', state);
        expect(next.get()).toBe(9);
        expect(counterFrames().at(-1)!.payload.state).toEqual({ p: { old: 7 }, n: {} });
      });

      test('and the first step that can read stores everything', async () => {
        const { storage, counter } = await openUnreadable();
        counter.increment();
        await flush(200);
        expect(total()).toBe(7);

        storage.gate = () => undefined;
        counter.increment();
        await flush();
        expect(counter.get()).toBe(9);
        expect(total()).toBe(9);
      });
    });
  });
});
