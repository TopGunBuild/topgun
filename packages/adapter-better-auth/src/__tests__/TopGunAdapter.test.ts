import { topGunAdapter, TopGunDBAdapter } from '../TopGunAdapter';
import { TopGunClient } from '@topgunbuild/client';
import { IStorageAdapter, OpLogEntry } from '@topgunbuild/client';
import { LWWRecord, ORMapRecord } from '@topgunbuild/core';
import type { BetterAuthOptions } from 'better-auth';
import type { Where } from 'better-auth/adapters';

// The installed better-auth has no `incrementOne` in its factory yet; later ones hand the call to
// the adapter as this does.
jest.mock('better-auth/adapters', () => {
  const actual = jest.requireActual('better-auth/adapters');
  return {
    ...actual,
    createAdapterFactory: (config: any) => (options: unknown) => {
      let custom: any;
      const adapter = (helpers: unknown) => (custom = config.adapter(helpers));
      const inner = actual.createAdapterFactory({ ...config, adapter })(options);
      return { incrementOne: (args: unknown) => custom.incrementOne(args), ...inner };
    },
  };
});

/**
 * Mock TopGunClient type for testing.
 * Contains only the methods required by the adapter.
 */
type MockTopGunClient = Pick<TopGunClient, 'start' | 'getMap' | 'query'>;

// Mock WebSocket
class MockWebSocket {
  onopen: () => void = () => {};
  onmessage: (event: MessageEvent) => void = () => {};
  onclose: () => void = () => {};
  onerror: (error: Event) => void = () => {};
  send() {}
  close() {}
  static OPEN = 1;
  readyState = 1;
}
(globalThis as unknown as { WebSocket: typeof MockWebSocket }).WebSocket = MockWebSocket;

class MemoryStorageAdapter implements IStorageAdapter {
  private data = new Map<string, LWWRecord<unknown> | ORMapRecord<unknown>[]>();
  private meta = new Map<string, unknown>();
  private opLog: OpLogEntry[] = [];
  private opIdCounter = 1;

  async initialize(_dbName: string): Promise<void> {}
  async close(): Promise<void> {}

  async get<V>(key: string): Promise<LWWRecord<V> | ORMapRecord<V>[] | undefined> {
    return this.data.get(key) as LWWRecord<V> | ORMapRecord<V>[] | undefined;
  }

  async put(key: string, value: LWWRecord<unknown> | ORMapRecord<unknown>[]): Promise<void> {
    this.data.set(key, value);
  }

  async remove(key: string): Promise<void> {
    this.data.delete(key);
  }

  async getMeta(key: string): Promise<unknown> {
    return this.meta.get(key);
  }

  async setMeta(key: string, value: unknown): Promise<void> {
    this.meta.set(key, value);
  }

  async batchPut(entries: Map<string, LWWRecord<unknown> | ORMapRecord<unknown>[]>): Promise<void> {
    for (const [k, v] of entries) {
      this.data.set(k, v);
    }
  }

  async appendOpLog(entry: Omit<OpLogEntry, 'id'>): Promise<number> {
    const id = this.opIdCounter++;
    this.opLog.push({ ...entry, id });
    return id;
  }

  async getPendingOps(): Promise<OpLogEntry[]> {
    return this.opLog.filter((op) => !op.synced);
  }

  async markOpsSynced(lastId: number): Promise<void> {
    this.opLog.forEach((op) => {
      if (op.id !== undefined && op.id <= lastId) {
        op.synced = 1;
      }
    });
  }

  async deleteOp(id: number): Promise<void> {
    this.opLog = this.opLog.filter((op) => op.id !== id);
  }

  async commitWrite(
    mutations: Array<{ store: 'kv' | 'meta'; type: 'put' | 'remove'; key: string; value?: any }>,
    op: Omit<OpLogEntry, 'id'>,
  ): Promise<number> {
    for (const m of mutations) {
      const target = m.store === 'meta' ? this.meta : this.data;
      if (m.type === 'remove') target.delete(m.key);
      else target.set(m.key, m.value as never);
    }
    return this.appendOpLog(op);
  }

  async getAllKeys(): Promise<string[]> {
    return Array.from(this.data.keys());
  }

  async getAllMetaKeys(): Promise<string[]> {
    return Array.from(this.meta.keys());
  }
}

/**
 * Puts a row in memory as an earlier version left it on disk, where a Date was a Date. A
 * `set` would store its text.
 */
const restore = (client: TopGunClient, map: string, row: { id: string }) =>
  client.getMap<string, object>(map).merge(row.id, {
    value: row,
    timestamp: { millis: Date.now(), counter: 1, nodeId: 'earlier' },
  });

