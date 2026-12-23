/**
 * What a client on the HTTP transport does around a failed poll: the real
 * provider and the real engine over a scripted `fetch`. A write is delivered when
 * the fake server answered the request that carried it; the engine's view of the
 * connection and the provider's requests are asserted together, because each of
 * them alone looked healthy while the pair had stopped sending.
 */
import { HLC, serialize, deserialize } from '@topgunbuild/core';
import { HttpSyncProvider } from '../connection/HttpSyncProvider';
import { QueryHandle } from '../QueryHandle';
import { SyncEngine, SyncEngineConfig } from '../SyncEngine';
import { SyncState } from '../SyncState';
import type { IStorageAdapter } from '../IStorageAdapter';
import { logger } from '../utils/logger';

const POLL_MS = 1_000;
const RESEND_MS = 10_000;

interface SentRequest {
  at: number;
  ops: string[];
  queries: number;
  floors: unknown;
  bytes: number;
  syncMaps: Array<{ mapName: string; lastSyncTimestamp: { millis: number } }>;
  /** True once a good answer to it was produced. */
  answered: boolean;
  aborted: () => boolean;
}

type Reply = (request: SentRequest) => Response | Promise<Response>;

function response(body: unknown, status = 200): Response {
  const bytes = serialize(body);
  return {
    ok: status >= 200 && status < 300,
    status,
    statusText: String(status),
    arrayBuffer: async () =>
      bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength),
  } as unknown as Response;
}

const serverHlc = () => ({ millis: Date.now(), counter: 0, nodeId: 'server' });

/** The server's answer to a request whose operations were all accepted. */
const accepted = (request: SentRequest, extra: Record<string, unknown> = {}) =>
  response({
    serverHlc: serverHlc(),
    ...(request.ops.length > 0 ? { ack: { lastId: request.ops[request.ops.length - 1] } } : {}),
    ...extra,
  });

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/** Answers every request as a healthy server, except those `next()` scripts. */
class FakeServer {
  readonly requests: SentRequest[] = [];
  maxInFlight = 0;
  /** The largest body it takes; the server's own bound. */
  bodyLimit = 2 * 1024 * 1024;
  private inFlight = 0;
  private script: Reply[] = [];

  /** Scripts the replies to the upcoming requests, one each. */
  next(...replies: Reply[]): void {
    this.script.push(...replies);
  }

  /** Requests that carried operations, as op-id lists in request order. */
  opRequests(): string[][] {
    return this.requests.filter((r) => r.ops.length > 0).map((r) => r.ops);
  }

  readonly fetch = (async (_url: string, init: { body: ArrayBuffer; signal: AbortSignal }) => {
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- request body is the provider's dynamic msgpack object
    const body = deserialize<any>(new Uint8Array(init.body));
    const request: SentRequest = {
      at: Date.now(),
      ops: (body.operations ?? []).map((op: { id: string }) => op.id),
      queries: (body.queries ?? []).length,
      floors: body.opOriginFloors,
      bytes: init.body.byteLength,
      syncMaps: body.syncMaps ?? [],
      answered: false,
      aborted: () => init.signal.aborted,
    };
    this.requests.push(request);
    this.inFlight += 1;
    this.maxInFlight = Math.max(this.maxInFlight, this.inFlight);
    try {
      const reply = this.script.shift() ?? ((r: SentRequest) => accepted(r));
      const answer = request.bytes > this.bodyLimit ? response({}, 413) : await reply(request);
      request.answered = answer.ok && !('lost' in answer);
      return answer;
    } finally {
      this.inFlight -= 1;
    }
  }) as unknown as typeof fetch;
}

const networkError: Reply = () => {
  throw new Error('network down');
};

function memoryStorage() {
  let nextId = 1;
  return {
    initialize: jest.fn(async () => undefined),
    getMeta: jest.fn(async (key: string) =>
      key === '__sys__:ormapBackfillDone' ? true : undefined,
    ),
    setMeta: jest.fn().mockResolvedValue(undefined),
    appendOpLog: jest.fn(async () => nextId++),
    getPendingOps: jest.fn().mockResolvedValue([]),
    markOpsSynced: jest.fn().mockResolvedValue(undefined),
    deleteOp: jest.fn().mockResolvedValue(undefined),
    getAllKeys: jest.fn().mockResolvedValue([]),
    getAllMetaKeys: jest.fn().mockResolvedValue([]),
  };
}

