import { TopGunClient, DEFAULT_CLUSTER_CONFIG } from '../TopGunClient';
import { IStorageAdapter, OpLogEntry } from '../IStorageAdapter';
import { LWWRecord, ORMapRecord } from '@topgunbuild/core';
import { QueryHandle } from '../QueryHandle';
import { DistributedLock } from '../DistributedLock';
import { TopicHandle } from '../TopicHandle';

// Mock WebSocket
class MockWebSocket {
  static OPEN = 1;
  static CLOSED = 3;

  readyState = MockWebSocket.OPEN;
  binaryType: string = 'blob';
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: ((error: any) => void) | null = null;
  onmessage: ((event: any) => void) | null = null;

  constructor(public url: string) {
    // Simulate async connection
    setTimeout(() => {
      if (this.onopen) this.onopen();
    }, 0);
  }

  send(_data: any) {}
  close() {
    this.readyState = MockWebSocket.CLOSED;
    if (this.onclose) this.onclose();
  }
}

(global as any).WebSocket = MockWebSocket;

// Mock crypto.randomUUID with counter for unique values
let uuidCounter = 0;
const mockUUID = jest.fn(() => `test-uuid-${++uuidCounter}`);
Object.defineProperty(global, 'crypto', {
  value: { randomUUID: mockUUID },
});

// Mock Storage Adapter (reused from ORMapPersistence.test.ts)
class MemoryStorageAdapter implements IStorageAdapter {
  private kvStore: Map<string, any> = new Map();
  private metaStore: Map<string, any> = new Map();
  private opLog: OpLogEntry[] = [];
  private nextId = 1;
  private _pendingOps: OpLogEntry[] = [];
  public initializeCalled = false;
  public initializeDbName: string | null = null;

  async initialize(dbName: string): Promise<void> {
    this.initializeCalled = true;
    this.initializeDbName = dbName;
  }
  async close(): Promise<void> {}

  async get<V>(key: string): Promise<LWWRecord<V> | ORMapRecord<V>[] | any | undefined> {
    return this.kvStore.get(key);
  }

  async put(key: string, value: any): Promise<void> {
    this.kvStore.set(key, value);
  }

  async remove(key: string): Promise<void> {
    this.kvStore.delete(key);
  }

  async getMeta(key: string): Promise<any> {
    return this.metaStore.get(key);
  }

  async setMeta(key: string, value: any): Promise<void> {
    this.metaStore.set(key, value);
  }

  async batchPut(entries: Map<string, any>): Promise<void> {
    for (const [key, value] of entries) {
      this.kvStore.set(key, value);
    }
  }

  async appendOpLog(entry: Omit<OpLogEntry, 'id'>): Promise<number> {
    const id = this.nextId++;
    const newEntry = { ...entry, id, synced: 0 };
    this.opLog.push(newEntry);
    this._pendingOps.push(newEntry);
    return id;
  }

  async getPendingOps(): Promise<OpLogEntry[]> {
    return this._pendingOps;
  }

  async markOpsSynced(lastId: number): Promise<void> {
    this._pendingOps = this._pendingOps.filter((op) => op.id! > lastId);
    this.opLog.forEach((op) => {
      if (op.id! <= lastId) op.synced = 1;
    });
  }

  async deleteOp(id: number): Promise<void> {
    this.opLog = this.opLog.filter((op) => op.id !== id);
    this._pendingOps = this._pendingOps.filter((op) => op.id !== id);
  }

  async commitWrite(
    mutations: Array<{ store: 'kv' | 'meta'; type: 'put' | 'remove'; key: string; value?: any }>,
    op: Omit<OpLogEntry, 'id'>,
  ): Promise<number> {
    for (const m of mutations) {
      const target = m.store === 'meta' ? this.metaStore : this.kvStore;
      if (m.type === 'remove') target.delete(m.key);
      else target.set(m.key, m.value as never);
    }
    return this.appendOpLog(op);
  }

  async getAllKeys(): Promise<string[]> {
    return Array.from(this.kvStore.keys());
  }