describe('TopGunAdapter', () => {
  let client: TopGunClient;
  let adapter: ReturnType<ReturnType<typeof topGunAdapter>>;

  beforeEach(async () => {
    const storage = new MemoryStorageAdapter();
    client = new TopGunClient({
      serverUrl: 'ws://fake-url', // Mock doesn't use net
      storage,
      nodeId: 'test-node',
    });
    // We don't start sync engine network, just storage load
    await client.start();

    const factory = topGunAdapter({ client });
    // Better Auth passes options to the factory instance
    adapter = factory({} as BetterAuthOptions);
  });

  const testUser = {
    id: 'user-1',
    email: 'test@example.com',
    name: 'Test User',
    emailVerified: true,
    createdAt: new Date(),
    updatedAt: new Date(),
  };

  it('should create a user', async () => {
    const created = await adapter.create({
      forceAllowId: true,
      model: 'user',
      data: testUser,
    });

    expect(created).toEqual(testUser);

    // Dates are kept as text, the form that survives the wire
    const map = client.getMap('auth_user');
    const fromMap = map.get('user-1');
    expect(fromMap).toEqual({
      ...testUser,
      createdAt: testUser.createdAt.toISOString(),
      updatedAt: testUser.updatedAt.toISOString(),
    });
  });

  it('should find a user by id', async () => {
    await adapter.create({ forceAllowId: true, model: 'user', data: testUser });

    const found = await adapter.findOne({
      model: 'user',
      where: [{ field: 'id', value: 'user-1' }],
    });

    expect(found).toMatchObject({
      id: testUser.id,
      email: testUser.email,
    });
  });

  it('should find a user by email', async () => {
    await adapter.create({ forceAllowId: true, model: 'user', data: testUser });

    const found = (await adapter.findOne({
      model: 'user',
      where: [{ field: 'email', value: 'test@example.com' }],
    })) as typeof testUser | null;

    expect(found).not.toBeNull();
    expect(found?.email).toBe('test@example.com');
  });

  it('should return null if user not found', async () => {
    const found = await adapter.findOne({
      model: 'user',
      where: [{ field: 'email', value: 'missing@example.com' }],
    });

    expect(found).toBeNull();
  });

  it('should update a user', async () => {
    await adapter.create({ forceAllowId: true, model: 'user', data: testUser });

    const updated = await adapter.update({
      model: 'user',
      where: [{ field: 'id', value: 'user-1' }],
      update: { name: 'Updated Name' },
    });

    expect(updated).toMatchObject({ name: 'Updated Name' });

    const inMap = client.getMap('auth_user').get('user-1');
    expect(inMap).toMatchObject({ name: 'Updated Name' });
  });

  it('should delete a user', async () => {
    await adapter.create({ forceAllowId: true, model: 'user', data: testUser });

    await adapter.delete({
      model: 'user',
      where: [{ field: 'id', value: 'user-1' }],
    });

    const found = await adapter.findOne({
      model: 'user',
      where: [{ field: 'id', value: 'user-1' }],
    });

    expect(found).toBeNull();
  });

  it('should handle complex where clauses (AND)', async () => {
    const user2 = { ...testUser, id: 'user-2', email: 'other@example.com' };
    await adapter.create({ forceAllowId: true, model: 'user', data: testUser });
    await adapter.create({ forceAllowId: true, model: 'user', data: user2 });

    const found = await adapter.findMany({
      model: 'user',
      where: [
        { field: 'email', value: 'test@example.com' },
        { field: 'name', value: 'Test User' },
      ],
    });

    expect(found).toHaveLength(1);
    expect(found[0]).toHaveProperty('id', 'user-1');
  });

  it('should handle IN operator', async () => {
    const user2 = { ...testUser, id: 'user-2', email: 'other@example.com' };
    await adapter.create({ forceAllowId: true, model: 'user', data: testUser });
    await adapter.create({ forceAllowId: true, model: 'user', data: user2 });

    const found = await adapter.findMany({
      model: 'user',
      where: [{ field: 'email', operator: 'in', value: ['test@example.com', 'other@example.com'] }],
    });

    expect(found).toHaveLength(2);
  });

  it('should handle join (find user with accounts)', async () => {
    await adapter.create({ forceAllowId: true, model: 'user', data: testUser });
    const account = {
      id: 'acc-1',
      userId: testUser.id,
      providerId: 'credential',
      accountId: testUser.id,
      password: 'hashed-password',
    };
    await adapter.create({ forceAllowId: true, model: 'account', data: account });

    const found = await adapter.findOne({
      model: 'user',
      where: [{ field: 'email', value: 'test@example.com' }],
      join: { account: true },
    });

    expect(found).not.toBeNull();
    // Under the name of the model, as BetterAuth reads it
    expect(found).toMatchObject({ account: [{ providerId: 'credential' }] });
  });

  it('should join on the foreign key that a plugin declares', async () => {
    const storage = new MemoryStorageAdapter();
    const customClient = new TopGunClient({
      serverUrl: 'ws://fake-url',
      storage,
      nodeId: 'test-node-custom',
    });
    await customClient.start();

    const customAdapter = topGunAdapter({
      client: customClient,
    })({
      plugins: [
        {
          id: 'documents',
          schema: {
            document: {
              fields: {
                ownerId: { type: 'string', references: { model: 'user', field: 'id' } },
                title: { type: 'string' },
                content: { type: 'string' },
              },
            },
          },
        },
      ],
    });

    const owner = {
      id: 'owner-1',
      email: 'owner@example.com',
      name: 'Document Owner',
    };
    await customAdapter.create({ forceAllowId: true, model: 'user', data: owner });

    const document = {
      id: 'doc-1',
      ownerId: owner.id,
      title: 'My Document',
      content: 'Some content',
    };
    await customAdapter.create({ forceAllowId: true, model: 'document', data: document });

    const found = await customAdapter.findOne({
      model: 'user',
      where: [{ field: 'id', value: 'owner-1' }],
      join: { document: true },
    });

    expect(found).not.toBeNull();
    expect(found).toMatchObject({
      name: 'Document Owner',
      document: [{ title: 'My Document', ownerId: 'owner-1' }],
    });
  });
});

describe('cold start handling', () => {
  it('waits for storage ready before first operation', async () => {
    // Create a mock client with delayed start
    let startResolved = false;
    const mockClient: MockTopGunClient = {
      start: jest.fn().mockImplementation(() => {
        return new Promise<void>((resolve) => {
          setTimeout(() => {
            startResolved = true;
            resolve();
          }, 50);
        });
      }),
      getMap: jest.fn().mockReturnValue({
        set: jest.fn(),
        get: jest.fn(),
        remove: jest.fn(),
      }),
      query: jest.fn().mockReturnValue({
        subscribe: jest.fn((cb) => {
          // Delay callback to allow unsubscribe to be assigned first
          setTimeout(() => cb([]), 0);
          return () => {};
        }),
      }),
    };

    const adapter = topGunAdapter({ client: mockClient as TopGunClient })({} as BetterAuthOptions);

    // Start operation before storage is ready
    const createPromise = adapter.create({ model: 'user', data: { name: 'test' } });

    // Verify start was called
    expect(mockClient.start).toHaveBeenCalled();

    // Wait for create to complete
    await createPromise;

    // Verify storage was ready before create proceeded
    expect(startResolved).toBe(true);
  });

  it('concurrent requests share same ready promise', async () => {
    let startCallCount = 0;
    const mockClient: MockTopGunClient = {
      start: jest.fn().mockImplementation(() => {
        startCallCount++;
        return new Promise<void>((resolve) => setTimeout(resolve, 50));
      }),
      getMap: jest.fn().mockReturnValue({
        set: jest.fn(),
        get: jest.fn(),
        entries: () => [],
      }),
      query: jest.fn().mockReturnValue({
        subscribe: jest.fn((cb) => {
          // Delay callback to allow unsubscribe to be assigned first
          setTimeout(() => cb([]), 0);
          return () => {};
        }),
        whenLocalRead: () => Promise.resolve(),
      }),
    };

    const adapter = topGunAdapter({ client: mockClient as TopGunClient })({} as BetterAuthOptions);

    // Fire multiple concurrent requests
    await Promise.all([
      adapter.create({ model: 'user', data: { name: 'test1' } }),
      adapter.create({ model: 'user', data: { name: 'test2' } }),
      adapter.findMany({ model: 'user' }),
    ]);

    // start() should only be called once
    expect(startCallCount).toBe(1);
  });

  it('subsequent requests do not wait if already ready', async () => {
    let startCallCount = 0;
    const mockClient: MockTopGunClient = {
      start: jest.fn().mockImplementation(() => {
        startCallCount++;
        return Promise.resolve();
      }),
      getMap: jest.fn().mockReturnValue({
        set: jest.fn(),
      }),
      query: jest.fn().mockReturnValue({
        subscribe: jest.fn((cb) => {
          // Delay callback to allow unsubscribe to be assigned first
          setTimeout(() => cb([]), 0);
          return () => {};
        }),
      }),
    };

    const adapter = topGunAdapter({ client: mockClient as TopGunClient })({} as BetterAuthOptions);

    // First request triggers ready
    await adapter.create({ model: 'user', data: { name: 'test1' } });

    // Second request should not call start again
    await adapter.create({ model: 'user', data: { name: 'test2' } });

    expect(startCallCount).toBe(1);
  });

  it('can disable waitForReady via option', async () => {
    const mockClient: Partial<MockTopGunClient> = {
      start: jest.fn(),
      getMap: jest.fn().mockReturnValue({
        set: jest.fn(),
      }),
    };

    const adapter = topGunAdapter({
      client: mockClient as TopGunClient,
      waitForReady: false,
    })({} as BetterAuthOptions);

    await adapter.create({ model: 'user', data: { name: 'test' } });

    // start() should not be called when waitForReady is false
    expect(mockClient.start).not.toHaveBeenCalled();
  });
});

