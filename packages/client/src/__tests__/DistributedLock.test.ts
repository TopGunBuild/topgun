import { serialize, deserialize } from '@topgunbuild/core';
import { SingleServerProvider } from '../connection/SingleServerProvider';
import { DistributedLock } from '../DistributedLock';
import { SyncEngine } from '../SyncEngine';
import { Disk, Storage } from './helpers/orMapHarness';

jest.mock('../utils/logger', () => ({
  logger: { debug: jest.fn(), info: jest.fn(), warn: jest.fn(), error: jest.fn() },
}));

// The handle, the lock manager and the engine are the real ones: a mocked engine
// once hid that a refusal reached the handle as a grant. Only the socket and the
// clock are fake, and the test plays the server.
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

const NAME = 'job';

describe('DistributedLock', () => {
  let engine: SyncEngine;
  let realWebSocket: unknown;

  const flush = (ms = 0) => jest.advanceTimersByTimeAsync(ms);
  const lockFrames = () => FakeSocket.last.sent.filter((m) => m.type.startsWith('LOCK_'));
  const lastFrame = () => lockFrames().at(-1);

  /** Opens the socket the engine asked for and authenticates on it. */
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

  /** The server's answer to the request whose frame is given: the last one by default. */
  async function grant(fencingToken: number, frame = lastFrame()) {
    const { requestId, name } = frame.payload;
    FakeSocket.last.receive({ type: 'LOCK_GRANTED', payload: { requestId, name, fencingToken } });
    await flush();
  }
  async function released(success: boolean, frame = lastFrame()) {
    const { requestId, name } = frame.payload;
    FakeSocket.last.receive({ type: 'LOCK_RELEASED', payload: { requestId, name, success } });
    await flush();
  }

  /** What a promise has settled with by now, without waiting for it. */
  async function now<T>(promise: Promise<T>): Promise<T | 'pending' | undefined> {
    let state: T | 'pending' | undefined = 'pending';
    void promise.then((v) => (state = v));
    await flush();
    return state;
  }

  async function held(lock: DistributedLock, ttl: number, token: number) {
    const result = lock.lock(ttl);
    await flush();
    await grant(token);
    expect(await now(result)).toBe(true);
  }

  beforeEach(async () => {
    jest.useFakeTimers();
    jest.clearAllMocks();
    realWebSocket = (global as any).WebSocket;
    (global as any).WebSocket = FakeSocket;
    engine = new SyncEngine({
      nodeId: 'n',
      connectionProvider: new SingleServerProvider({ url: 'ws://localhost:1' }),
      storageAdapter: new Storage(new Disk()),
      heartbeat: { enabled: false },
    } as any);
    engine.setAuthToken('t');
    await admit();
  });

  afterEach(() => {
    engine.close();
    jest.useRealTimers();
    (global as any).WebSocket = realWebSocket;
  });

  describe('result of lock()', () => {
    test('a grant is true, and unlock() releases it with its token', async () => {
      const lock = new DistributedLock(engine, NAME);
      await held(lock, 5000, 10);
      expect(lock.isLocked()).toBe(true);

      const done = lock.unlock();
      expect(lock.isLocked()).toBe(false);
      expect(lastFrame()).toMatchObject({
        type: 'LOCK_RELEASE',
        payload: { name: NAME, fencingToken: 10 },
      });
      await released(true);
      expect(await now(done)).toBeUndefined();
    });

    test('a refusal is false', async () => {
      const lock = new DistributedLock(engine, NAME);
      const result = lock.lock(5000);
      await released(false);
      expect(await now(result)).toBe(false);
      expect(lock.isLocked()).toBe(false);
    });

    test('an answer of the wrong kind is no grant', async () => {
      const lock = new DistributedLock(engine, NAME);
      const result = lock.lock(5000);
      await released(true);
      expect(await now(result)).toBe(false);
      expect(lock.isLocked()).toBe(false);
    });

    test('a failed lock() leaves the lease the handle holds', async () => {
      const lock = new DistributedLock(engine, NAME);
      await held(lock, 60_000, 1);
      const again = lock.lock(1000);
      await released(false);
      expect(await now(again)).toBe(false);
      expect(lock.isLocked()).toBe(true);
    });

    test('a grant after 45 s for a ttl of 60 s is true', async () => {
      const lock = new DistributedLock(engine, NAME);
      const result = lock.lock(60_000);
      await flush(45_000);
      expect(await now(result)).toBe('pending');
      await grant(1);
      expect(await now(result)).toBe(true);
    });

    test('unlock() without a lock sends nothing', async () => {
      await new DistributedLock(engine, NAME).unlock();
      expect(lockFrames()).toEqual([]);
    });
  });

  describe('a lost connection settles what waits', () => {
    const waysToLose: [string, () => void][] = [
      ['the socket closes', () => FakeSocket.last.close()],
      ['close()', () => engine.close()],
      ['resetConnection()', () => engine.resetConnection()],
    ];

    test.each(waysToLose)('%s', async (_name, lose) => {
      const other = new DistributedLock(engine, 'other');
      await held(other, 60_000, 1);

      const set = jest.spyOn(global, 'setTimeout');
      const acquire = new DistributedLock(engine, NAME).lock(60_000);
      const release = other.unlock();
      expect(lockFrames()).toHaveLength(3);
      const timers = set.mock.results.map((r) => r.value);
      set.mockRestore();
      expect(timers).toHaveLength(2);

      const cleared = jest.spyOn(global, 'clearTimeout');
      lose();
      let result: unknown = 'pending';
      let ended = false;
      void acquire.then((v) => (result = v));
      void release.then(() => (ended = true));
      // Microtasks only: the clock stands still, so no timer can have settled them.
      for (let i = 0; i < 20; i++) await Promise.resolve();
      expect({ result, ended }).toEqual({ result: false, ended: true });
      for (const timer of timers) expect(cleared).toHaveBeenCalledWith(timer);
      cleared.mockRestore();
    });

    test('close() leaves no timer', async () => {
      const other = new DistributedLock(engine, 'other');
      await held(other, 60_000, 1);
      void new DistributedLock(engine, NAME).lock(60_000);
      void other.unlock();
      engine.close();
      await flush();
      expect(jest.getTimerCount()).toBe(0);
    });
  });

  describe('the lease (TG-LOCK-001)', () => {
    test('it ends ttl after the moment of sending, not after the answer', async () => {
      const lock = new DistributedLock(engine, NAME);
      const result = lock.lock(10_000);
      await flush(2000);
      await grant(1);
      expect(await now(result)).toBe(true);
      await flush(7999);
      expect(lock.isLocked()).toBe(true);
      await flush(1);
      expect(lock.isLocked()).toBe(false);
    });

    test('a grant that arrives after the lease is over is false', async () => {
      const lock = new DistributedLock(engine, NAME);
      const result = lock.lock(1000);
      await flush(1500);
      const frames = lockFrames().length;
      await grant(1);
      expect(await now(result)).toBe(false);
      expect(lock.isLocked()).toBe(false);
      expect(lockFrames()).toHaveLength(frames);
    });

    test('a second lock() does not move the end', async () => {
      const lock = new DistributedLock(engine, NAME);
      await held(lock, 1000, 1);
      await flush(500);
      await held(lock, 30_000, 1);
      await flush(499);
      expect(lock.isLocked()).toBe(true);
      await flush(1);
      expect(lock.isLocked()).toBe(false);
    });

    test('a grant nobody waits for any more still dates the lease of its token', async () => {
      const lock = new DistributedLock(engine, NAME);
      const first = lock.lock(10_000);
      const firstFrame = lastFrame();
      await flush(15_000);
      expect(await now(first)).toBe(false);
      await grant(1, firstFrame);
      expect(lock.isLocked()).toBe(false);

      const second = lock.lock(10_000);
      await grant(1);
      expect(await now(second)).toBe(false);
      expect(lock.isLocked()).toBe(false);
    });
  });

  // The server handles every frame in a task of its own, so answers can overtake
  // each other, and the last request sent can be the first one handled.
  describe('answers that overtake each other', () => {
    test('a lease ends at the earliest end of the requests under way with it', async () => {
      const [short, long] = [new DistributedLock(engine, NAME), new DistributedLock(engine, NAME)];
      const other = new DistributedLock(engine, 'other');
      void other.lock(500);
      const first = short.lock(1000);
      const firstFrame = lastFrame();
      const second = long.lock(60_000);
      await grant(1);
      expect(await now(second)).toBe(true);
      await grant(1, firstFrame);
      expect(await now(first)).toBe(true);
      await flush(999);
      expect([short.isLocked(), long.isLocked()]).toEqual([true, true]);
      await flush(1);
      expect([short.isLocked(), long.isLocked()]).toEqual([false, false]);
    });

    test('an older grant after a newer one is no lock and leaves the newer', async () => {
      const [one, two, three] = [1, 2, 3].map(() => new DistributedLock(engine, NAME));
      await held(one, 60_000, 1);
      const late = two.lock(60_000);
      const lateFrame = lastFrame();
      void one.unlock();
      await released(true);
      await held(three, 60_000, 2);
      await grant(1, lateFrame);
      expect(await now(late)).toBe(false);
      expect([two.isLocked(), three.isLocked()]).toEqual([false, true]);
      void three.unlock();
      expect(lastFrame().payload.fencingToken).toBe(2);
    });

    test('an older grant that nobody waits for leaves the newer', async () => {
      const [one, two, three] = [1, 2, 3].map(() => new DistributedLock(engine, NAME));
      await held(one, 60_000, 1);
      const late = two.lock(1000);
      const lateFrame = lastFrame();
      await flush(6000);
      expect(await now(late)).toBe(false);
      void one.unlock();
      await released(true);
      await held(three, 60_000, 2);
      await grant(1, lateFrame);
      expect(three.isLocked()).toBe(true);

      // It has not taken the place of the newer one either, whose end stays.
      await flush(30_000);
      await held(three, 60_000, 2);
      await flush(30_000);
      expect(three.isLocked()).toBe(false);
    });

    test('a lower token for a request sent later is a new lock', async () => {
      // Each node of a cluster counts its own tokens.
      const lock = new DistributedLock(engine, NAME);
      await held(lock, 1000, 5);
      await flush(1000);
      await held(lock, 60_000, 1);
      expect(lock.isLocked()).toBe(true);
    });

    test('a late grant of the token held ends the lease by time', async () => {
      const lock = new DistributedLock(engine, NAME);
      const first = lock.lock(10_000);
      const firstFrame = lastFrame();
      await flush(15_000);
      expect(await now(first)).toBe(false);
      // The server handled the first request just before the second.
      await held(lock, 10_000, 1);
      await grant(1, firstFrame);
      expect(lock.isLocked()).toBe(false);
      void lock.unlock();
      expect(lastFrame()).toMatchObject({ type: 'LOCK_RELEASE', payload: { fencingToken: 1 } });
    });
  });

  describe('unlock() and leases that ended', () => {
    test('a lease from before a lost connection is over, and its unlock() sends nothing', async () => {
      const [one, two] = [new DistributedLock(engine, NAME), new DistributedLock(engine, NAME)];
      await held(one, 60_000, 1);
      await held(two, 60_000, 1);
      FakeSocket.last.close();
      expect([one.isLocked(), two.isLocked()]).toEqual([false, false]);
      await admit();

      await held(two, 60_000, 1);
      expect([one.isLocked(), two.isLocked()]).toEqual([false, true]);
      const frames = lockFrames().length;
      void one.unlock();
      await flush();
      expect(lockFrames()).toHaveLength(frames);
      expect(two.isLocked()).toBe(true);
    });

    test('a grant that was under way during a release is no lock', async () => {
      const lock = new DistributedLock(engine, NAME);
      await held(lock, 60_000, 1);
      void lock.unlock();
      const releaseFrame = lastFrame();
      const again = lock.lock(60_000);
      await grant(1);
      expect(await now(again)).toBe(false);
      expect(lock.isLocked()).toBe(false);
      await released(true, releaseFrame);
      expect(lock.isLocked()).toBe(false);
    });

    test('a lock taken while the release still waits is kept', async () => {
      const lock = new DistributedLock(engine, NAME);
      await held(lock, 60_000, 1);
      const release = lock.unlock();
      const releaseFrame = lastFrame();
      await held(lock, 60_000, 2);
      await released(true, releaseFrame);
      expect(await now(release)).toBeUndefined();
      expect(lock.isLocked()).toBe(true);
    });

    test('unlock() after the time is over sends the release', async () => {
      const lock = new DistributedLock(engine, NAME);
      await held(lock, 1000, 7);
      await flush(1001);
      expect(lock.isLocked()).toBe(false);
      void lock.unlock();
      expect(lastFrame()).toMatchObject({ type: 'LOCK_RELEASE', payload: { fencingToken: 7 } });
    });

    test('unlock() of a lease a newer grant replaced sends nothing, even once its token is valid again', async () => {
      const [one, two] = [new DistributedLock(engine, NAME), new DistributedLock(engine, NAME)];
      await held(one, 300, 1);
      await flush(301);
      await held(two, 60_000, 2);
      // A restarted server counts the grants of a name from 1 again.
      FakeSocket.last.close();
      await admit();
      await held(two, 60_000, 1);

      const frames = lockFrames().length;
      void one.unlock();
      await flush();
      expect(lockFrames()).toHaveLength(frames);
      expect(two.isLocked()).toBe(true);
    });
  });

  describe('ttl', () => {
    const { logger } = jest.requireMock('../utils/logger');

    test.each([0, -5, -0.5, NaN, Infinity, 2 ** 63])(
      '%p is refused without a frame',
      async (ttl) => {
        const lock = new DistributedLock(engine, NAME);
        const warned = logger.warn.mock.calls.length;
        expect(await now(lock.lock(ttl))).toBe(false);
        expect(lockFrames()).toEqual([]);
        expect(logger.warn.mock.calls.length).toBe(warned + 1);

        await held(lock, 60_000, 1);
        expect(await now(lock.lock(ttl))).toBe(false);
        expect(lockFrames()).toHaveLength(1);
        expect(lock.isLocked()).toBe(true);
      },
    );

    test('it is rounded up', async () => {
      const lock = new DistributedLock(engine, NAME);
      void lock.lock(1500.5);
      expect(lastFrame().payload.ttl).toBe(1501);
    });

    test('one above the longest timer still waits for its answer', async () => {
      const lock = new DistributedLock(engine, NAME);
      const result = lock.lock(3e9);
      await flush(1000);
      expect(await now(result)).toBe('pending');
      await grant(1);
      expect(await now(result)).toBe(true);
      expect(lock.isLocked()).toBe(true);
    });
  });
});
