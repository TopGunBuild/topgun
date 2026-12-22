import { HLC, serialize, deserialize } from '@topgunbuild/core';
import { AutoConnectionProvider } from '../connection/AutoConnectionProvider';
import { SyncEngine, SyncEngineConfig } from '../SyncEngine';
import type { IStorageAdapter } from '../IStorageAdapter';

// Mock SingleServerProvider to control WebSocket connection success/failure
jest.mock('../connection/SingleServerProvider', () => {
  return {
    SingleServerProvider: jest.fn().mockImplementation(() => ({
      connect: jest.fn().mockRejectedValue(new Error('WebSocket connection failed')),
      forceReconnect: jest.fn(),
      setMaxReconnectAttempts: jest.fn(),
      close: jest.fn().mockResolvedValue(undefined),
      isConnected: jest.fn().mockReturnValue(false),
      getConnectedNodes: jest.fn().mockReturnValue([]),
      on: jest.fn(),
      off: jest.fn(),
      send: jest.fn(),
      getConnection: jest.fn(),
      getAnyConnection: jest.fn(),
    })),
  };
});

describe('AutoConnectionProvider', () => {
  let hlc: HLC;
  let mockFetch: jest.Mock;

  function createMockResponse(body: any = {}): Response {
    const responseBody = {
      serverHlc: { millis: Date.now(), counter: 1, nodeId: 'server-1' },
      ...body,
    };
    const bodyBytes = serialize(responseBody);
    return {
      ok: true,
      status: 200,
      statusText: 'OK',
      headers: new Headers({ 'content-type': 'application/x-msgpack' }),
      arrayBuffer: () =>
        Promise.resolve(
          bodyBytes.buffer.slice(bodyBytes.byteOffset, bodyBytes.byteOffset + bodyBytes.byteLength),
        ),
    } as unknown as Response;
  }

  beforeEach(() => {
    hlc = new HLC('client-node');
    mockFetch = jest.fn().mockResolvedValue(createMockResponse());
  });

  it('uses WebSocket when available', async () => {
    // require() accesses the Jest-mocked module to override the mock implementation in this test
    // eslint-disable-next-line @typescript-eslint/no-require-imports
    const { SingleServerProvider } = require('../connection/SingleServerProvider');

    // Override mock so connect() succeeds for this test
    SingleServerProvider.mockImplementationOnce(() => ({
      connect: jest.fn().mockResolvedValue(undefined),
      forceReconnect: jest.fn(),
      setMaxReconnectAttempts: jest.fn(),
      close: jest.fn().mockResolvedValue(undefined),
      isConnected: jest.fn().mockReturnValue(true),
      getConnectedNodes: jest.fn().mockReturnValue(['ws-node-1']),
      on: jest.fn(),
      off: jest.fn(),
      send: jest.fn(),
      getConnection: jest.fn(),
      getAnyConnection: jest.fn(),
    }));

    const provider = new AutoConnectionProvider({
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      authToken: 'token',
      fetchImpl: mockFetch,
    });

    await provider.connect();

    // Should be using WebSocket, not HTTP
    expect(provider.isUsingHttp()).toBe(false);
    expect(provider.isConnected()).toBe(true);
    expect(provider.getConnectedNodes()).toEqual(['ws-node-1']);
    // fetch should NOT have been called since WS succeeded
    expect(mockFetch).not.toHaveBeenCalled();

    await provider.close();
  });

  it('probes WS single-shot then promotes the live socket to resilient reconnect', async () => {
    // require() accesses the Jest-mocked module to inspect constructor args + the promotion call
    // eslint-disable-next-line @typescript-eslint/no-require-imports
    const { SingleServerProvider } = require('../connection/SingleServerProvider');

    const setMaxReconnectAttempts = jest.fn();
    SingleServerProvider.mockImplementationOnce((cfg: any) => {
      // Record the config the probe was constructed with for assertions below.
      (SingleServerProvider as any)._lastCfg = cfg;
      return {
        connect: jest.fn().mockResolvedValue(undefined),
        forceReconnect: jest.fn(),
        setMaxReconnectAttempts,
        close: jest.fn().mockResolvedValue(undefined),
        isConnected: jest.fn().mockReturnValue(true),
        getConnectedNodes: jest.fn().mockReturnValue(['ws-node-1']),
        on: jest.fn(),
        off: jest.fn(),
        send: jest.fn(),
        getConnection: jest.fn(),
        getAnyConnection: jest.fn(),
      };
    });

    const provider = new AutoConnectionProvider({
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      authToken: 'token',
      fetchImpl: mockFetch,
    });

    await provider.connect();

    // Probe is constructed single-shot (no background reconnect loop during negotiation).
    expect((SingleServerProvider as any)._lastCfg.maxReconnectAttempts).toBe(0);
    // On success the live socket is promoted to indefinite reconnect (the F2 fix:
    // the old code left the WS sub-provider at maxReconnectAttempts: 1).
    expect(setMaxReconnectAttempts).toHaveBeenCalledWith(Infinity);
    expect(provider.isUsingHttp()).toBe(false);

    await provider.close();
  });

  it('promotes WS to a caller-configured finite cap when maxReconnectAttempts is set', async () => {
    // eslint-disable-next-line @typescript-eslint/no-require-imports
    const { SingleServerProvider } = require('../connection/SingleServerProvider');
    const setMaxReconnectAttempts = jest.fn();
    SingleServerProvider.mockImplementationOnce(() => ({
      connect: jest.fn().mockResolvedValue(undefined),
      forceReconnect: jest.fn(),
      setMaxReconnectAttempts,
      close: jest.fn().mockResolvedValue(undefined),
      isConnected: jest.fn().mockReturnValue(true),
      getConnectedNodes: jest.fn().mockReturnValue(['ws-node-1']),
      on: jest.fn(),
      off: jest.fn(),
      send: jest.fn(),
      getConnection: jest.fn(),
      getAnyConnection: jest.fn(),
    }));

    const provider = new AutoConnectionProvider({
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      authToken: 'token',
      maxReconnectAttempts: 25,
      fetchImpl: mockFetch,
    });

    await provider.connect();
    expect(setMaxReconnectAttempts).toHaveBeenCalledWith(25);

    await provider.close();
  });

  it('falls back to HTTP after maxWsAttempts failures', async () => {
    const provider = new AutoConnectionProvider({
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      maxWsAttempts: 2,
      authToken: 'token',
      fetchImpl: mockFetch,
    });

    await provider.connect();

    // Should have fallen back to HTTP mode
    expect(provider.isUsingHttp()).toBe(true);
    expect(provider.isConnected()).toBe(true);
    expect(mockFetch).toHaveBeenCalled();

    await provider.close();
  });

  it("transport is undefined before connect and is the active provider's afterwards", async () => {
    // eslint-disable-next-line @typescript-eslint/no-require-imports
    const { SingleServerProvider } = require('../connection/SingleServerProvider');
    SingleServerProvider.mockImplementationOnce(() => ({
      transport: 'websocket',
      connect: jest.fn().mockResolvedValue(undefined),
      forceReconnect: jest.fn(),
      setMaxReconnectAttempts: jest.fn(),
      close: jest.fn().mockResolvedValue(undefined),
      isConnected: jest.fn().mockReturnValue(true),
      getConnectedNodes: jest.fn().mockReturnValue(['ws-node-1']),
      on: jest.fn(),
      off: jest.fn(),
      send: jest.fn(),
      getConnection: jest.fn(),
      getAnyConnection: jest.fn(),
    }));

    const options = {
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      maxWsAttempts: 1,
      authToken: 'token',
      fetchImpl: mockFetch,
    };
    // Read through a cast so the value is whatever the object answers at this
    // moment: the transport is chosen while connecting, so a consumer that read
    // it at construction would see "none declared" for the whole session.
    const transportOf = (provider: AutoConnectionProvider) =>
      (provider as { transport?: string }).transport;

    // One test, not three: the before-connect expectation alone holds on a
    // provider that declares nothing at all, and would pass for the wrong reason.
    const overWebSocket = new AutoConnectionProvider(options);
    expect(transportOf(overWebSocket)).toBeUndefined();

    await overWebSocket.connect();
    expect(transportOf(overWebSocket)).toBe('websocket');
    await overWebSocket.close();

    // The WebSocket probe fails (the default mock of this file), so the
    // provider settles on HTTP.
    const overHttp = new AutoConnectionProvider(options);
    await overHttp.connect();
    expect(transportOf(overHttp)).toBe('http');
    await overHttp.close();
  });

  it('httpOnly mode skips WebSocket entirely', async () => {
    const provider = new AutoConnectionProvider({
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      httpOnly: true,
      authToken: 'token',
      fetchImpl: mockFetch,
    });

    await provider.connect();

    // In httpOnly mode, no WS attempts should be made
    expect(provider.isUsingHttp()).toBe(true);
    expect(provider.isConnected()).toBe(true);

    await provider.close();
  });

  it('emits events from underlying provider', async () => {
    const connectedHandler = jest.fn();

    const provider = new AutoConnectionProvider({
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      httpOnly: true,
      authToken: 'token',
      fetchImpl: mockFetch,
    });

    provider.on('connected', connectedHandler);
    await provider.connect();

    expect(connectedHandler).toHaveBeenCalled();

    await provider.close();
  });

  it('close() closes the active underlying provider', async () => {
    const provider = new AutoConnectionProvider({
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      httpOnly: true,
      authToken: 'token',
      fetchImpl: mockFetch,
    });

    await provider.connect();
    expect(provider.isConnected()).toBe(true);

    await provider.close();
    expect(provider.isConnected()).toBe(false);
  });

  it('getConnectedNodes() delegates to underlying provider', async () => {
    const provider = new AutoConnectionProvider({
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      httpOnly: true,
      authToken: 'token',
      fetchImpl: mockFetch,
    });

    expect(provider.getConnectedNodes()).toEqual([]);

    await provider.connect();
    expect(provider.getConnectedNodes()).toEqual(['http']);

    await provider.close();
  });

  it('send() delegates to underlying provider', async () => {
    const provider = new AutoConnectionProvider({
      url: 'http://localhost:8080',
      clientId: 'c1',
      hlc,
      httpOnly: true,
      authToken: 'token',
      fetchImpl: mockFetch,
    });

    await provider.connect();

    // Should not throw when sending via HTTP mode
    expect(() => {
      provider.send(serialize({ type: 'CLIENT_OP', payload: { mapName: 'test', key: 'k1' } }));
    }).not.toThrow();

    await provider.close();
  });

  describe('one HTTP provider per session', () => {
    const POLL_MS = 1_000;

    beforeEach(() => jest.useFakeTimers());
    afterEach(() => jest.useRealTimers());

    const newProvider = (overrides: Record<string, unknown> = {}) =>
      new AutoConnectionProvider({
        url: 'http://localhost:8080',
        clientId: 'c1',
        hlc,
        httpOnly: true,
        authToken: 'token',
        httpPollIntervalMs: POLL_MS,
        fetchImpl: mockFetch,
        ...overrides,
      });

    /** Answers every request as a server that accepts its ops; returns the ids received. */
    function acceptOps(): string[] {
      const sent: string[] = [];
      mockFetch.mockImplementation(async (_url: string, init: { body: ArrayBuffer }) => {
        const ops = deserialize<any>(new Uint8Array(init.body)).operations ?? [];
        sent.push(...ops.map((op: { id: string }) => op.id));
        return createMockResponse(
          ops.length > 0 ? { ack: { lastId: ops[ops.length - 1].id } } : {},
        );
      });
      return sent;
    }

    const newEngine = (provider: AutoConnectionProvider) =>
      new SyncEngine({
        nodeId: 'test-node',
        connectionProvider: provider as unknown as SyncEngineConfig['connectionProvider'],
        storageAdapter: {
          initialize: async () => undefined,
          getMeta: async (key: string) => (key === '__sys__:ormapBackfillDone' ? true : undefined),
          setMeta: async () => {},
          appendOpLog: async () => 1,
          getPendingOps: async () => [],
          markOpsSynced: async () => {},
          getAllKeys: async () => [],
          getAllMetaKeys: async () => [],
        } as unknown as IStorageAdapter,
        heartbeat: { enabled: false },
      });

    const write = (engine: SyncEngine) => {
      const timestamp = hlc.now();
      return engine.recordOperation('users', 'PUT', 'k', {
        record: { value: 1, timestamp },
        timestamp,
      });
    };

    /** The next WebSocket probe stays pending until the test settles it. */
    function pendingProbe() {
      // eslint-disable-next-line @typescript-eslint/no-require-imports
      const { SingleServerProvider } = require('../connection/SingleServerProvider');
      const probe = {
        open: () => {},
        fail: () => {},
        close: jest.fn().mockResolvedValue(undefined),
      };
      SingleServerProvider.mockImplementationOnce(() => ({
        transport: 'websocket',
        connect: () =>
          new Promise<void>((resolve, reject) => {
            probe.open = resolve;
            probe.fail = () => reject(new Error('no WebSocket'));
          }),
        setMaxReconnectAttempts: jest.fn(),
        close: probe.close,
        isConnected: () => true,
        on: jest.fn(),
        off: jest.fn(),
      }));
      return probe;
    }

    it('a connect() after a failed one goes on with the same poller', async () => {
      const provider = newProvider();
      const connected = jest.fn();
      provider.on('connected', connected);
      mockFetch.mockRejectedValueOnce(new Error('down')).mockRejectedValueOnce(new Error('down'));

      await expect(provider.connect()).rejects.toThrow('down');
      await expect(provider.connect()).rejects.toThrow('down');
      expect(mockFetch).toHaveBeenCalledTimes(2);
      await jest.advanceTimersByTimeAsync(5 * POLL_MS);

      expect(mockFetch).toHaveBeenCalledTimes(2 + 5);
      expect(connected).toHaveBeenCalledTimes(1);

      await provider.close();
      await jest.advanceTimersByTimeAsync(5 * POLL_MS);
      expect(mockFetch).toHaveBeenCalledTimes(2 + 5);
    });

    it('resetConnection() leaves the new connection in place, and a write goes out on it', async () => {
      const sent = acceptOps();
      const provider = newProvider();
      const engine = newEngine(provider);
      try {
        await jest.advanceTimersByTimeAsync(600);
        engine.resetConnection();
        await jest.advanceTimersByTimeAsync(600);
        await write(engine);
        await jest.advanceTimersByTimeAsync(2 * POLL_MS);

        expect(sent).toEqual(['1']);
        expect(engine.getPendingOpsCount()).toBe(0);
      } finally {
        engine.close();
      }
    });

    it('close() while WebSocket is probed ends the attempt, whatever the probe gives', async () => {
      // eslint-disable-next-line @typescript-eslint/no-require-imports
      const { SingleServerProvider } = require('../connection/SingleServerProvider');
      for (const opens of [true, false]) {
        let settleProbe!: () => void;
        const closeProbe = jest.fn().mockResolvedValue(undefined);
        SingleServerProvider.mockImplementationOnce(() => ({
          connect: () =>
            new Promise<void>((resolve, reject) => {
              settleProbe = () => (opens ? resolve() : reject(new Error('no WebSocket')));
            }),
          setMaxReconnectAttempts: jest.fn(),
          close: closeProbe,
          isConnected: () => true,
          on: jest.fn(),
          off: jest.fn(),
        }));
        const provider = newProvider({ httpOnly: false, maxWsAttempts: 1 });
        const connecting = provider.connect().then(
          () => 'resolved',
          () => 'rejected',
        );
        await provider.close();
        settleProbe();

        expect(await connecting).toBe('rejected');
        expect(closeProbe).toHaveBeenCalled();
        expect(provider.isConnected()).toBe(false);
        expect(provider.isUsingHttp()).toBe(false);
        await jest.advanceTimersByTimeAsync(5 * POLL_MS);
        expect(mockFetch).not.toHaveBeenCalled();
      }
    });

    it('a connect() after such a close() is independent of the old attempt', async () => {
      // eslint-disable-next-line @typescript-eslint/no-require-imports
      const { SingleServerProvider } = require('../connection/SingleServerProvider');
      let failOldProbe!: () => void;
      SingleServerProvider.mockImplementationOnce(() => ({
        connect: () =>
          new Promise<void>((_resolve, reject) => {
            failOldProbe = () => reject(new Error('no WebSocket'));
          }),
        close: jest.fn().mockResolvedValue(undefined),
      }));
      const provider = newProvider({ httpOnly: false, maxWsAttempts: 1 });
      const old = provider.connect().then(
        () => 'resolved',
        () => 'rejected',
      );
      await provider.close();

      await provider.connect();
      expect(provider.isConnected()).toBe(true);
      const requests = mockFetch.mock.calls.length;
      failOldProbe();
      expect(await old).toBe('rejected');
      expect(provider.isConnected()).toBe(true);
      expect(mockFetch).toHaveBeenCalledTimes(requests);
      await provider.close();
    });

    it("the old attempt's end does not disconnect an engine that has connected since", async () => {
      const sent = acceptOps();
      const oldProbe = pendingProbe();
      const provider = newProvider({ httpOnly: false, maxWsAttempts: 1 });
      const engine = newEngine(provider);
      try {
        await jest.advanceTimersByTimeAsync(0);
        engine.resetConnection();
        await jest.advanceTimersByTimeAsync(600);
        expect(engine.getConnectionState()).toBe('CONNECTED');

        oldProbe.fail();
        await jest.advanceTimersByTimeAsync(0);
        expect(engine.getConnectionState()).toBe('CONNECTED');
        await write(engine);
        await jest.advanceTimersByTimeAsync(2 * POLL_MS);
        expect(sent).toEqual(['1']);
        expect(engine.getPendingOpsCount()).toBe(0);
      } finally {
        engine.close();
      }
    });

    it('of two overlapping connect() calls the first to install a provider wins (HTTP)', async () => {
      const late = pendingProbe();
      const provider = newProvider({ httpOnly: false, maxWsAttempts: 1 });
      const first = provider.connect();
      await provider.connect();
      expect(provider.transport).toBe('http');

      late.open();
      await first;
      expect(late.close).toHaveBeenCalled();
      expect(provider.transport).toBe('http');

      await provider.close();
      const requests = mockFetch.mock.calls.length;
      await jest.advanceTimersByTimeAsync(5 * POLL_MS);
      expect(mockFetch).toHaveBeenCalledTimes(requests);
    });

    it('of two overlapping connect() calls the first to install a provider wins (WebSocket)', async () => {
      const winner = pendingProbe();
      const late = pendingProbe();
      const provider = newProvider({ httpOnly: false, maxWsAttempts: 1 });
      const first = provider.connect();
      const second = provider.connect();
      winner.open();
      await first;
      const settled = second.catch(() => {});
      late.fail();
      await jest.advanceTimersByTimeAsync(0);
      winner.open();
      await settled;

      expect(provider.transport).toBe('websocket');
      expect(mockFetch).not.toHaveBeenCalled();
      await provider.close();
      expect(winner.close).toHaveBeenCalled();
    });
  });
});