describe('findManyWithCursor', () => {
  let client: TopGunClient;
  let adapter: TopGunDBAdapter;

  // IDs are chosen so their lexicographic order matches the expected page order:
  // user-a < user-b < user-c < user-d < user-e
  const users = [
    { id: 'user-a', email: 'a@test.com', name: 'User A' },
    { id: 'user-b', email: 'b@test.com', name: 'User B' },
    { id: 'user-c', email: 'c@test.com', name: 'User C' },
    { id: 'user-d', email: 'd@test.com', name: 'User D' },
    { id: 'user-e', email: 'e@test.com', name: 'User E' },
  ];

  beforeEach(async () => {
    const storage = new MemoryStorageAdapter();
    client = new TopGunClient({
      serverUrl: 'ws://fake-url',
      storage,
      nodeId: 'test-cursor-node',
    });
    await client.start();

    adapter = topGunAdapter({ client })({} as BetterAuthOptions) as TopGunDBAdapter;

    // Create 5 users in the adapter
    for (const user of users) {
      await adapter.create({ forceAllowId: true, model: 'user', data: user });
    }
  });

  it('returns first page of 2 users with a non-null nextCursor', async () => {
    const result = await adapter.findManyWithCursor({ model: 'user', limit: 2 });

    expect(result.data).toHaveLength(2);
    expect(result.nextCursor).not.toBeNull();
  });

  it('returns results sorted by id asc on the first page', async () => {
    const result = await adapter.findManyWithCursor({ model: 'user', limit: 5 });

    expect(result.data).toHaveLength(5);
    const ids = result.data.map((r) => r['id'] as string);
    // Verify ascending order
    for (let i = 1; i < ids.length; i++) {
      expect(ids[i] > ids[i - 1]).toBe(true);
    }
    // Verify matches expected sorted order
    expect(ids).toEqual(['user-a', 'user-b', 'user-c', 'user-d', 'user-e']);
  });

  it('returns next 2 users with no duplicates or gaps when cursor is provided', async () => {
    const page1 = await adapter.findManyWithCursor({ model: 'user', limit: 2 });
    expect(page1.data).toHaveLength(2);
    expect(page1.nextCursor).not.toBeNull();

    const page2 = await adapter.findManyWithCursor({
      model: 'user',
      limit: 2,
      cursor: page1.nextCursor!,
    });

    expect(page2.data).toHaveLength(2);

    // No overlap between pages
    const page1Ids = new Set(page1.data.map((r) => r['id'] as string));
    const page2Ids = page2.data.map((r) => r['id'] as string);
    for (const id of page2Ids) {
      expect(page1Ids.has(id)).toBe(false);
    }

    // All page 2 IDs are greater than the cursor (which is the last ID on page 1)
    for (const id of page2Ids) {
      expect(id > page1.nextCursor!).toBe(true);
    }
  });

  it('returns nextCursor: null on the last page when fewer records than limit', async () => {
    // Page 1: records 1-2, cursor = user-b
    const page1 = await adapter.findManyWithCursor({ model: 'user', limit: 2 });
    // Page 2: records 3-4, cursor = user-d
    const page2 = await adapter.findManyWithCursor({
      model: 'user',
      limit: 2,
      cursor: page1.nextCursor!,
    });
    // Page 3: record 5 only (fewer than limit=2), so nextCursor should be null
    const page3 = await adapter.findManyWithCursor({
      model: 'user',
      limit: 2,
      cursor: page2.nextCursor!,
    });

    expect(page3.data).toHaveLength(1);
    expect(page3.nextCursor).toBeNull();
  });

  it('returns all 5 users across three pages with no missing records', async () => {
    const allIds: string[] = [];

    const page1 = await adapter.findManyWithCursor({ model: 'user', limit: 2 });
    allIds.push(...page1.data.map((r) => r['id'] as string));

    const page2 = await adapter.findManyWithCursor({
      model: 'user',
      limit: 2,
      cursor: page1.nextCursor!,
    });
    allIds.push(...page2.data.map((r) => r['id'] as string));

    const page3 = await adapter.findManyWithCursor({
      model: 'user',
      limit: 2,
      cursor: page2.nextCursor!,
    });
    allIds.push(...page3.data.map((r) => r['id'] as string));

    // All 5 users found, sorted by id asc, no duplicates
    expect(allIds).toHaveLength(5);
    expect(allIds).toEqual(['user-a', 'user-b', 'user-c', 'user-d', 'user-e']);
  });
});

/**
 * A store holds a date as ISO text once it has been through JSON or the wire. BetterAuth decides
 * whether a code or a session is over with `row.expiresAt < new Date()`, which is false for every
 * text, so a date that reaches it as text never expires.
 */