describe('recovery of the HTTP transport', () => {
  let server: FakeServer;
  let storage: ReturnType<typeof memoryStorage>;
  let hlc: HLC;
  let providers: HttpSyncProvider[];
  let engines: SyncEngine[];

  beforeEach(() => {
    jest.useFakeTimers();
    server = new FakeServer();
    storage = memoryStorage();
    hlc = new HLC('http-client');
    providers = [];
    engines = [];
  });

  afterEach(async () => {
    for (const engine of engines) engine.close();
    for (const provider of providers) await provider.close();
    jest.useRealTimers();
    jest.restoreAllMocks();
  });

  const advance = (ms: number) => jest.advanceTimersByTimeAsync(ms);

  function newProvider(overrides: Record<string, unknown> = {}) {
    const provider = new HttpSyncProvider({
      url: 'http://mock.invalid',
      clientId: 'http-client',
      hlc,
      pollIntervalMs: POLL_MS,
      fetchImpl: server.fetch,
      ...overrides,
    });
    providers.push(provider);
    return provider;
  }

  /** Every event the provider emits, in order; a frame is recorded by its type. */
  function record(provider: HttpSyncProvider) {
    const events: string[] = [];
    for (const name of ['connected', 'disconnected', 'reconnected', 'error'] as const) {
      provider.on(name, () => events.push(name));
    }
    provider.on('message', (_nodeId: string, data: Uint8Array) =>
      events.push(deserialize<{ type: string }>(data).type),
    );
    return events;
  }

  function newEngine(
    provider: unknown,
    config: Partial<SyncEngineConfig> = { heartbeat: { enabled: false } },
  ) {
    const engine = new SyncEngine({
      nodeId: 'http-client',
      connectionProvider: provider as SyncEngineConfig['connectionProvider'],
      storageAdapter: storage as unknown as IStorageAdapter,
      ...config,
    });
    engines.push(engine);
    return engine;
  }

  const write = (engine: SyncEngine, key: string) => {
    const timestamp = hlc.now();
    return engine.recordOperation('users', 'PUT', key, {
      record: { value: { key }, timestamp },
      timestamp,
    });
  };

  /** A connected provider and engine, past the first answered request. */
  async function boot(overrides: Record<string, unknown> = {}) {
    const provider = newProvider(overrides);
    const events = record(provider);
    const engine = newEngine(provider);
    await advance(600);
    expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
    server.requests.length = 0;
    events.length = 0;
    return { provider, engine, events };
  }

  it('1. a failed poll ends with the next answered one: connected, then reconnected, and later writes go out', async () => {
    const { engine, events } = await boot();
    server.next(networkError);

    await advance(POLL_MS);
    expect(engine.getConnectionState()).toBe(SyncState.DISCONNECTED);
    expect(events).toEqual(['disconnected']);

    await advance(POLL_MS);
    expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
    expect(events).toEqual(['disconnected', 'connected', 'reconnected']);

    await write(engine, 'after');
    await advance(POLL_MS);
    expect(server.opRequests()).toEqual([['1']]);
    expect(engine.getPendingOpsCount()).toBe(0);
  });

  describe('2. whatever made the poll fail', () => {
    const REQUEST_TIMEOUT_MS = 3_000;

    it.each([401, 429, 500])('status %i', async (status) => {
      const { engine, events } = await boot();
      server.next(() => response({}, status));
      await advance(POLL_MS);
      expect(engine.getConnectionState()).toBe(SyncState.DISCONNECTED);

      await advance(POLL_MS);
      expect(events).toEqual(['disconnected', 'connected', 'reconnected']);
      await write(engine, 'after');
      await advance(POLL_MS);
      expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
      expect(engine.getPendingOpsCount()).toBe(0);
    });

    it('an undecodable body', async () => {
      const { engine, events } = await boot();
      server.next(
        () =>
          ({
            ok: true,
            status: 200,
            statusText: 'OK',
            // A map header, and then nothing of the map.
            arrayBuffer: async () => new Uint8Array([0x82]).buffer,
          }) as unknown as Response,
      );
      await advance(2 * POLL_MS);
      expect(events).toEqual(['disconnected', 'connected', 'reconnected']);
      await write(engine, 'after');
      await advance(POLL_MS);
      expect(engine.getPendingOpsCount()).toBe(0);
    });

    /** An answer that would be visible in every way if it were processed. */
    const lateAnswer = () =>
      response({
        serverHlc: { millis: Date.now() + 5_000, counter: 0, nodeId: 'late-server' },
        deltas: [
          {
            mapName: 'users',
            records: [{ key: 'late', record: {}, eventType: 'PUT' }],
            serverSyncTimestamp: serverHlc(),
          },
        ],
      });

    const stalls: Array<
      [string, (late: ReturnType<typeof deferred<Response | ArrayBuffer>>) => Reply]
    > = [
      [
        'a request that never answers, whatever the abort signal says',
        (late) => () => late.promise as Promise<Response>,
      ],
      [
        'a body that never ends',
        (late) => () =>
          ({
            ok: true,
            status: 200,
            statusText: 'OK',
            arrayBuffer: () => late.promise,
          }) as unknown as Response,
      ],
    ];

    for (const [title, stall] of stalls) {
      it.each(['answers late', 'fails late'])(`${title}: it %s`, async (end) => {
        const { engine, events } = await boot({ requestTimeoutMs: REQUEST_TIMEOUT_MS });
        const late = deferred<Response | ArrayBuffer>();
        server.next(stall(late));

        await advance(POLL_MS);
        expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
        await advance(REQUEST_TIMEOUT_MS);
        expect(events[0]).toBe('disconnected');
        await advance(POLL_MS);
        expect(events).toEqual(['disconnected', 'connected', 'reconnected']);
        await write(engine, 'after');
        await advance(POLL_MS);
        expect(engine.getPendingOpsCount()).toBe(0);

        const update = jest.spyOn(hlc, 'update');
        const before = [...events];
        if (end === 'fails late') late.reject(new Error('late failure'));
        else if (title.startsWith('a body')) {
          late.resolve(await lateAnswer().arrayBuffer());
        } else late.resolve(lateAnswer());
        // Before the next poll, so nothing but the late result can move anything. An
        // unhandled rejection fails the test by itself.
        await advance(POLL_MS / 10);
        expect(events).toEqual(before);
        expect(update).not.toHaveBeenCalled();
      });
    }
  });

  it('3. resetConnection() during a first connect is not undone by the rejection of the old one', async () => {
    const provider = newProvider();
    const pending = deferred<Response>();
    server.next(
      () => new Promise<Response>(() => {}),
      () => pending.promise,
    );
    const engine = newEngine(provider);
    await advance(0);
    engine.resetConnection();
    const states: SyncState[] = [];
    engine.onConnectionStateChange(({ to }) => states.push(to));

    await advance(POLL_MS / 10);
    expect(states).toEqual([]);
    pending.resolve(accepted(server.requests[1]));
    await advance(0);
    expect(states).not.toContain(SyncState.DISCONNECTED);
    expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
  });

  it('3. a failed first connect keeps polling and connects at the first answered poll', async () => {
    const provider = newProvider();
    const events = record(provider);
    server.next(networkError, networkError, networkError);
    const started = Date.now();
    const engine = newEngine(provider);

    await advance(0);
    expect(engine.getConnectionState()).toBe(SyncState.DISCONNECTED);
    await advance(3 * POLL_MS);

    expect(server.requests.map((r) => r.at - started)).toEqual([
      0,
      POLL_MS,
      2 * POLL_MS,
      3 * POLL_MS,
    ]);
    expect(events).toEqual(['error', 'connected']);
    expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
  });

  it('4. a first connect is established once, at once, and with nothing the transport cannot answer', async () => {
    const warn = jest.spyOn(logger, 'warn');
    const provider = newProvider();
    const events = record(provider);
    const send = jest.spyOn(provider, 'send');
    const engine = newEngine(provider);

    await advance(0);

    expect(events).toEqual(['connected']);
    expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
    expect(send.mock.calls.map(([data]) => deserialize<{ type: string }>(data).type)).not.toContain(
      'DEVICE_HELLO',
    );
    await advance(POLL_MS);
    expect(
      warn.mock.calls.filter((args) => String(args[1]).includes('Invalid state transition')),
    ).toEqual([]);
  });

  it.each([
    ['the request was never sent', networkError],
    [
      'the answer was lost',
      () =>
        ({
          ok: true,
          status: 200,
          statusText: 'OK',
          lost: true,
          arrayBuffer: async () => {
            throw new Error('connection reset while reading the answer');
          },
        }) as unknown as Response,
    ],
  ])(
    '5. writes before, during and after an outage are each answered once (%s)',
    async (_name, fail) => {
      const { engine } = await boot();

      await write(engine, 'before');
      server.next(fail);
      await advance(POLL_MS);
      expect(engine.getConnectionState()).toBe(SyncState.DISCONNECTED);

      await write(engine, 'during');
      expect(engine.getPendingOpsCount()).toBe(2);
      await advance(POLL_MS);
      await write(engine, 'after');
      await advance(POLL_MS);

      // The failed request's op is in the very next request, and the engine's own
      // flush on the recovery does not add it once more.
      expect(server.requests.map((r) => [r.ops, r.answered])).toEqual([
        [['1'], false],
        [['1'], true],
        [['2', '3'], true],
      ]);
      expect(engine.getPendingOpsCount()).toBe(0);
      await advance(3 * RESEND_MS);
      expect(server.opRequests()).toHaveLength(3);
    },
  );

  describe('6. a request slower than the poll interval and the resend delay', () => {
    const SLOW_MS = 25_000;

    it('(i) an op of the pending request is in no later one', async () => {
      const { engine, events } = await boot();
      await write(engine, 'slow');
      server.next(async (r) => {
        await new Promise((resolve) => setTimeout(resolve, SLOW_MS));
        return accepted(r);
      });

      await advance(POLL_MS + SLOW_MS);
      expect(server.maxInFlight).toBe(1);
      expect(engine.getPendingOpsCount()).toBe(0);

      await advance(3 * RESEND_MS);
      expect(server.opRequests()).toEqual([['1']]);
      expect(events.filter((e) => e !== 'OP_ACK')).toEqual([]);
    });

    it('(ii) an op queued behind it is once in exactly the next request', async () => {
      const { engine } = await boot();
      server.next(async (r) => {
        await new Promise((resolve) => setTimeout(resolve, SLOW_MS));
        return accepted(r);
      });
      await advance(POLL_MS);
      expect(server.requests).toHaveLength(1);

      await write(engine, 'behind');
      await advance(SLOW_MS + POLL_MS);
      expect(server.maxInFlight).toBe(1);
      expect(server.requests[1].ops).toEqual(['1']);

      await advance(3 * RESEND_MS);
      expect(server.opRequests()).toEqual([['1']]);
      expect(engine.getPendingOpsCount()).toBe(0);
    });
  });

  describe('7. close() ends the session', () => {
    const queueOp = (provider: HttpSyncProvider, id: string) =>
      provider.send(
        serialize({ type: 'OP_BATCH', payload: { ops: [{ id, mapName: 'users', key: id }] } }),
      );

    /** Nothing of the closed session is left, and nothing of it comes back. */
    async function expectOver(provider: HttpSyncProvider, events: string[]) {
      expect(jest.getTimerCount()).toBe(0);
      const requests = server.requests.length;
      const before = [...events];
      provider.forceReconnect();
      await advance(5 * POLL_MS);
      expect(server.requests).toHaveLength(requests);
      expect(events).toEqual(before);
      expect(provider.isConnected()).toBe(false);
      expect(jest.getTimerCount()).toBe(0);
    }

    it.each(['answers', 'fails'])('with a poll in flight that %s late', async (end) => {
      const provider = newProvider();
      await provider.connect();
      const events = record(provider);
      const late = deferred<Response>();
      server.next(() => late.promise);
      queueOp(provider, '1');
      await advance(POLL_MS);
      const [, inFlight] = server.requests;
      expect(inFlight.ops).toEqual(['1']);

      await provider.close();
      expect(inFlight.aborted()).toBe(true);
      if (end === 'answers') late.resolve(accepted(inFlight));
      else late.reject(new Error('late failure'));
      await advance(0);

      await expectOver(provider, events);
      expect(events).toEqual([]);
    });

    it('with a first connect in flight: it rejects, and its late answer starts nothing', async () => {
      const provider = newProvider();
      const events = record(provider);
      const late = deferred<Response>();
      server.next(() => late.promise);
      const connecting = provider.connect();
      const outcome = connecting.then(
        () => 'resolved',
        () => 'rejected',
      );
      await provider.close();
      expect(await outcome).toBe('rejected');

      late.resolve(accepted(server.requests[0]));
      await advance(0);
      await expectOver(provider, events);
      expect(events).toEqual([]);
    });

    it('between retries', async () => {
      const provider = newProvider();
      const events = record(provider);
      server.next(networkError, networkError);
      await expect(provider.connect()).rejects.toThrow('network down');
      await advance(POLL_MS);
      expect(server.requests).toHaveLength(2);

      await provider.close();
      await expectOver(provider, events);
      expect(events).toEqual(['error']);
    });

    it('inside a message handler, in the middle of a response', async () => {
      const provider = newProvider();
      await provider.connect();
      provider.on('message', () => void provider.close());
      const events = record(provider);
      queueOp(provider, '1');
      server.next((r) =>
        accepted(r, {
          deltas: [
            {
              mapName: 'users',
              records: [{ key: 'a', record: {}, eventType: 'PUT' }],
              serverSyncTimestamp: serverHlc(),
            },
          ],
        }),
      );
      await advance(POLL_MS);

      // The handler ran first: neither the listeners behind it nor the rest of
      // the response follow.
      expect(events).toEqual([]);
      await expectOver(provider, events);
    });

    it('inside a message handler of a first connect: connect() rejects', async () => {
      const provider = newProvider();
      provider.on('message', () => void provider.close());
      const events = record(provider);
      queueOp(provider, '1');
      await expect(provider.connect()).rejects.toThrow('closed');
      await expectOver(provider, events);
      expect(events).toEqual([]);
    });

    it('inside a disconnected handler: the failed request is not sent again', async () => {
      const provider = newProvider();
      await provider.connect();
      const events = record(provider);
      provider.on('disconnected', () => void provider.close());
      queueOp(provider, '1');
      server.next(networkError);
      await advance(POLL_MS);

      expect(events).toEqual(['disconnected']);
      await expectOver(provider, events);
    });

    it('inside fetch itself, before it returned: a later connect() makes its own requests', async () => {
      let closing = true;
      const provider: HttpSyncProvider = newProvider({
        fetchImpl: ((url: string, init: RequestInit) => {
          if (closing) void provider.close();
          return server.fetch(url, init);
        }) as typeof fetch,
      });
      await expect(provider.connect()).rejects.toThrow('closed');
      closing = false;
      const events = record(provider);

      await provider.connect();
      await advance(3 * POLL_MS);
      expect(events).toEqual(['connected']);
      expect(server.requests).toHaveLength(1 + 1 + 3);
    });

    it('inside a connected handler of a recovery: reconnected does not follow', async () => {
      const provider = newProvider();
      await provider.connect();
      provider.on('connected', () => void provider.close());
      const events = record(provider);
      server.next(networkError);
      await advance(2 * POLL_MS);

      expect(events).toEqual(['disconnected']);
      await expectOver(provider, events);
    });

    it('and a connect() after it starts anew while the old request is still unsettled', async () => {
      const provider = newProvider();
      await provider.connect();
      const late = deferred<Response>();
      server.next(() => late.promise);
      queueOp(provider, 'old');
      await advance(POLL_MS);
      await provider.close();
      const events = record(provider);

      await provider.connect();
      expect(events).toEqual(['connected']);
      queueOp(provider, 'new');
      await advance(POLL_MS);
      expect(server.opRequests()).toEqual([['old'], ['new']]);

      const before = [...events];
      late.resolve(accepted(server.requests[1]));
      await advance(0);
      expect(events).toEqual(before);
      await advance(POLL_MS);
      expect(provider.isConnected()).toBe(true);
    });
  });

  it('8. forceReconnect() puts no op in two requests, nor twice in one', async () => {
    const { provider, engine } = await boot();
    const ids: unknown[] = [];
    for (const name of ['connected', 'disconnected', 'reconnected'] as const) {
      provider.on(name, (nodeId: string) => ids.push(nodeId));
    }

    await write(engine, 'queued');
    provider.forceReconnect();
    await advance(POLL_MS);

    const slow = deferred<void>();
    server.next(async (r) => {
      await slow.promise;
      return accepted(r);
    });
    await write(engine, 'in flight');
    await advance(POLL_MS);
    expect(server.opRequests()).toEqual([['1'], ['2']]);
    provider.forceReconnect();
    expect(engine.getConnectionState()).toBe(SyncState.DISCONNECTED);
    await advance(POLL_MS);
    slow.resolve();
    await advance(0);
    expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);

    await advance(3 * RESEND_MS);
    expect(server.opRequests()).toEqual([['1'], ['2']]);
    expect(engine.getPendingOpsCount()).toBe(0);
    expect(server.maxInFlight).toBe(1);
    expect(ids).toEqual(['http', 'http', 'http', 'http', 'http', 'http']);
  });

  describe('9. a recovering answer that refuses one op and accepts another', () => {
    const refuseFirst: Reply = (r) =>
      accepted(r, { errors: [{ code: 403, message: 'blocked by policy', context: '1' }] });

    async function recoverWithRefusal() {
      const { engine } = await boot();
      const rejected: string[] = [];
      engine.onWriteRejected((event) => rejected.push(event.key));
      await write(engine, 'refused');
      await write(engine, 'accepted');
      server.next(networkError, refuseFirst);
      await advance(POLL_MS);
      expect(engine.getConnectionState()).toBe(SyncState.DISCONNECTED);
      return { engine, rejected };
    }

    it('(i) does not send the refused op again', async () => {
      const { engine, rejected } = await recoverWithRefusal();
      await advance(POLL_MS);
      await advance(3 * RESEND_MS);

      expect(server.opRequests()).toEqual([
        ['1', '2'],
        ['1', '2'],
      ]);
      expect(rejected).toEqual(['refused']);
      expect(engine.getPendingOpsCount()).toBe(0);
    });

    it('(ii) does not send it again if storage would not delete it, and retries the delete at 10 s', async () => {
      const { engine, rejected } = await recoverWithRefusal();
      storage.deleteOp.mockRejectedValueOnce(new Error('storage refused the delete'));
      // The answer arrives, and the delete fails, within this poll interval.
      await advance(POLL_MS);
      await advance(RESEND_MS - POLL_MS - 1);
      expect(storage.deleteOp.mock.calls).toEqual([[1]]);
      expect(engine.getPendingOpsCount()).toBe(1);

      await advance(POLL_MS + 1);
      expect(storage.deleteOp.mock.calls).toEqual([[1], [1], [2]]);
      expect(engine.getPendingOpsCount()).toBe(0);

      await advance(3 * RESEND_MS);
      expect(server.opRequests()).toEqual([
        ['1', '2'],
        ['1', '2'],
      ]);
      expect(rejected).toEqual(['refused']);
      expect(storage.deleteOp).toHaveBeenCalledTimes(3);
    });
  });

  describe('10. the heartbeat', () => {
    it('does not disturb an idle connection', async () => {
      const provider = newProvider();
      const events = record(provider);
      const engine = newEngine(provider, {});
      const states: SyncState[] = [];
      await advance(600);
      engine.onConnectionStateChange(({ to }) => states.push(to));
      events.length = 0;

      await advance(60_000);
      expect(states).toEqual([]);
      expect(events).toEqual([]);
      expect(engine.isConnectionHealthy()).toBe(true);
    });

    it('leaves nothing outstanding when the provider moves from WebSocket to HTTP', async () => {
      const handlers = new Map<string, (...args: unknown[]) => void>();
      const provider: Record<string, unknown> = {
        transport: 'websocket',
        connect: async () => {},
        isConnected: () => true,
        getConnectedNodes: () => ['node'],
        on: (event: string, handler: (...args: unknown[]) => void) => handlers.set(event, handler),
        off: () => {},
        send: jest.fn(),
        forceReconnect: jest.fn(),
        close: async () => {},
      };
      const engine = newEngine(provider, {});
      handlers.get('connected')!('node');
      // Past the grace window and the first PING, which nothing answers.
      await advance(6_000);
      expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
      const sent = (provider.send as jest.Mock).mock.calls.map(
        ([data]) => deserialize<{ type: string }>(data).type,
      );
      expect(sent).toContain('PING');

      handlers.get('disconnected')!('node');
      provider.transport = 'http';
      handlers.get('connected')!('node');
      await advance(60_000);
      expect(engine.isConnectionHealthy()).toBe(true);
    });
  });

  describe('11. a registered query is asked for once per connection', () => {
    it('(i) when it was in a failed request', async () => {
      const { engine } = await boot();
      server.next(networkError);
      new QueryHandle(engine, 'users', {}).subscribe(() => {});

      await advance(4 * POLL_MS);
      expect(server.requests.map((r) => [r.queries, r.answered])).toEqual([
        [1, false],
        [0, true],
        [1, true],
        [0, true],
      ]);
    });

    it('(ii) when it was queued at forceReconnect()', async () => {
      const { provider, engine } = await boot();
      new QueryHandle(engine, 'users', {}).subscribe(() => {});
      provider.forceReconnect();

      await advance(3 * POLL_MS);
      expect(server.requests.map((r) => r.queries)).toEqual([0, 1, 0, 0]);
    });
  });

  describe('12. an exception while an answer is translated', () => {
    it('(i) in one delta leaves the ack and the other deltas in force', async () => {
      const { engine, events } = await boot({ syncMaps: ['broken'] });
      const delta = (mapName: string, records: unknown) => ({
        mapName,
        records,
        serverSyncTimestamp: { millis: 7, counter: 0, nodeId: 'server' },
      });
      const rows = [{ key: 'a', record: { value: 1, timestamp: hlc.now() }, eventType: 'PUT' }];
      await write(engine, 'written');
      server.next((r) =>
        accepted(r, {
          deltas: [delta('first', rows), delta('broken', null), delta('second', rows)],
        }),
      );

      await advance(POLL_MS);
      expect(events).toEqual(['OP_ACK', 'SERVER_EVENT', 'SERVER_EVENT']);
      expect(engine.getPendingOpsCount()).toBe(0);
      expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);

      await advance(3 * RESEND_MS);
      expect(server.opRequests()).toEqual([['1']]);
      expect(events).toHaveLength(3);
      // Its records reached nobody, so the next poll asks for them again.
      expect(server.requests[1].syncMaps).toEqual([
        { mapName: 'broken', lastSyncTimestamp: { millis: 0, counter: 0, nodeId: '' } },
      ]);
    });

    it('(ii) in the clock update leaves the ack in force', async () => {
      const { engine, events } = await boot();
      jest.spyOn(hlc, 'update').mockImplementation(() => {
        throw new Error('drift');
      });
      await write(engine, 'written');

      await advance(POLL_MS + 3 * RESEND_MS);
      expect(events).toEqual(['OP_ACK']);
      expect(server.opRequests()).toEqual([['1']]);
      expect(engine.getPendingOpsCount()).toBe(0);
      expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
    });
  });

  it('13. an answer with no verdict leaves the op to the resend, which delivers it', async () => {
    const { engine, events } = await boot();
    await write(engine, 'written');
    server.next(() =>
      response({ serverHlc: serverHlc(), errors: [{ code: 503, message: 'overloaded' }] }),
    );

    await advance(POLL_MS);
    expect(server.opRequests()).toEqual([['1']]);
    expect(events).toEqual([]);
    expect(engine.getPendingOpsCount()).toBe(1);

    await advance(RESEND_MS + POLL_MS);
    expect(server.opRequests()).toEqual([['1'], ['1']]);
    expect(events).toEqual(['OP_ACK']);
    expect(engine.getPendingOpsCount()).toBe(0);
  });

  it('13. a frame held in part is sent whole, so its ack retires nothing it did not carry', async () => {
    const provider = newProvider();
    await provider.connect();
    const frame = (...ids: string[]) =>
      provider.send(
        serialize({
          type: 'OP_BATCH',
          payload: { ops: ids.map((id) => ({ id, mapName: 'users', key: id })) },
        }),
      );
    const answer = deferred<Response>();
    server.next(() => answer.promise);
    frame('A');
    await advance(POLL_MS);
    frame('A', 'B');
    // No verdict on A: only a request that carries it again can get one.
    answer.resolve(response({ serverHlc: serverHlc(), errors: [{ code: 503, message: 'busy' }] }));

    await advance(POLL_MS);
    expect(server.opRequests()).toEqual([['A'], ['A', 'B']]);
  });

  describe('14. connect() on a connected session', () => {
    it('serves an engine built on a provider that is already connected', async () => {
      const provider = newProvider();
      await provider.connect();
      const events = record(provider);
      const engine = newEngine(provider);

      await advance(0);
      expect(events).toEqual(['disconnected', 'connected', 'reconnected']);
      expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
      await write(engine, 'written');
      await advance(POLL_MS);
      expect(engine.getPendingOpsCount()).toBe(0);
    });

    it('announces the loss when its request fails, and the recovery at the next answer', async () => {
      const { provider, engine, events } = await boot();
      server.next(networkError);
      await expect(provider.connect()).rejects.toThrow('network down');
      expect(events).toEqual(['disconnected', 'error']);
      expect(engine.getConnectionState()).toBe(SyncState.DISCONNECTED);

      await advance(POLL_MS);
      expect(events).toEqual(['disconnected', 'error', 'connected', 'reconnected']);
      expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
    });

    it('makes a request of its own when called from a connected handler', async () => {
      const provider = newProvider();
      const events = record(provider);
      let forced = false;
      provider.on('connected', () => {
        if (forced) return;
        forced = true;
        provider.forceReconnect();
      });
      const engine = newEngine(provider);

      await advance(0);
      expect(server.requests).toHaveLength(2);
      expect(events.filter((e) => e === 'connected')).toHaveLength(2);
      expect(engine.getConnectionState()).toBe(SyncState.CONNECTED);
    });

    it('from a connected handler, the listeners behind it are not told of the connection it gave up', async () => {
      const provider = newProvider();
      let forced = false;
      provider.on('connected', () => {
        if (forced) return;
        forced = true;
        provider.forceReconnect();
      });
      const events = record(provider);

      await provider.connect();
      await advance(0);
      expect(events).toEqual(['disconnected', 'connected', 'reconnected']);
    });
  });

  describe('15. what goes into one request', () => {
    /** An engine's frame of one op whose value has `size` bytes. */
    const frameOf = (id: string, size: number) =>
      serialize({
        type: 'OP_BATCH',
        payload: { ops: [{ id, mapName: 'users', key: id, value: 'x'.repeat(size) }] },
      });
    const opTimes = () => server.requests.filter((r) => r.ops.length > 0).map((r) => r.at);

    async function connected() {
      const provider = newProvider();
      const acks: string[] = [];
      provider.on('message', (_nodeId: string, data: Uint8Array) => {
        const { type, payload } = deserialize<{ type: string; payload: { lastId: string } }>(data);
        if (type === 'OP_ACK') acks.push(payload.lastId);
      });
      await provider.connect();
      server.requests.length = 0;
      return { provider, acks };
    }

    it('(i) a queue of 2.4 MB goes in requests of one frame each, back to back, each with its own ack', async () => {
      const { provider, acks } = await connected();
      const all = Array.from({ length: 24 }, (_, n) => String(n + 1));
      for (const id of all) provider.send(frameOf(id, 100_000));
      await advance(POLL_MS);
      expect(server.opRequests()).toEqual(all.map((id) => [id]));
      expect(new Set(opTimes()).size).toBe(1);
      expect(acks).toEqual(all);
      expect(Math.max(...server.requests.map((r) => r.bytes))).toBeLessThan(server.bodyLimit);
      expect(server.maxInFlight).toBe(1);
    });

    it('(ii) small frames share a request', async () => {
      const { provider, acks } = await connected();
      for (const id of ['1', '2', '3']) provider.send(frameOf(id, 40_000));
      provider.send(frameOf('4', 40_000));
      await advance(POLL_MS);
      expect(server.opRequests()).toEqual([['1', '2', '3'], ['4']]);
      expect(acks).toEqual(['1', '2', '3', '4']);
    });

    it('(iii) a failed request holds the poll interval and is repeated with the same frames', async () => {
      const { provider, acks } = await connected();
      for (const id of ['1', '2', '3']) provider.send(frameOf(id, 100_000));
      server.next((r) => accepted(r), networkError);
      await advance(POLL_MS);
      expect(server.opRequests()).toEqual([['1'], ['2']]);
      await advance(POLL_MS - 1);
      expect(server.opRequests()).toHaveLength(2);
      await advance(1);
      expect(server.opRequests()).toEqual([['1'], ['2'], ['2'], ['3']]);
      expect(acks).toEqual(['1', '2', '3']);
    });

    it('(iv) an op of 1.9 MiB goes alone, and the queries queued beside it in the next request', async () => {
      const { provider, acks } = await connected();
      provider.send(
        serialize({ type: 'QUERY_SUB', payload: { requestId: 'q', mapName: 'users', query: {} } }),
      );
      provider.send(frameOf('1', 1.9 * 1024 * 1024));
      await advance(POLL_MS);
      expect(server.requests.map(({ ops, queries }) => [ops, queries])).toEqual([
        [['1'], 0],
        [[], 1],
      ]);
      expect(acks).toEqual(['1']);
    });

    it('(v) an op that gets no verdict makes no request before it is due', async () => {
      const { engine } = await boot();
      const noVerdict = () => response({ serverHlc: serverHlc() });
      server.next(...Array.from({ length: 12 }, () => noVerdict));
      await write(engine, 'k');
      await advance(9 * POLL_MS);
      expect(server.opRequests()).toEqual([['1']]);
      expect(server.requests).toHaveLength(9);
    });

    it('(vi) a write of another key made during a request waits for the poll', async () => {
      const { engine } = await boot();
      const answer = deferred<Response>();
      server.next(() => answer.promise);
      await write(engine, 'a');
      while (server.requests.length === 0) await advance(10);
      await write(engine, 'b');
      answer.resolve(accepted(server.requests[0]));
      await advance(POLL_MS / 2);
      expect(server.opRequests()).toEqual([['1']]);
      await advance(POLL_MS / 2);
      expect(server.opRequests()).toEqual([['1'], ['2']]);
      expect(engine.getPendingOpsCount()).toBe(0);
    });

    it('(vii) of two writes of one key the second goes at once after the ack of the first', async () => {
      const { engine } = await boot();
      await write(engine, 'k');
      await write(engine, 'k');
      await advance(POLL_MS);
      expect(server.opRequests()).toEqual([['1'], ['2']]);
      expect(new Set(opTimes()).size).toBe(1);
      expect(engine.getPendingOpsCount()).toBe(0);
    });

    it('(viii) an application that writes one key all the time makes two requests per interval', async () => {
      const { engine } = await boot();
      // Each request takes a while, so there is always a newer write behind it.
      server.next(
        ...Array.from({ length: 20 }, () => async (r: SentRequest) => {
          await new Promise((resolve) => setTimeout(resolve, 50));
          return accepted(r);
        }),
      );
      const writes = setInterval(() => void write(engine, 'k'), 20);
      while (server.requests.length === 0) await advance(10);
      await advance(5 * POLL_MS - 100);
      clearInterval(writes);
      expect(server.requests).toHaveLength(10);
      expect(opTimes()).toHaveLength(10);
    });

    it('(ix) a 413 for one op refuses it, once and after it went alone; what is behind it arrives, and the floors are kept', async () => {
      const { engine } = await boot();
      const rejections: Array<[string, string]> = [];
      engine.onWriteRejected(({ key, cause }) => rejections.push([key, cause]));
      await write(engine, 'first');
      await advance(POLL_MS);

      // A proxy before the server takes less than the server does.
      server.bodyLimit = 500_000;
      const timestamp = hlc.now();
      await engine.recordOperation('users', 'PUT', 'large', {
        record: { value: 'x'.repeat(1_000_000), timestamp },
        timestamp,
      });
      await write(engine, 'behind');
      server.requests.length = 0;
      await advance(POLL_MS);
      expect(server.opRequests()).toEqual([['2']]);
      expect(rejections).toEqual([]);
      await advance(POLL_MS);
      expect(server.opRequests()).toEqual([['2'], ['2']]);
      expect(rejections).toEqual([['large', 'value_too_large']]);

      await advance(POLL_MS);
      expect(server.opRequests()).toEqual([['2'], ['2'], ['3']]);
      const [first, alone, next] = server.requests;
      expect(first.floors).toBeDefined();
      expect(alone.floors).toBeUndefined();
      expect(next.floors).toMatchObject(first.floors as object);
      await advance(RESEND_MS * 2);
      expect(server.opRequests()).toHaveLength(3);
      expect(rejections).toHaveLength(1);
      expect(engine.getPendingOpsCount()).toBe(0);
    });

    it('(x) an op that fits without the sync maps beside it is not refused for them', async () => {
      const syncMaps = Array.from({ length: 1_500 }, (_, n) => `tenant-map-with-a-name-${n}`);
      const { engine } = await boot({ syncMaps });
      const rejections: string[] = [];
      engine.onWriteRejected(({ key }) => rejections.push(key));
      server.requests.length = 0;
      const timestamp = hlc.now();
      await engine.recordOperation('users', 'PUT', 'large', {
        record: { value: 'x'.repeat(1.93 * 1024 * 1024), timestamp },
        timestamp,
      });
      // Not even by a failure of another kind in between.
      await advance(POLL_MS);
      server.next(networkError);
      await advance(3 * POLL_MS);
      expect(server.opRequests()).toEqual([['1'], ['1'], ['1']]);
      expect(server.requests.map((r) => r.syncMaps.length > 0)).toEqual([true, false, false, true]);
      expect(server.requests[0].bytes).toBeGreaterThan(server.bodyLimit);
      expect(rejections).toEqual([]);
      expect(engine.getPendingOpsCount()).toBe(0);
    });
  });
});