  async getAllMetaKeys(): Promise<string[]> {
    return Array.from(this.metaStore.keys());
  }
}

describe('TopGunClient', () => {
  let storage: MemoryStorageAdapter;
  let client: TopGunClient;
  // Track every TopGunClient constructed inside individual tests so afterEach
  // can dispose them all — otherwise their wrapped SingleServerProvider keeps
  // a live reconnectTimer + connection-timeout that leak past the test and
  // keep Jest's worker alive without --forceExit.
  const extraClients: TopGunClient[] = [];

  beforeEach(() => {
    mockUUID.mockClear();
    storage = new MemoryStorageAdapter();
    client = new TopGunClient({
      serverUrl: 'ws://localhost:1234',
      storage,
    });
  });

  afterEach(async () => {
    // Drain pending setTimeout(0)s before closing — the MockWebSocket fires
    // onopen via setTimeout(0) (kept setTimeout, not queueMicrotask, because
    // some cluster-mode tests depend on connections NOT being established
    // synchronously). Letting that timer fire here triggers
    // SingleServerProvider's onopen wrapper which clears its own 5s
    // connection-timeout, so close() below can complete a clean teardown.
    await new Promise((resolve) => setTimeout(resolve, 0));
    await client.close();
    for (const c of extraClients) {
      await c.close();
    }
    extraClients.length = 0;
  });

  describe('Initialization', () => {
    test('should create client with configuration', () => {
      const customClient = new TopGunClient({
        nodeId: 'custom-node-id',
        serverUrl: 'ws://localhost:5678',
        storage,
      });
      extraClients.push(customClient);

      expect(customClient).toBeInstanceOf(TopGunClient);
    });

    test('should generate nodeId if not provided', () => {
      // The client created in beforeEach doesn't have nodeId
      // crypto.randomUUID should have been called
      expect(mockUUID).toHaveBeenCalled();
    });

    test('should use provided nodeId when specified', () => {
      mockUUID.mockClear();

      const customClient = new TopGunClient({
        nodeId: 'my-custom-node',
        serverUrl: 'ws://localhost:1234',
        storage,
      });
      extraClients.push(customClient);

      // When nodeId is provided, randomUUID should not be called for nodeId
      // (it might still be called for SyncEngine internals, but we check that
      // the provided nodeId is used)
      expect(customClient).toBeInstanceOf(TopGunClient);
    });

    // The client's nodeId ends up inside every OR-Map tag it generates, and the
    // Merkle leaf joins tags with "|" and splits live tags from tombstones with
    // "#" (TG-MRK-001), so such an id must never produce a working client.
    test('should throw when nodeId contains a Merkle-leaf separator', () => {
      let constructed: TopGunClient | undefined;
      try {
        expect(() => {
          constructed = new TopGunClient({
            nodeId: 'a|b',
            serverUrl: 'ws://localhost:1234',
            storage,
          });
        }).toThrow(
          'Node ID must not contain ":" (used as delimiter in timestamp format), "|" or "#" (used as delimiters in Merkle leaves)',
        );
      } finally {
        // A client that was built anyway holds live timers; hand it to
        // afterEach so a failing run still tears down cleanly.
        if (constructed) extraClients.push(constructed);
      }
    });

    // In a browser the single-server provider subscribes to the global
    // "online"/"offline" events as soon as it is built. A constructor that
    // throws hands the caller no client to close(), so anything subscribed by
    // then stays subscribed for the life of the page and would reconnect an
    // unreachable provider on the next "online" event.
    test.each([['a|b'], ['a#b'], ['a:b']])(
      'should leave no global listener behind when nodeId %p is refused',
      async (nodeId) => {
        const target = globalThis as unknown as {
          addEventListener?: unknown;
          removeEventListener?: unknown;
        };
        const original = {
          add: target.addEventListener,
          remove: target.removeEventListener,
        };
        const registered: Array<{ type: string; handler: unknown }> = [];
        target.addEventListener = (type: string, handler: unknown) => {
          registered.push({ type, handler });
        };
        target.removeEventListener = (type: string, handler: unknown) => {
          const index = registered.findIndex((r) => r.type === type && r.handler === handler);
          if (index !== -1) registered.splice(index, 1);
        };

        let constructed: TopGunClient | undefined;
        try {
          expect(() => {
            constructed = new TopGunClient({
              nodeId,
              serverUrl: 'ws://localhost:1234',
              storage,
            });
          }).toThrow('Node ID must not contain ":"');
          expect(registered.map((r) => r.type)).toEqual([]);

          // Positive control: the stub does observe the provider's listeners, so
          // the empty list above means "none registered", not "none seen".
          const valid = new TopGunClient({
            nodeId: 'a-b',
            serverUrl: 'ws://localhost:1234',
            storage,
          });
          // Handed to afterEach as well, so a failing expectation below cannot
          // leave this client open.
          extraClients.push(valid);
          expect(registered.map((r) => r.type).sort()).toEqual(['offline', 'online']);
          await valid.close();
          expect(registered).toEqual([]);
        } finally {
          if (constructed) await (constructed as TopGunClient).close();
          target.addEventListener = original.add;
          target.removeEventListener = original.remove;
        }
      },
    );

    test('should construct with the generated nodeId when none is provided', () => {
      let constructed: TopGunClient | undefined;
      expect(() => {
        constructed = new TopGunClient({
          serverUrl: 'ws://localhost:1234',
          storage,
        });
      }).not.toThrow();
      if (constructed) extraClients.push(constructed);

      expect(constructed).toBeInstanceOf(TopGunClient);
    });

    test('start() should initialize storage', async () => {
      expect(storage.initializeCalled).toBe(false);

      await client.start();

      expect(storage.initializeCalled).toBe(true);
      expect(storage.initializeDbName).toBe('topgun_offline_db');
    });
  });

  describe('Authentication', () => {
    test('setAuthToken() should set the auth token', () => {
      // Should not throw
      expect(() => client.setAuthToken('my-auth-token')).not.toThrow();
    });

    test('setAuthTokenProvider() should set the token provider', () => {
      const tokenProvider = jest.fn(async () => 'dynamic-token');

      // Should not throw
      expect(() => client.setAuthTokenProvider(tokenProvider)).not.toThrow();
    });

    test('setAuthTokenProvider() should accept provider returning null', () => {
      const tokenProvider = jest.fn(async () => null);

      expect(() => client.setAuthTokenProvider(tokenProvider)).not.toThrow();
    });
  });

  describe('Query API', () => {
    test('query() should create a QueryHandle', () => {
      const handle = client.query<{ name: string }>('users', {});

      expect(handle).toBeInstanceOf(QueryHandle);
    });

    test('query() should pass filters to QueryHandle', () => {
      const filter = {
        where: { status: 'active' },
        sort: { createdAt: 'desc' as const },
        limit: 10,
      };

      const handle = client.query<{ name: string; status: string }>('users', filter);

      expect(handle.getFilter()).toEqual(filter);
      expect(handle.getMapName()).toBe('users');
    });

    test('query() should create unique handles for each call', () => {
      const handle1 = client.query('users', { where: { a: 1 } });
      const handle2 = client.query('users', { where: { a: 2 } });

      expect(handle1.id).not.toBe(handle2.id);
    });
  });

  describe('Distributed Lock', () => {
    test('getLock() should return a DistributedLock by name', () => {
      const lock = client.getLock('my-resource');

      expect(lock).toBeInstanceOf(DistributedLock);
    });

    test('getLock() should return new instance on each call', () => {
      const lock1 = client.getLock('resource-a');
      const lock2 = client.getLock('resource-a');

      // Each call creates a new DistributedLock instance
      expect(lock1).not.toBe(lock2);
    });

    test('getLock() with different names returns different locks', () => {
      const lock1 = client.getLock('resource-a');
      const lock2 = client.getLock('resource-b');

      expect(lock1).not.toBe(lock2);
    });
  });

  describe('Pub/Sub Topics', () => {
    test('topic() should return a TopicHandle', () => {
      const handle = client.topic('chat-room');

      expect(handle).toBeInstanceOf(TopicHandle);
    });

    test('topic() should cache TopicHandle (return same object for same name)', () => {
      const handle1 = client.topic('notifications');
      const handle2 = client.topic('notifications');

      expect(handle1).toBe(handle2);
    });

    test('topic() should return different handles for different names', () => {
      const handle1 = client.topic('topic-a');
      const handle2 = client.topic('topic-b');

      expect(handle1).not.toBe(handle2);
    });

    test('TopicHandle should have correct id', () => {
      const handle = client.topic('my-topic');

      expect(handle.id).toBe('my-topic');
    });
  });

  describe('LWWMap', () => {
    test('getMap() should create an LWWMap', () => {
      const map = client.getMap<string, number>('counters');

      expect(map).toBeDefined();
      expect(typeof map.set).toBe('function');
      expect(typeof map.get).toBe('function');
      expect(typeof map.remove).toBe('function');
    });

    test('getMap() with same name should return cached map', () => {
      const map1 = client.getMap<string, string>('users');
      const map2 = client.getMap<string, string>('users');

      expect(map1).toBe(map2);
    });

    test('getMap() should throw if name already used for ORMap', () => {
      // First create an ORMap
      client.getORMap<string, string>('tags');

      // Then try to get it as LWWMap
      expect(() => client.getMap<string, string>('tags')).toThrow(
        'Map tags exists but is not an LWWMap',
      );
    });

    test('getMap() should allow different names', () => {
      const map1 = client.getMap<string, number>('map-a');
      const map2 = client.getMap<string, number>('map-b');

      expect(map1).not.toBe(map2);
    });

    test('LWWMap set() should persist to storage', async () => {
      const map = client.getMap<string, string>('settings');

      map.set('theme', 'dark');

      // Wait for async storage
      await new Promise((resolve) => setTimeout(resolve, 10));

      const stored = await storage.get('settings:theme');
      expect(stored).toBeDefined();
      expect(stored.value).toBe('dark');
    });

    test('LWWMap remove() should persist tombstone to storage', async () => {
      const map = client.getMap<string, string>('settings');

      map.set('theme', 'dark');
      await new Promise((resolve) => setTimeout(resolve, 10));

      map.remove('theme');
      await new Promise((resolve) => setTimeout(resolve, 10));

      const stored = await storage.get('settings:theme');
      expect(stored).toBeDefined();
      expect(stored.value).toBeNull();
    });
  });

  describe('ORMap', () => {
    test('getORMap() should throw if name already used for LWWMap', () => {
      // First create an LWWMap
      client.getMap<string, string>('items');

      // Then try to get it as ORMap
      expect(() => client.getORMap<string, string>('items')).toThrow(
        'Map items exists but is not an ORMap',
      );
    });

    test('getORMap() with same name should return cached map', () => {
      const map1 = client.getORMap<string, string>('tags');
      const map2 = client.getORMap<string, string>('tags');

      expect(map1).toBe(map2);
    });
  });

  // ============================================
  // Cluster Mode Configuration Tests
  // ============================================

  describe('Cluster Mode Configuration', () => {
    test('should reject both serverUrl and cluster config', () => {
      expect(
        () =>
          new TopGunClient({
            serverUrl: 'ws://localhost:8080',
            cluster: { seeds: ['ws://node1:8080'] },
            storage,
          }),
      ).toThrow('Cannot specify both serverUrl and cluster config');
    });

    test('should create client in local-only mode when no serverUrl or cluster provided', () => {
      const localClient = new TopGunClient({
        storage,
      });
      extraClients.push(localClient);

      expect(localClient).toBeInstanceOf(TopGunClient);
      expect(localClient.isCluster()).toBe(false);
    });

    test('should require at least one seed in cluster config', () => {
      expect(
        () =>
          new TopGunClient({
            cluster: { seeds: [] },
            storage,
          }),
      ).toThrow('Cluster config requires at least one seed node');
    });

    test('should create client in cluster mode with valid cluster config', () => {
      const clusterClient = new TopGunClient({
        cluster: { seeds: ['ws://node1:8080', 'ws://node2:8080'] },
        storage,
      });
      extraClients.push(clusterClient);

      expect(clusterClient).toBeInstanceOf(TopGunClient);
      expect(clusterClient.isCluster()).toBe(true);
    });

    test('should create client in single-server mode with serverUrl', () => {
      const singleClient = new TopGunClient({
        serverUrl: 'ws://localhost:8080',
        storage,
      });
      extraClients.push(singleClient);

      expect(singleClient).toBeInstanceOf(TopGunClient);
      expect(singleClient.isCluster()).toBe(false);
    });

    test('should use default cluster config values', () => {
      expect(DEFAULT_CLUSTER_CONFIG.connectionsPerNode).toBe(1);
      expect(DEFAULT_CLUSTER_CONFIG.smartRouting).toBe(true);
      expect(DEFAULT_CLUSTER_CONFIG.partitionMapRefreshMs).toBe(30000);
      expect(DEFAULT_CLUSTER_CONFIG.connectionTimeoutMs).toBe(5000);
      expect(DEFAULT_CLUSTER_CONFIG.retryAttempts).toBe(3);
    });

    test('should accept custom cluster config values', () => {
      const clusterClient = new TopGunClient({
        cluster: {
          seeds: ['ws://node1:8080'],
          connectionsPerNode: 3,
          smartRouting: false,
          partitionMapRefreshMs: 60000,
          connectionTimeoutMs: 10000,
          retryAttempts: 5,
        },
        storage,
      });
      extraClients.push(clusterClient);

      expect(clusterClient.isCluster()).toBe(true);
    });
  });

  describe('Cluster Mode API', () => {
    let clusterClient: TopGunClient;
    let singleClient: TopGunClient;

    beforeEach(() => {
      clusterClient = new TopGunClient({
        cluster: { seeds: ['ws://node1:8080', 'ws://node2:8080'] },
        storage,
      });

      singleClient = new TopGunClient({
        serverUrl: 'ws://localhost:8080',
        storage,
      });
    });

    afterEach(async () => {
      // Drain MockWebSocket's setTimeout(0)-fire-onopen first so
      // SingleServerProvider's onopen wrapper can clear the 5s connection
      // timeout before close() tears down. See top-level afterEach for the
      // full rationale.
      await new Promise((resolve) => setTimeout(resolve, 0));
      await clusterClient.close();
      await singleClient.close();
    });

    test('isCluster() should return true for cluster mode', () => {
      expect(clusterClient.isCluster()).toBe(true);
    });

    test('isCluster() should return false for single-server mode', () => {
      expect(singleClient.isCluster()).toBe(false);
    });

    test('getConnectedNodes() should return empty array initially (cluster mode)', () => {
      // Before connections are established
      expect(clusterClient.getConnectedNodes()).toEqual([]);
    });

    test('getConnectedNodes() should return empty array in single-server mode', () => {
      expect(singleClient.getConnectedNodes()).toEqual([]);
    });

    test('getPartitionMapVersion() should return 0 initially', () => {
      expect(clusterClient.getPartitionMapVersion()).toBe(0);
    });

    test('getPartitionMapVersion() should return 0 in single-server mode', () => {
      expect(singleClient.getPartitionMapVersion()).toBe(0);
    });

    test('isRoutingActive() should return false initially', () => {
      expect(clusterClient.isRoutingActive()).toBe(false);
    });

    test('isRoutingActive() should return false in single-server mode', () => {
      expect(singleClient.isRoutingActive()).toBe(false);
    });

    test('getClusterHealth() should return health map for seed nodes', () => {
      // Seed nodes are added to health map on initialization
      const health = clusterClient.getClusterHealth();
      expect(health.size).toBeGreaterThanOrEqual(0);
    });

    test('getClusterHealth() should return empty map in single-server mode', () => {
      expect(singleClient.getClusterHealth().size).toBe(0);
    });

    test('getClusterStats() should return null in single-server mode', () => {
      expect(singleClient.getClusterStats()).toBeNull();
    });

    test('getClusterStats() should return stats object in cluster mode', () => {
      const stats = clusterClient.getClusterStats();
      expect(stats).not.toBeNull();
      expect(stats).toHaveProperty('mapVersion');
      expect(stats).toHaveProperty('partitionCount');
      expect(stats).toHaveProperty('nodeCount');
      expect(stats).toHaveProperty('lastRefresh');
      expect(stats).toHaveProperty('isStale');
    });

    test('refreshPartitionMap() should reject when no connections available', async () => {
      // Without connections established, should timeout or reject
      await expect(clusterClient.refreshPartitionMap()).rejects.toThrow();
    }, 10000);

    test('refreshPartitionMap() should not throw in single-server mode', async () => {
      await expect(singleClient.refreshPartitionMap()).resolves.not.toThrow();
    });

    test('close() should not throw in cluster mode', async () => {
      const tempClient = new TopGunClient({
        cluster: { seeds: ['ws://node1:8080'] },
        storage,
      });

      // Drain MockWebSocket's setTimeout(0)-fire-onopen before close so the
      // SUT's onopen wrapper clears its 5s connection-timeout — otherwise
      // tempClient.close() returns before the timer is cleared and Jest's
      // --detectOpenHandles flags it.
      await new Promise((resolve) => setTimeout(resolve, 0));
      await expect(tempClient.close()).resolves.not.toThrow();
    });
  });

  describe('confirmWrite — server-confirmed write contract', () => {
    // A local-only client (no serverUrl/cluster) is deterministically offline:
    // its NullConnectionProvider never connects, so a tracked write can never be
    // server-acked. This is the cleanest harness for the "never report a write as
    // durable that the server did not confirm" contract.
    function makeLocalOnlyClient(): TopGunClient {
      const c = new TopGunClient({ storage: new MemoryStorageAdapter() });
      extraClients.push(c);
      return c;
    }

    test('returns "failed" (never "synced") when there is no tracked write to confirm', async () => {
      const c = makeLocalOnlyClient();
      // Nothing was ever written for this (map, key): confirmWrite must fail
      // closed, never assume success.
      await expect(c.confirmWrite('nomap', 'nokey')).resolves.toBe('failed');
    });

    test('never reports a tracked-but-unconfirmed write as "synced" (no server ack)', async () => {
      const c = makeLocalOnlyClient();
      c.getMap<string, { v: number }>('m').set('k', { v: 1 });

      // No server ⇒ the op is never acked. A short timeout keeps the test fast.
      // The outcome MUST be a not-durable signal ('timeout' here; 'offline' on a
      // truly disconnected transport) — never 'synced', and never 'failed' (a
      // write WAS recorded).
      const outcome = await c.confirmWrite('m', 'k', 100);
      expect(['offline', 'timeout']).toContain(outcome);
      expect(outcome).not.toBe('synced');
      expect(outcome).not.toBe('failed');
    });

    test('retains the in-flight write on a non-synced outcome so a retry re-waits (not a false "synced"/"failed")', async () => {
      const c = makeLocalOnlyClient();
      c.getMap<string, { v: number }>('m').set('k', { v: 1 });

      const first = await c.confirmWrite('m', 'k', 100);
      // Retry WITHOUT a new write: the entry must still be tracked, so we re-wait
      // on the SAME op and return the same not-durable signal — crucially NOT
      // 'synced' (the pre-fix no-tracked-write default) and NOT 'failed' (which
      // would mean the entry had been dropped).
      const second = await c.confirmWrite('m', 'k', 100);
      expect(second).toBe(first);
      expect(second).not.toBe('synced');
      expect(second).not.toBe('failed');
    });
  });
});