describe('dates stored as text', () => {
  const EXPIRES = '2024-03-01T10:00:00.000Z';
  const EXPIRES_MS = Date.parse(EXPIRES);
  const ISO = /^\d{4}-\d{2}-\d{2}T[\d:.]+Z$/;

  let client: TopGunClient;
  let adapter: TopGunDBAdapter;

  const adapterWith = (options: BetterAuthOptions) => topGunAdapter({ client })(options);

  /** Puts a row in the store as it is, past the adapter. */
  const store = (model: string, row: Record<string, unknown> & { id: string }) =>
    client.getMap<string, Record<string, unknown>>(`auth_${model}`).set(row.id, row);
  const stored = (model: string, id: string) =>
    client.getMap<string, Record<string, unknown>>(`auth_${model}`).get(id);

  const user = (id: string, name: string) => ({
    id,
    name,
    email: `${id}@example.com`,
    emailVerified: true,
    image: null,
    createdAt: '2024-01-01T00:00:00.000Z',
    updatedAt: '2024-01-02T00:00:00.000Z',
  });
  const code = (id: string, expiresAt: unknown) => ({
    id,
    identifier: `sign-in-${id}`,
    value: '123456:0',
    expiresAt,
    createdAt: '2024-03-01T09:55:00.000Z',
    updatedAt: '2024-03-01T09:55:00.000Z',
  });

  beforeEach(async () => {
    client = new TopGunClient({
      serverUrl: 'ws://fake-url',
      storage: new MemoryStorageAdapter(),
      nodeId: 'test-dates-node',
    });
    await client.start();
    adapter = adapterWith({});
  });

  afterEach(async () => {
    await client.close();
  });

  const reads: [string, (id: string) => Promise<Record<string, unknown>>][] = [
    [
      'findMany',
      async (id) =>
        (
          await adapter.findMany<Record<string, unknown>>({
            model: 'verification',
            where: [{ field: 'id', value: id }],
          })
        )[0],
    ],
    [
      'findManyWithCursor',
      async (id) =>
        (
          await adapter.findManyWithCursor({
            model: 'verification',
            where: [{ field: 'id', value: id }],
            limit: 1,
          })
        ).data[0],
    ],
    [
      'findOne',
      async (id) =>
        (await adapter.findOne<Record<string, unknown>>({
          model: 'verification',
          where: [{ field: 'id', value: id }],
        }))!,
    ],
    [
      'update',
      async (id) =>
        (await adapter.update<Record<string, unknown>>({
          model: 'verification',
          where: [{ field: 'id', value: id }],
          update: { value: '123456:1' },
        }))!,
    ],
  ];

  it.each(reads)('%s returns the dates as Date objects', async (name, read) => {
    store('verification', code('c1', EXPIRES));

    const row = await read('c1');

    expect(row.expiresAt).toEqual(new Date(EXPIRES));
    expect(row.createdAt).toEqual(new Date('2024-03-01T09:55:00.000Z'));
    // BetterAuth's schema renews it at every update.
    if (name === 'update') expect((row.updatedAt as Date).getTime()).toBeGreaterThan(EXPIRES_MS);
    else expect(row.updatedAt).toEqual(new Date('2024-03-01T09:55:00.000Z'));
    expect(row.identifier).toBe('sign-in-c1');
  });

  it.each(reads)('%s: a row expires at its millisecond, not before', async (_name, read) => {
    store('verification', code('c1', EXPIRES));

    const expiresAt = (await read('c1')).expiresAt as Date;

    expect(expiresAt < new Date(EXPIRES_MS + 1)).toBe(true);
    expect(expiresAt < new Date(EXPIRES_MS)).toBe(false);
    expect(expiresAt < new Date(EXPIRES_MS - 1)).toBe(false);
    expect(expiresAt < new Date()).toBe(true);
  });

  it.each(reads)('%s: a row that ends in the future has not expired', async (_name, read) => {
    store('verification', code('c1', new Date(Date.now() + 60_000).toISOString()));

    const expiresAt = (await read('c1')).expiresAt as Date;

    expect(expiresAt).toBeInstanceOf(Date);
    expect(expiresAt < new Date()).toBe(false);
  });

  it('findOne gives the joined rows Date objects too', async () => {
    store('user', user('u1', 'Ada'));
    store('session', {
      id: 's1',
      userId: 'u1',
      token: 't1',
      expiresAt: EXPIRES,
      createdAt: '2024-02-01T00:00:00.000Z',
      updatedAt: '2024-02-01T00:00:00.000Z',
    });

    const found = (await adapter.findOne<Record<string, unknown>>({
      model: 'user',
      where: [{ field: 'id', value: 'u1' }],
      join: { session: true },
    }))!;

    expect(found.createdAt).toEqual(new Date('2024-01-01T00:00:00.000Z'));
    const [session] = found.session as Record<string, unknown>[];
    expect(session.expiresAt).toEqual(new Date(EXPIRES));
    expect((session.expiresAt as Date) < new Date()).toBe(true);
    expect(session.token).toBe('t1');
  });

  it('reading changes no row of the store', async () => {
    const ada = user('u1', 'Ada');
    const session = { id: 's1', userId: 'u1', token: 't1', expiresAt: EXPIRES };
    store('user', { ...ada });
    store('session', { ...session });

    await adapter.findOne({
      model: 'user',
      where: [{ field: 'id', value: 'u1' }],
      join: { session: true },
    });
    await adapter.findMany({ model: 'user' });
    await adapter.findManyWithCursor({ model: 'session', limit: 1 });

    expect(stored('user', 'u1')).toStrictEqual(ada);
    expect(stored('session', 's1')).toStrictEqual(session);
  });

  it('update writes the other fields back as they were stored', async () => {
    store('verification', code('c1', EXPIRES));

    await adapter.update({
      model: 'verification',
      where: [{ field: 'id', value: 'c1' }],
      update: { value: '123456:1' },
    });

    expect(stored('verification', 'c1')).toMatchObject({
      ...code('c1', EXPIRES),
      value: '123456:1',
      updatedAt: expect.stringMatching(ISO),
    });
  });

  describe.each(['2024-01-01T05:00', '2024-01-01Tfoo'])('a user named %s', (name) => {
    const byId = [{ field: 'id', value: 'u1' }];
    const stays = { ...user('u1', name), updatedAt: expect.stringMatching(ISO) };

    beforeEach(() => {
      store('user', user('u1', name));
    });

    it('keeps the name in the store when another field is updated', async () => {
      await adapter.update({ model: 'user', where: byId, update: { image: 'a.png' } });
      expect(stored('user', 'u1')).toMatchObject({ ...stays, image: 'a.png' });

      await adapter.updateMany({ model: 'user', where: byId, update: { image: 'b.png' } });
      expect(stored('user', 'u1')).toMatchObject({ ...stays, image: 'b.png' });
    });

    it('comes back with the name as a text', async () => {
      const one = await adapter.findOne<Record<string, unknown>>({ model: 'user', where: byId });
      const many = await adapter.findMany<Record<string, unknown>>({ model: 'user', where: byId });
      const page = await adapter.findManyWithCursor({ model: 'user', where: byId });
      const updated = await adapter.update<Record<string, unknown>>({
        model: 'user',
        where: byId,
        update: { image: 'a.png' },
      });

      for (const row of [one, many[0], page.data[0], updated]) {
        expect(row!.name).toBe(name);
        expect(row!.createdAt).toBeInstanceOf(Date);
      }
    });
  });

  it('reads every form in which a date field can hold a moment', async () => {
    const date = new Date(EXPIRES);
    store('verification', code('a', '2024-03-01T12:00:00+02:00'));
    store('verification', code('b', '2024-03-01T10:00:00Z'));
    store('verification', code('c', '2024-03-01 10:00:00.000Z'));
    restore(client, 'auth_verification', code('d', date));

    const rows = await adapter.findMany<Record<string, unknown>>({ model: 'verification' });

    expect(rows).toHaveLength(4);
    for (const row of rows) expect(row.expiresAt).toEqual(date);
  });

  it.each([
    ['the {} of a lost Date', {}],
    ['an unreadable text', '2024-13-45T99:00:00.000Z'],
  ])('an end that holds %s has passed', async (_name, lost) => {
    store('verification', code('c1', lost));
    store('account', {
      id: 'a1',
      userId: 'u1',
      accessTokenExpiresAt: lost,
      refreshTokenExpiresAt: null,
    });

    for (const [, read] of reads) {
      expect(((await read('c1')).expiresAt as Date) < new Date()).toBe(true);
    }
    const [account] = await adapter.findMany<Record<string, unknown>>({ model: 'account' });
    expect((account.accessTokenExpiresAt as Date) < new Date()).toBe(true);
    // Never set: this token has no end.
    expect(account.refreshTokenExpiresAt).toBeNull();
  });

  it('gives back the {} of a lost Date that says no end', async () => {
    store('user', { ...user('u1', 'Ada'), createdAt: {} });

    const [found] = await adapter.findMany<Record<string, unknown>>({ model: 'user' });

    expect(found.createdAt).toEqual({});
  });

  it('filters and sorts by date', async () => {
    store('verification', code('past', new Date(Date.now() - 1000).toISOString()));
    store('verification', code('later', new Date(Date.now() + 90_000).toISOString()));
    store('verification', code('soon', new Date(Date.now() + 60_000).toISOString()));
    const ids = async (operator: 'lt' | 'gt') =>
      (
        await adapter.findMany<{ id: string }>({
          model: 'verification',
          where: [{ field: 'expiresAt', operator, value: new Date() }],
          sortBy: { field: 'expiresAt', direction: 'asc' },
        })
      ).map((row) => row.id);

    expect(await ids('lt')).toEqual(['past']);
    expect(await ids('gt')).toEqual(['soon', 'later']);
  });

  it('finds the ended rows among rows an app wrote with Dates', async () => {
    store('verification', code('past', new Date(Date.now() - 1000)));
    store('verification', code('soon', new Date(Date.now() + 60_000)));

    expect(stored('verification', 'past')!.expiresAt).toMatch(ISO);
    const ended = await adapter.findMany<Record<string, unknown>>({
      model: 'verification',
      where: [{ field: 'expiresAt', operator: 'lt', value: new Date() }],
    });

    expect(ended.map((row) => row.id)).toEqual(['past']);
    expect(ended[0].expiresAt).toBeInstanceOf(Date);
  });

  it('knows the fields that plugins and the app add', async () => {
    adapter = adapterWith({
      user: {
        additionalFields: {
          trialEndsAt: { type: 'date', required: false },
          motto: { type: 'string', required: false },
        },
      },
      plugins: [
        {
          id: 'invites',
          schema: {
            invite: { fields: { expiresAt: { type: 'date' }, note: { type: 'string' } } },
            user: { fields: { bannedUntil: { type: 'date' } } },
          },
        },
      ],
    });
    store('user', {
      ...user('u1', 'Ada'),
      trialEndsAt: EXPIRES,
      bannedUntil: EXPIRES,
      motto: EXPIRES,
    });
    store('invite', { id: 'i1', expiresAt: EXPIRES, note: EXPIRES });

    const [found] = await adapter.findMany<Record<string, unknown>>({ model: 'user' });
    const [invite] = await adapter.findMany<Record<string, unknown>>({ model: 'invite' });

    expect(found.trialEndsAt).toEqual(new Date(EXPIRES));
    expect(found.bannedUntil).toEqual(new Date(EXPIRES));
    expect(found.motto).toBe(EXPIRES);
    expect(invite.expiresAt).toEqual(new Date(EXPIRES));
    expect(invite.note).toBe(EXPIRES);
  });

  it('BetterAuth itself refuses an expired code and accepts a valid one', async () => {
    const { betterAuth } = await import('better-auth');
    const { emailOTP } = await import('better-auth/plugins/email-otp');
    const auth = betterAuth({
      secret: 'test-secret-min-32-chars-long-xxx',
      baseURL: 'http://localhost:3000',
      database: topGunAdapter({ client }),
      plugins: [emailOTP({ sendVerificationOTP: async () => {} })],
    });
    const body = { email: 'ada@example.com', type: 'sign-in' as const };
    const otp = await auth.api.createVerificationOTP({ body });
    const map = client.getMap<string, Record<string, unknown>>('auth_verification');
    const [[id, row]] = [...map.entries()];
    const endsIn = (ms: number) =>
      map.set(id, { ...row, expiresAt: new Date(Date.now() + ms).toISOString() });

    endsIn(60_000);
    expect(await auth.api.getVerificationOTP({ query: body })).toEqual({ otp });

    endsIn(-1);
    expect(await auth.api.getVerificationOTP({ query: body })).toEqual({ otp: null });
  });
});

describe('the contract of a BetterAuth adapter', () => {
  let client: TopGunClient;

  const threeUsers = async () => {
    const adapter = adapterWith({});
    for (const [id, name] of [
      ['u1', 'Ada'],
      ['u2', 'Ada'],
      ['u3', 'Bob'],
    ]) {
      await adapter.create(user(id, name));
    }
    return adapter;
  };
  const idsOf = async (adapter: TopGunDBAdapter, where?: Where[]) =>
    (await adapter.findMany<{ id: string }>({ model: 'user', where })).map((row) => row.id).sort();

  const adapterWith = (options: BetterAuthOptions) => topGunAdapter({ client })(options);
  const user = (id: string, name: string) => ({
    forceAllowId: true,
    model: 'user',
    data: { id, name, email: `${id}@example.com` },
  });
  const session = (id: string, userId: string) => ({
    forceAllowId: true,
    model: 'session',
    data: { id, userId, token: id, expiresAt: new Date(Date.now() + 60_000) },
  });

  beforeEach(async () => {
    client = new TopGunClient({
      serverUrl: 'ws://fake-url',
      storage: new MemoryStorageAdapter(),
      nodeId: 'test-contract-node',
    });
    await client.start();
  });

  afterEach(async () => {
    await client.close();
  });

  // The same whether BetterAuth is told that the database can join or not.
  it.each([false, true])('joins from either side, experimental.joins %s', async (joins) => {
    const adapter = adapterWith({ experimental: { joins } });
    await adapter.create(user('u1', 'Ada'));
    await adapter.create(user('u2', 'Bob'));
    for (const id of ['s1', 's2', 's3']) await adapter.create(session(id, 'u1'));
    const byId = (id: string) => [{ field: 'id', value: id }];

    // The row that holds the foreign key gets one row, or null.
    expect(
      await adapter.findOne({ model: 'session', where: byId('s1'), join: { user: true } }),
    ).toMatchObject({ id: 's1', user: { id: 'u1', name: 'Ada' } });
    await adapter.create(session('s4', 'nobody'));
    expect(
      await adapter.findOne({ model: 'session', where: byId('s4'), join: { user: true } }),
    ).toMatchObject({ user: null });

    // The row that is pointed at gets a list, cut at the limit.
    const users = await adapter.findMany<{ id: string; session: unknown[] }>({
      model: 'user',
      sortBy: { field: 'id', direction: 'asc' },
      join: { session: { limit: 2 }, account: true },
    });
    expect(users.map((row) => [row.id, row.session.length])).toEqual([
      ['u1', 2],
      ['u2', 0],
    ]);
    expect(users[0]).toHaveProperty('account', []);
  });

  it('joins and filters when the app renamed models and fields', async () => {
    const adapter = adapterWith({
      user: { modelName: 'members', fields: { email: 'mail' } },
      session: { fields: { userId: 'member_id' } },
    });
    await adapter.create(user('u1', 'Ada'));
    await adapter.create(session('s1', 'u1'));

    expect(
      await adapter.findOne({
        model: 'user',
        where: [{ field: 'email', value: 'u1@example.com' }],
        join: { session: true },
      }),
    ).toMatchObject({ email: 'u1@example.com', session: [{ userId: 'u1' }] });
    await adapter.create(user('u2', 'Bob'));
    const sorted = await adapter.findMany<{ id: string }>({
      model: 'user',
      sortBy: { field: 'email', direction: 'desc' },
    });
    expect(sorted.map((row) => row.id)).toEqual(['u2', 'u1']);
    // The map keeps the name of the model, or the one from modelMap.
    expect(client.getMap('auth_user').get('u1')).toMatchObject({ mail: 'u1@example.com' });
  });

  it('reads OR clauses as one of them', async () => {
    const adapter = adapterWith({});
    for (const id of ['u1', 'u2', 'u3']) await adapter.create(user(id, 'Ada'));

    const found = await adapter.findMany<{ id: string }>({
      model: 'user',
      where: [
        { field: 'name', value: 'Ada' },
        { field: 'id', value: 'u1', connector: 'OR' },
        { field: 'id', value: 'u3', connector: 'OR' },
      ],
      sortBy: { field: 'id', direction: 'asc' },
    });

    expect(found.map((row) => row.id)).toEqual(['u1', 'u3']);
  });

  it('finds the rows without a value by null', async () => {
    const adapter = adapterWith({});
    await adapter.create(user('u1', 'Ada'));
    await adapter.create({ ...user('u2', 'Bob'), data: { ...user('u2', 'Bob').data, image: 'b' } });
    const ids = async (operator: 'eq' | 'ne') =>
      (
        await adapter.findMany<{ id: string }>({
          model: 'user',
          where: [{ field: 'image', operator, value: null }],
        })
      ).map((row) => row.id);

    expect(await ids('eq')).toEqual(['u1']);
    expect(await ids('ne')).toEqual(['u2']);
  });

  it('stores nothing of the query in a row it updates', async () => {
    const adapter = adapterWith({});
    await adapter.create(user('u1', 'Ada'));
    const where = [{ field: 'id', value: 'u1' }];

    await adapter.update({ model: 'user', where, update: { name: 'Eve' } });
    await adapter.updateMany({ model: 'user', where, update: { image: 'e.png' } });

    const row = client.getMap('auth_user').get('u1');
    expect(row).toMatchObject({ name: 'Eve', image: 'e.png' });
    expect(row).not.toHaveProperty('_key');
  });

  it('writes to no row that was removed after storage was read', async () => {
    // Storage that is behind memory: it still holds the row when the query reads it.
    class LateStorageAdapter extends MemoryStorageAdapter {
      late = false;
      async commitWrite(...args: Parameters<MemoryStorageAdapter['commitWrite']>) {
        if (this.late) await new Promise((resolve) => setTimeout(resolve, 20));
        return super.commitWrite(...args);
      }
    }
    const storage = new LateStorageAdapter();
    const late = new TopGunClient({ serverUrl: 'ws://fake-url', storage, nodeId: 'late' });
    const adapter = topGunAdapter({ client: late })({});
    for (const id of ['s1', 's2']) await adapter.create(session(id, 'u1'));
    await new Promise((resolve) => setTimeout(resolve, 5));
    storage.late = true;
    const row = (id: string) => ({ model: 'session', where: [{ field: 'id', value: id }] });

    await adapter.delete(row('s1'));
    expect(await adapter.update({ ...row('s1'), update: { userAgent: 'x' } })).toBeNull();
    expect(await adapter.updateMany({ ...row('s1'), update: { userAgent: 'x' } })).toBe(0);
    expect(late.getMap('auth_session').get('s1')).toBeUndefined();

    const consumed = [await adapter.consumeOne(row('s2')), await adapter.consumeOne(row('s2'))];
    expect(consumed).toEqual([expect.objectContaining({ id: 's2' }), null]);
    await late.close();
  });

  it('pages through every row when no limit is given', async () => {
    const adapter = adapterWith({ advanced: { database: { defaultFindManyLimit: 2 } } });
    for (const id of ['u1', 'u2', 'u3']) await adapter.create(user(id, 'Ada'));

    const { data, nextCursor } = await adapter.findManyWithCursor({ model: 'user' });

    expect(data).toHaveLength(3);
    expect(nextCursor).toBeNull();
  });

  const named = (name: string): Where[] => [{ field: 'name', value: name }];

  it.each(['delete', 'deleteMany'] as const)('%s removes every row that matches', async (how) => {
    const adapter = await threeUsers();
    const count = await adapter[how]({ model: 'user', where: named('Ada') });
    expect(count).toBe(how === 'delete' ? undefined : 2);
    expect(await idsOf(adapter)).toEqual(['u3']);
  });

  it.each(['update', 'updateMany'] as const)('%s changes every row that matches', async (how) => {
    const adapter = await threeUsers();
    const args = { model: 'user', where: named('Ada'), update: { name: 'Eve' } };
    const result = await adapter[how](args);
    expect(result).toEqual(how === 'update' ? expect.objectContaining({ name: 'Eve' }) : 2);
    expect(await idsOf(adapter, named('Eve'))).toEqual(['u1', 'u2']);
    expect(await idsOf(adapter, named('Bob'))).toEqual(['u3']);
  });

  it('consumeOne takes one row of several', async () => {
    const adapter = await threeUsers();
    expect(await adapter.consumeOne({ model: 'user', where: named('Ada') })).toMatchObject({
      name: 'Ada',
    });
    expect(await idsOf(adapter)).toHaveLength(2);
  });

  it('of requests made at once, one takes a row and one changes it from a value', async () => {
    const adapter = await threeUsers();
    const u3 = { model: 'user', where: named('Bob') };
    const taken = await Promise.all([1, 2, 3].map(() => adapter.consumeOne(u3)));
    expect(taken.filter(Boolean)).toHaveLength(1);

    const u1 = [{ field: 'id', value: 'u1' }];
    const rename = { model: 'user', where: [...u1, ...named('Ada')], update: { name: 'Eve' } };
    const renamed = await Promise.all([1, 2, 3].map(() => adapter.updateMany(rename)));
    expect(renamed.sort()).toEqual([0, 0, 1]);
  });

  it('an update does not bring back a row removed at the same time', async () => {
    const adapter = await threeUsers();
    const u1 = { model: 'user', where: [{ field: 'id', value: 'u1' }] };
    const [, updated] = await Promise.all([
      adapter.delete(u1),
      adapter.update({ ...u1, update: { name: 'Eve' } }),
    ]);
    expect(updated).toBeNull();
    expect(await idsOf(adapter)).toEqual(['u2', 'u3']);
  });

  it('knows ne, in and not_in, also with an empty list', async () => {
    const adapter = await threeUsers();
    const ids = (operator: Where['operator'], value: Where['value'], field = 'id') =>
      idsOf(adapter, [{ field, operator, value }]);

    expect(await ids('ne', 'u1')).toEqual(['u2', 'u3']);
    expect(await ids('in', ['u1', 'u3'])).toEqual(['u1', 'u3']);
    expect(await ids('in', [])).toEqual([]);
    expect(await ids('not_in', ['u1', 'u3'])).toEqual(['u2']);
    expect(await ids('not_in', [])).toEqual(['u1', 'u2', 'u3']);
  });

  it('a where without its value matches nothing', async () => {
    const adapter = await threeUsers();
    // No row has an image, so this would match them all if absent counted as equal.
    const where = [{ field: 'image', value: undefined as never }];

    expect(await adapter.findOne({ model: 'user', where })).toBeNull();
    expect(await adapter.updateMany({ model: 'user', where, update: { name: 'x' } })).toBe(0);
    expect(await adapter.deleteMany({ model: 'user', where })).toBe(0);
    await adapter.delete({ model: 'user', where });
    expect(await idsOf(adapter, named('Ada'))).toEqual(['u1', 'u2']);
  });

  it('cuts by limit and offset after the order', async () => {
    const adapter = await threeUsers();
    const page = (limit: number, offset?: number) =>
      adapter
        .findMany<{ id: string }>({
          model: 'user',
          sortBy: { field: 'id', direction: 'desc' },
          limit,
          offset,
        })
        .then((rows) => rows.map((row) => row.id));
    expect(await page(2)).toEqual(['u3', 'u2']);
    expect(await page(2, 1)).toEqual(['u2', 'u1']);
    expect(await adapter.count({ model: 'user' })).toBe(3);
  });

  it('a session without an end has ended', async () => {
    const adapter = adapterWith({});
    client.getMap('auth_session').set('s1', { id: 's1', userId: 'u1', token: 't' });
    const found = await adapter.findOne<{ expiresAt: Date }>({
      model: 'session',
      where: [{ field: 'token', value: 't' }],
    });
    expect(found!.expiresAt < new Date()).toBe(true);
  });

  it('two updates of one row at once keep both changes', async () => {
    const adapter = await threeUsers();
    const where = [{ field: 'id', value: 'u1' }];
    await Promise.all([
      adapter.update({ model: 'user', where, update: { name: 'Eve' } }),
      adapter.update({ model: 'user', where, update: { image: 'e.png' } }),
    ]);
    expect(client.getMap('auth_user').get('u1')).toMatchObject({ name: 'Eve', image: 'e.png' });
  });

  it('counts up a row that still matches, sets the other fields, and stops at the guard', async () => {
    const adapter = adapterWith({}) as TopGunDBAdapter & {
      incrementOne(args: object): Promise<Record<string, unknown> | null>;
    };
    const row = { id: 'r1', key: 'ip', count: 3, name: 'before' };
    client.getMap<string, object>('auth_user').set('r1', row);
    const clause = (field: string, operator: string, value: unknown) => ({
      field,
      operator,
      value,
      connector: 'AND',
    });
    const hit = () =>
      adapter.incrementOne({
        model: 'user',
        where: [clause('key', 'eq', 'ip'), clause('count', 'lt', 10)],
        increment: { count: 2, misses: 1 },
        set: { name: 'after' },
      });

    expect(await hit()).toMatchObject({ id: 'r1', count: 5, misses: 1, name: 'after' });
    const more = await Promise.all(Array.from({ length: 10 }, hit));

    expect(more.filter(Boolean).map((r) => r!.count)).toEqual([7, 9, 11]);
    expect(client.getMap('auth_user').get('r1')).toEqual({
      ...row,
      count: 11,
      misses: 4,
      name: 'after',
    });
  });

  it('keeps the id of a row when an update carries another one', async () => {
    const adapter = await threeUsers();

    await adapter.updateMany({
      model: 'user',
      where: [{ field: 'id', value: 'u1' }],
      update: { id: 'u9', name: 'Eve' },
    });

    expect(client.getMap('auth_user').get('u1')).toMatchObject({ id: 'u1', name: 'Eve' });
    expect(await idsOf(adapter)).toEqual(['u1', 'u2', 'u3']);
  });

  it('writes a Date left by an earlier version back as text with any update', async () => {
    const adapter = adapterWith({});
    const createdAt = new Date('2024-01-01T00:00:00.000Z');
    const row = { id: 'u1', name: 'Ada', createdAt };
    restore(client, 'auth_user', row);
    expect(client.getMap('auth_user').get('u1')).toBe(row);

    await adapter.update({
      model: 'user',
      where: [{ field: 'id', value: 'u1' }],
      update: { name: 'Eve' },
    });

    expect(client.getMap('auth_user').get('u1')).toMatchObject({
      name: 'Eve',
      createdAt: createdAt.toISOString(),
    });
  });

  it('finds rows by a list of dates', async () => {
    const adapter = adapterWith({});
    const day = (n: number) => new Date(Date.UTC(2024, 0, n));
    for (const n of [1, 2, 3]) {
      client
        .getMap<string, object>('auth_user')
        .set(`u${n}`, { id: `u${n}`, createdAt: day(n).toISOString() });
    }
    const among = (operator: 'in' | 'not_in') =>
      idsOf(adapter, [{ field: 'createdAt', operator, value: [day(1), day(2)] as never }]);

    expect(await among('in')).toEqual(['u1', 'u2']);
    expect(await among('not_in')).toEqual(['u3']);
  });
});

describe('TopGunAdapter - filters on texts', () => {
  const clients: TopGunClient[] = [];
  const open = (storage: IStorageAdapter = new MemoryStorageAdapter()) => {
    const client = new TopGunClient({ serverUrl: 'ws://fake-url', storage, nodeId: 'texts' });
    clients.push(client);
    return client;
  };
  /** An adapter over users of these names; the id of each is its name. */
  const usersNamed = async (...names: string[]) => {
    const adapter = topGunAdapter({ client: open() })({});
    for (const name of names) {
      await adapter.create({
        forceAllowId: true,
        model: 'user',
        data: { id: name, name, email: `${name}@example.com` },
      });
    }
    return adapter;
  };
  const byName = (operator: Where['operator'], value: unknown, mode?: Where['mode']) => ({
    model: 'user',
    where: [{ field: 'name', operator, value, ...(mode && { mode }) } as Where],
  });
  const idsOf = async (adapter: TopGunDBAdapter, args: { model: string; where?: Where[] }) =>
    (await adapter.findMany<{ id: string }>(args)).map((row) => row.id).sort();

  afterEach(async () => {
    for (const client of clients.splice(0)) await client.close();
  });

  const FOUR = ['aaa', 'bbb', 'john_doe', 'johnXdoe'];

  // Where the value was a pattern, `a*` and `%` matched every row.
  it.each<[Where['operator'], string, string[]]>([
    ['contains', 'a*', []],
    ['contains', '%', []],
    ['ends_with', '?', []],
    ['starts_with', 'john_doe', ['john_doe']],
  ])('%s %j touches only the rows that hold the text', async (operator, value, found) => {
    const adapter = await usersNamed(...FOUR);
    const args = byName(operator, value);

    expect(await idsOf(adapter, args)).toEqual(found);
    expect(await adapter.updateMany({ ...args, update: { image: 'x' } })).toBe(found.length);
    const changed = { model: 'user', where: [{ field: 'image', value: 'x' }] };
    expect(await idsOf(adapter, changed)).toEqual(found);
    expect(await adapter.deleteMany(args)).toBe(found.length);
    expect(await idsOf(adapter, { model: 'user' })).toEqual(
      FOUR.filter((name) => !found.includes(name)).sort(),
    );
  });

  // Not the text that JavaScript would make of the value.
  it.each(
    (['contains', 'starts_with', 'ends_with'] as const).flatMap((operator) =>
      [null, undefined, 5].flatMap((value) =>
        ([undefined, 'insensitive'] as const).map((mode) => [operator, value, mode] as const),
      ),
    ),
  )('%s %j, mode %s, deletes nothing', async (operator, value, mode) => {
    const names = ['nullable', 'x null', 'undefined x', 'x undefined', '5'];
    const adapter = await usersNamed(...names);

    expect(await adapter.deleteMany(byName(operator, value, mode))).toBe(0);
    expect(await idsOf(adapter, { model: 'user' })).toEqual([...names].sort());
  });

  it('contains finds an element of a list, a number too', async () => {
    const client = open();
    client.getMap<string, object>('auth_user').set('u1', { id: 'u1', name: [5, 'x'] });
    const adapter = topGunAdapter({ client })({});

    expect(await idsOf(adapter, byName('contains', 5))).toEqual(['u1']);
    expect(await idsOf(adapter, byName('contains', 'x'))).toEqual(['u1']);
    expect(await idsOf(adapter, byName('contains', 6))).toEqual([]);
  });

  // As the adapters for SQL answer it.
  it.each<[Where['operator'], unknown, number]>([
    ['contains', '', 4],
    ['starts_with', '', 4],
    ['ends_with', '', 4],
    ['not_in', [], 4],
    ['in', [], 0],
  ])('%s %j deletes %i rows of 4', async (operator, value, count) => {
    const adapter = await usersNamed(...FOUR);
    expect(await adapter.deleteMany(byName(operator, value))).toBe(count);
  });

  // A row holds it under that name, and a predicate reads a dot as a step into an object:
  // it would find no user, and a sign-up would make a second account.
  it.each<[Where['operator'], unknown, Where['mode']]>([
    ['eq', 'ada@example.com', undefined],
    ['eq', 'ada@example.com', 'insensitive'],
    ['eq', null, undefined],
    ['in', [], undefined],
  ])(
    'refuses a filter by a field whose name contains a dot: %s %j',
    async (operator, value, mode) => {
      const user = { fields: { email: 'contact.email' } };
      const adapter = topGunAdapter({ client: open() })({ user });
      await adapter.create({ model: 'user', data: { name: 'Ada', email: 'ada@example.com' } });
      const args = { model: 'user', where: [{ field: 'email', operator, value, mode } as Where] };

      const refused = /"contact\.email".*dot.*Rename it/;
      await expect(adapter.findOne(args)).rejects.toThrow(refused);
      await expect(adapter.deleteMany(args)).rejects.toThrow(refused);
      expect(await adapter.findMany({ model: 'user' })).toHaveLength(1);
    },
  );

  it('ne and not_in leave out a row without the field', async () => {
    const client = open();
    const users = client.getMap<string, object>('auth_user');
    users.set('none', { id: 'none' });
    users.set('null', { id: 'null', name: null });
    users.set('ada', { id: 'ada', name: 'ada' });
    const adapter = topGunAdapter({ client })({});

    expect(await idsOf(adapter, byName('ne', 'bob'))).toEqual(['ada']);
    expect(await idsOf(adapter, byName('not_in', ['bob']))).toEqual(['ada']);
  });

  const ANY_CASE: [Where['operator'], unknown, string[]][] = [
    ['eq', 'ADA', ['Ada', 'ada']],
    ['ne', 'ADA', ['Bob']],
    ['in', ['ADA', 'BOB'], ['Ada', 'Bob', 'ada']],
    ['not_in', ['ADA'], ['Bob']],
    ['contains', 'D', ['Ada', 'ada']],
    ['starts_with', 'aD', ['Ada', 'ada']],
    ['ends_with', 'DA', ['Ada', 'ada']],
    ['gt', 'ADA', ['Bob']],
    ['gte', 'BOB', ['Bob']],
    ['lt', 'BOB', ['Ada', 'ada']],
    ['lte', 'ADA', ['Ada', 'ada']],
  ];

  it.each(ANY_CASE)('%s %j without case', async (operator, value, found) => {
    const adapter = await usersNamed('Ada', 'ada', 'Bob');
    expect(await idsOf(adapter, byName(operator, value, 'insensitive'))).toEqual(found);
  });

  it.each<[Where['operator'], unknown]>([
    ['eq', 'ADA'],
    ['in', ['ADA', 'BOB']],
    ['contains', 'DA'],
    ['starts_with', 'AD'],
    ['ends_with', 'DA'],
  ])('%s %j with case, as without a mode', async (operator, value) => {
    const adapter = await usersNamed('Ada', 'ada', 'Bob');
    expect(await idsOf(adapter, byName(operator, value))).toEqual([]);
    expect(await idsOf(adapter, byName(operator, value, 'sensitive'))).toEqual([]);
  });

  it('a clause without case beside others, and one of several', async () => {
    const adapter = await usersNamed('Ada', 'ada', 'Bob');
    const [anyAda] = byName('eq', 'ADA', 'insensitive').where;
    const id = (value: string, connector?: 'OR') => ({ field: 'id', value, connector });

    expect(await idsOf(adapter, { model: 'user', where: [anyAda, id('ada')] })).toEqual(['ada']);
    expect(
      await idsOf(adapter, {
        model: 'user',
        where: [{ ...anyAda, connector: 'OR' }, id('Bob', 'OR')],
      }),
    ).toEqual(['Ada', 'Bob', 'ada']);
  });

  it.each(ANY_CASE)(
    '%s %j without case, of rows only storage has',
    async (operator, value, found) => {
      const storage = new MemoryStorageAdapter();
      const writer = open(storage);
      for (const id of ['Ada', 'ada', 'Bob']) {
        writer.getMap<string, object>('auth_user').set(id, { id, name: id });
      }
      await new Promise((resolve) => setTimeout(resolve, 5));

      const reader = open(storage);
      // The map as it is before it has loaded: a client opens it empty and fills it later.
      const empty = open().getMap<string, object>('auth_user');
      jest.spyOn(reader, 'getMap').mockReturnValue(empty as never);
      const adapter = topGunAdapter({ client: reader })({});

      expect(await idsOf(adapter, byName(operator, value, 'insensitive'))).toEqual(found);
    },
  );
});
