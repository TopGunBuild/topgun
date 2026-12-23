/**
 * Integration test: BetterAuth with TopGun adapter (in-memory, no network).
 *
 * - auth.api.* methods, headless: signup creates user, account and session records in the
 *   TopGun maps.
 * - Direct adapter calls (create, findOne, delete) for the same records.
 */

import { TopGunClient } from '@topgunbuild/client';
import { topGunAdapter, TopGunDBAdapter } from '../TopGunAdapter';
import { IStorageAdapter, OpLogEntry } from '@topgunbuild/client';
import { deserialize, LWWRecord, ORMapRecord, serialize } from '@topgunbuild/core';
import type { BetterAuthOptions } from 'better-auth';

// Mock WebSocket (no real network needed for in-memory TopGunClient)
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
      if (op.id !== undefined && op.id <= lastId) op.synced = 1;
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

/** Gives back what survives the wire encoding, as another device or an encrypted store would. */
class EncodedStorageAdapter extends MemoryStorageAdapter {
  async get<V>(key: string): Promise<LWWRecord<V> | ORMapRecord<V>[] | undefined> {
    const record = await super.get<V>(key);
    if (this.broken) throw new Error('the disk is gone');
    return record && deserialize(serialize(record));
  }

  /** How far writes are behind memory; `Infinity` for a storage that refuses them. */
  late = 0;
  broken = false;

  async commitWrite(...args: Parameters<MemoryStorageAdapter['commitWrite']>): Promise<number> {
    if (this.late === Infinity) throw new Error('no space left');
    if (this.late > 0) await new Promise((resolve) => setTimeout(resolve, this.late));
    return super.commitWrite(...args);
  }
}

function createClient(storage: IStorageAdapter = new MemoryStorageAdapter()): TopGunClient {
  return new TopGunClient({
    serverUrl: 'ws://fake-url',
    storage,
    nodeId: `integration-test-${Date.now()}`,
  });
}

describe('BetterAuth Integration', () => {
  const TEST_EMAIL = 'integration@example.com';
  const TEST_PASSWORD = 'integration-pass-123';
  const TEST_NAME = 'Integration User';
  const TEST_SECRET = 'test-secret-min-32-chars-long-xxx';

  /**
   * BetterAuth v1.x auth.api methods work without an HTTP server —
   * they call the adapter directly through the internal adapter layer.
   */
  describe('via auth.api methods', () => {
    let auth: {
      api: {
        signUpEmail: (opts: {
          body: { email: string; password: string; name: string };
        }) => Promise<{ token: string; user: { email: string; name: string; id: string } }>;
        signInEmail: (opts: {
          body: { email: string; password: string };
        }) => Promise<{ token: string; user: { email: string; id: string } }>;
      };
    } | null = null;
    let client: TopGunClient;
    let adapter: TopGunDBAdapter;

    beforeAll(async () => {
      const ba = await import('better-auth');
      client = createClient();
      await client.start();
      adapter = topGunAdapter({ client })({} as BetterAuthOptions);

      auth = ba.betterAuth({
        secret: TEST_SECRET,
        emailAndPassword: { enabled: true },
        database: topGunAdapter({ client }),
      }) as typeof auth;
    });

    afterAll(async () => {
      // Dispose the started client — its SingleServerProvider keeps a live
      // heartbeat/reconnect timer that otherwise outlives the suite and keeps
      // Jest's worker alive past the last expect() (hangs CI without --forceExit).
      await client?.close();
    });

    it('creates a user and account via signUpEmail', async () => {
      const result = await auth!.api.signUpEmail({
        body: { email: TEST_EMAIL, password: TEST_PASSWORD, name: TEST_NAME },
      });

      expect(result).toBeDefined();
      expect(result.user).toBeDefined();
      expect(result.user.email).toBe(TEST_EMAIL);
      expect(result.user.name).toBe(TEST_NAME);
      expect(result.token).toBeDefined();
    });

    it('creates a session record in the TopGun map after signUpEmail', async () => {
      const result = await auth!.api.signUpEmail({
        body: {
          email: `session-check-${Date.now()}@example.com`,
          password: TEST_PASSWORD,
          name: TEST_NAME,
        },
      });

      expect(result.token).toBeDefined();

      // Verify session record exists in TopGun map via adapter
      const found = await adapter.findOne({
        model: 'session',
        where: [{ field: 'token', value: result.token }],
      });

      expect(found).not.toBeNull();
    });

    it('retrieves user by email after signup', async () => {
      const uniqueEmail = `lookup-${Date.now()}@example.com`;
      await auth!.api.signUpEmail({
        body: { email: uniqueEmail, password: TEST_PASSWORD, name: TEST_NAME },
      });

      const found = await adapter.findOne({
        model: 'user',
        where: [{ field: 'email', value: uniqueEmail }],
      });

      expect(found).not.toBeNull();
      expect((found as Record<string, unknown>)?.['email']).toBe(uniqueEmail);
      expect((found as Record<string, unknown>)?.['name']).toBe(TEST_NAME);
    });

    it('deletes a session record via adapter.delete', async () => {
      const uniqueEmail = `session-del-${Date.now()}@example.com`;
      const signupResult = await auth!.api.signUpEmail({
        body: { email: uniqueEmail, password: TEST_PASSWORD, name: TEST_NAME },
      });

      const session = (await adapter.findOne({
        model: 'session',
        where: [{ field: 'token', value: signupResult.token }],
      })) as Record<string, unknown> | null;

      expect(session).not.toBeNull();
      const sessionId = session!['id'] as string;

      await adapter.delete({
        model: 'session',
        where: [{ field: 'id', value: sessionId }],
      });

      const deleted = await adapter.findOne({
        model: 'session',
        where: [{ field: 'id', value: sessionId }],
      });

      expect(deleted).toBeNull();
    });
  });

  /**
   * Direct adapter method calls: the adapter contract without auth.api.
   *
   * Exercises:
   * - adapter.create for user, account, and session models
   * - adapter.findOne to verify lookup by email and by id
   * - adapter.delete to verify session deletion
   */
  describe('via direct adapter calls', () => {
    let client: TopGunClient;
    let adapter: TopGunDBAdapter;

    beforeEach(async () => {
      client = createClient();
      await client.start();
      adapter = topGunAdapter({ client })({} as BetterAuthOptions);
    });

    afterEach(async () => {
      // Each test starts a fresh client; dispose it so its heartbeat/reconnect
      // timer does not leak across tests and keep Jest's worker alive at exit.
      await client?.close();
    });

    it('creates and retrieves a user record', async () => {
      const userId = `user-${Date.now()}`;
      const userData = {
        id: userId,
        email: TEST_EMAIL,
        name: TEST_NAME,
        emailVerified: false,
        createdAt: new Date(),
        updatedAt: new Date(),
      };

      await adapter.create({ forceAllowId: true, model: 'user', data: userData });

      const found = await adapter.findOne({
        model: 'user',
        where: [{ field: 'email', value: TEST_EMAIL }],
      });

      expect(found).not.toBeNull();
      expect((found as Record<string, unknown>)?.['id']).toBe(userId);
      expect((found as Record<string, unknown>)?.['email']).toBe(TEST_EMAIL);
    });

    it('creates and retrieves an account record', async () => {
      const userId = `user-${Date.now()}`;
      const accountData = {
        id: `account-${Date.now()}`,
        accountId: userId,
        providerId: 'credential',
        userId,
        createdAt: new Date(),
        updatedAt: new Date(),
      };

      await adapter.create({ forceAllowId: true, model: 'account', data: accountData });

      const found = await adapter.findOne({
        model: 'account',
        where: [{ field: 'userId', value: userId }],
      });

      expect(found).not.toBeNull();
      expect((found as Record<string, unknown>)?.['providerId']).toBe('credential');
    });

    it('creates and removes a session record', async () => {
      const sessionId = `session-${Date.now()}`;
      const sessionData = {
        id: sessionId,
        userId: 'test-user',
        token: `token-${Date.now()}`,
        expiresAt: new Date(Date.now() + 86400000),
        createdAt: new Date(),
        updatedAt: new Date(),
      };

      await adapter.create({ forceAllowId: true, model: 'session', data: sessionData });

      const found = await adapter.findOne({
        model: 'session',
        where: [{ field: 'id', value: sessionId }],
      });
      expect(found).not.toBeNull();

      await adapter.delete({
        model: 'session',
        where: [{ field: 'id', value: sessionId }],
      });

      const afterDelete = await adapter.findOne({
        model: 'session',
        where: [{ field: 'id', value: sessionId }],
      });
      expect(afterDelete).toBeNull();
    });

    it('full signup flow: create user + account + session, verify all three', async () => {
      const userId = `flow-user-${Date.now()}`;
      const accountId = `flow-account-${Date.now()}`;
      const sessionId = `flow-session-${Date.now()}`;

      await adapter.create({
        forceAllowId: true,
        model: 'user',
        data: {
          id: userId,
          email: TEST_EMAIL,
          name: TEST_NAME,
          emailVerified: false,
          createdAt: new Date(),
          updatedAt: new Date(),
        },
      });

      await adapter.create({
        forceAllowId: true,
        model: 'account',
        data: {
          id: accountId,
          accountId: userId,
          providerId: 'credential',
          userId,
          createdAt: new Date(),
          updatedAt: new Date(),
        },
      });

      await adapter.create({
        forceAllowId: true,
        model: 'session',
        data: {
          id: sessionId,
          userId,
          token: `flow-token-${Date.now()}`,
          expiresAt: new Date(Date.now() + 86400000),
          createdAt: new Date(),
          updatedAt: new Date(),
        },
      });

      const user = await adapter.findOne({
        model: 'user',
        where: [{ field: 'email', value: TEST_EMAIL }],
      });
      expect(user).not.toBeNull();

      const account = await adapter.findOne({
        model: 'account',
        where: [{ field: 'userId', value: userId }],
      });
      expect(account).not.toBeNull();

      const session = await adapter.findOne({
        model: 'session',
        where: [{ field: 'id', value: sessionId }],
      });
      expect(session).not.toBeNull();

      await adapter.delete({ model: 'session', where: [{ field: 'id', value: sessionId }] });
      const deletedSession = await adapter.findOne({
        model: 'session',
        where: [{ field: 'id', value: sessionId }],
      });
      expect(deletedSession).toBeNull();
    });
  });
});

describe('signing in through BetterAuth', () => {
  const EMAIL = 'ada@example.com';
  const PASSWORD = 'correct-horse-battery';

  const open = async (storage: IStorageAdapter) => {
    const { betterAuth } = await import('better-auth');
    const { magicLink } = await import('better-auth/plugins/magic-link');
    const { emailOTP } = await import('better-auth/plugins/email-otp');
    const client = createClient(storage);
    const mail = { verify: '', magic: '', otp: '' };
    const auth = betterAuth({
      secret: 'test-secret-min-32-chars-long-xxx',
      baseURL: 'http://localhost:3000',
      emailAndPassword: { enabled: true },
      emailVerification: {
        sendVerificationEmail: async ({ token }) => void (mail.verify = token),
      },
      database: topGunAdapter({ client }),
      plugins: [
        magicLink({ sendMagicLink: async ({ token }) => void (mail.magic = token) }),
        emailOTP({ sendVerificationOTP: async ({ otp }) => void (mail.otp = otp) }),
      ],
    });
    return { auth, client, mail };
  };

  const cookieOf = (headers: Headers) =>
    new Headers({ cookie: headers.get('set-cookie')!.split(';')[0] });

  let storage: EncodedStorageAdapter;
  let opened: Awaited<ReturnType<typeof open>>;
  let session: Headers;

  const signIn = async (password: string) =>
    cookieOf(
      (
        await opened.auth.api.signInEmail({
          body: { email: EMAIL, password },
          returnHeaders: true,
        })
      ).headers,
    );
  const sessionOf = (headers: Headers) => opened.auth.api.getSession({ headers });
  /** Changes when a stored session ends, past BetterAuth. */
  const setEnd = async (id: string, expiresAt: unknown) => {
    const record = (await storage.get<Record<string, unknown>>(`auth_session:${id}`)) as LWWRecord<
      Record<string, unknown>
    >;
    opened.client.getMap('auth_session').set(id, { ...record.value, expiresAt });
  };

  beforeEach(async () => {
    storage = new EncodedStorageAdapter();
    opened = await open(storage);
    const { headers } = await opened.auth.api.signUpEmail({
      body: { email: EMAIL, password: PASSWORD, name: 'Ada' },
      returnHeaders: true,
    });
    session = cookieOf(headers);
  });

  afterEach(async () => {
    await opened.client.close();
  });

  const sendCode = () =>
    opened.auth.api.sendVerificationOTP({ body: { email: EMAIL, type: 'sign-in' } });
  const sendTwoCodes = async () => {
    await sendCode();
    // The newer code is the one with the later createdAt.
    await new Promise((resolve) => setTimeout(resolve, 5));
    await sendCode();
  };
  const useCode = (otp = opened.mail.otp) =>
    opened.auth.api.signInEmailOTP({ body: { email: EMAIL, otp } }).then(
      () => 'signed in',
      (error: Error) => error.message,
    );

  const reopen = async () => {
    await opened.client.close();
    opened = await open(storage);
  };

  describe.each([
    ['in one run', async () => {}],
    ['after the client was reopened', reopen],
  ])('%s', (_name, between) => {
    beforeEach(between);

    it('finds the session of the sign-up', async () => {
      const found = await sessionOf(session);

      expect(found?.user).toMatchObject({ email: EMAIL, name: 'Ada' });
      expect(found!.session.expiresAt.getTime()).toBeGreaterThan(Date.now());
    });

    it('signs in with the right password only', async () => {
      const headers = await signIn(PASSWORD);
      expect((await sessionOf(headers))?.user.email).toBe(EMAIL);

      await expect(signIn('not-the-password')).rejects.toThrow('Invalid email or password');
    });

    it('ends one session at sign-out and keeps the others', async () => {
      const other = await signIn(PASSWORD);

      await opened.auth.api.signOut({ headers: session });

      expect(await sessionOf(session)).toBeNull();
      expect((await sessionOf(other))?.user.email).toBe(EMAIL);
    });

    it('refuses an expired session', async () => {
      const { id } = (await sessionOf(session))!.session;
      await setEnd(id, new Date(Date.now() - 1).toISOString());

      expect(await sessionOf(session)).toBeNull();
    });

    it('refuses a session whose end was lost', async () => {
      const { id } = (await sessionOf(session))!.session;
      await setEnd(id, {});

      expect(await sessionOf(session)).toBeNull();
    });

    it('lists the sessions of the user that have not expired', async () => {
      await signIn(PASSWORD);
      const third = (await sessionOf(await signIn(PASSWORD)))!.session.id;
      await setEnd(third, new Date(Date.now() - 1).toISOString());

      const list = await opened.auth.api.listSessions({ headers: session });

      expect(list).toHaveLength(2);
      expect(list.map((one) => one.id)).not.toContain(third);
    });

    it('changes the password', async () => {
      await opened.auth.api.changePassword({
        body: { currentPassword: PASSWORD, newPassword: 'another-long-one' },
        headers: session,
      });

      await expect(signIn(PASSWORD)).rejects.toThrow('Invalid email or password');
      expect((await sessionOf(await signIn('another-long-one')))?.user.email).toBe(EMAIL);
    });

    it('verifies the e-mail address', async () => {
      await opened.auth.api.sendVerificationEmail({ body: { email: EMAIL } });
      expect((await sessionOf(session))?.user.emailVerified).toBe(false);

      await opened.auth.api.verifyEmail({ query: { token: opened.mail.verify } });

      expect((await sessionOf(session))?.user.emailVerified).toBe(true);
    });

    it('lets one of two requests use a magic link', async () => {
      await opened.auth.api.signInMagicLink({ body: { email: EMAIL }, headers: new Headers() });
      const use = () =>
        opened.auth.api.magicLinkVerify({
          query: { token: opened.mail.magic },
          headers: new Headers(),
        });

      const results = await Promise.allSettled([use(), use()]);

      const won = results.filter(
        (result) => result.status === 'fulfilled' && 'token' in Object(result.value),
      );
      expect(won).toHaveLength(1);
    });
  });

  it('accepts no code twice, also when two were sent', async () => {
    await sendTwoCodes();

    expect(await useCode()).toBe('signed in');
    expect(await useCode()).toBe('Invalid OTP');
  });

  it('counts wrong codes, also when two were sent', async () => {
    await sendTwoCodes();
    for (let i = 0; i < 10; i++) {
      const guess = { email: EMAIL, type: 'sign-in' as const, otp: 'wrong' };
      await expect(opened.auth.api.checkVerificationOTP({ body: guess })).rejects.toThrow();
    }

    expect(await useCode()).not.toBe('signed in');
  });

  // An earlier version left the Date itself in this device's storage, or {} once it had been sent.
  it.each([
    ['a Date', (iso: string) => new Date(iso)],
    ['{}', () => ({})],
  ])('an old code whose dates are %s does not spoil a new one', async (_name, old) => {
    await sendCode();
    const codes = opened.client.getMap<string, Record<string, unknown>>('auth_verification');
    const [[id, row]] = [...codes.entries()];
    // Merged as the restore does it: a `set` would store the text of a Date.
    codes.merge('old', {
      value: {
        ...row,
        id: 'old',
        value: 'nobody:0',
        createdAt: old('2025-01-01T00:00:00.000Z'),
        updatedAt: old('2025-01-01T00:00:00.000Z'),
        expiresAt: old('2025-01-01T00:05:00.000Z'),
      },
      timestamp: { millis: 1, counter: 0, nodeId: 'earlier' },
    });

    expect(id).not.toBe('old');
    expect(await useCode()).toBe('signed in');
    expect([...codes.entries()]).toEqual([]);
  });

  it('lists a session whose end is still a Date', async () => {
    const { id } = (await sessionOf(session))!.session;
    // Far enough ahead that BetterAuth does not renew the session, which would store a text.
    const end = new Date(Date.now() + 7 * 86_400_000);
    const sessions = opened.client.getMap<string, Record<string, unknown>>('auth_session');
    const { value, timestamp } = sessions.getRecord(id)!;
    // Merged as the restore does it: a `set` would store the text of a Date.
    sessions.merge(id, {
      value: { ...value, expiresAt: end },
      timestamp: { ...timestamp, counter: timestamp.counter + 1 },
    });
    expect(sessions.get(id)!.expiresAt).toBe(end);

    expect(await opened.auth.api.listSessions({ headers: session })).toHaveLength(1);
  });

  describe.each([20, Infinity])('with a storage %s ms behind memory', (late) => {
    beforeEach(() => {
      storage.late = late;
    });

    it('sees its own sign-in and sign-out', async () => {
      const other = await signIn(PASSWORD);
      expect((await sessionOf(other))?.user.email).toBe(EMAIL);

      await opened.auth.api.signOut({ headers: other });
      expect(await sessionOf(other)).toBeNull();
      await opened.auth.api.signOut({ headers: session });
      expect(await sessionOf(session)).toBeNull();
    });

    it('takes the new password only, also after another update of the account', async () => {
      const next = 'another-long-one';
      await opened.auth.api.changePassword({
        body: { currentPassword: PASSWORD, newPassword: next },
        headers: session,
      });
      const { adapter } = await opened.auth.$context;
      await adapter.update({
        model: 'account',
        where: [{ field: 'providerId', value: 'credential' }],
        update: { scope: 'all' },
      });

      await expect(signIn(PASSWORD)).rejects.toThrow('Invalid email or password');
      expect((await sessionOf(await signIn(next)))?.user.email).toBe(EMAIL);
    });

    it('accepts a code once', async () => {
      await sendCode();

      expect(await useCode()).toBe('signed in');
      expect(await useCode()).toBe('Invalid OTP');
    });
  });

  it('fails when storage cannot be read, and signs nobody out', async () => {
    await reopen();
    storage.broken = true;

    // Not null: that would say that there is no such session.
    await expect(sessionOf(session)).rejects.toThrow();
    await expect(signIn(PASSWORD)).rejects.not.toThrow('Invalid email or password');

    storage.broken = false;
    expect((await sessionOf(session))?.user.email).toBe(EMAIL);
  });
});

describe('a client whose storage does not open', () => {
  class Unopened extends MemoryStorageAdapter {
    fail!: () => void;
    private readonly opening = new Promise<void>((_, reject) => {
      this.fail = () => reject(new Error('the open failed'));
    });
    initialize = () => this.opening;
    getAllKeys = () => this.opening.then(() => []);
    get = () => this.opening.then(() => undefined);
    getMeta = () => this.opening.then(() => undefined);
    commitWrite = () => this.opening.then(() => 0);
  }
  const unhandled: unknown[] = [];
  const onUnhandled = (reason: unknown) => unhandled.push(reason);
  let client: TopGunClient;
  beforeEach(() => {
    unhandled.length = 0;
    process.on('unhandledRejection', onUnhandled);
  });
  afterEach(async () => {
    await client.close();
    await new Promise((resolve) => setTimeout(resolve, 20));
    process.off('unhandledRejection', onUnhandled);
    expect(unhandled).toEqual([]);
  });

  describe.each([true, false])('waitForReady: %s', (waitForReady) => {
    it.each([
      ['before the request', true],
      ['during it', false],
    ])(
      'failed %s: nobody is signed up into nothing, no account reads as absent',
      async (_, early) => {
        const storage = new Unopened();
        client = createClient(storage);
        const start = jest.spyOn(client, 'start');
        if (early) storage.fail();
        const database = topGunAdapter({ client, waitForReady });
        const where = [{ field: 'email', value: 'a@b.co' }];
        const { betterAuth } = await import('better-auth');
        const auth = betterAuth({
          secret: 'test-secret-min-32-chars-long-xxx',
          emailAndPassword: { enabled: true },
          database,
          logger: { disabled: true },
        });
        const body = { email: 'a@b.co', password: 'integration-pass-123', name: 'n' };
        const outcomes = Promise.allSettled([
          auth.api.signUpEmail({ body }),
          database({} as BetterAuthOptions).findOne({ model: 'user', where }),
        ]);
        if (!early) setTimeout(() => storage.fail(), 20);
        expect((await outcomes).map(({ status }) => status)).toEqual(['rejected', 'rejected']);
        // One per adapter instance: the one of `auth`, and the one asked directly.
        expect(start.mock.calls.length).toBeLessThanOrEqual(2);
      },
    );
  });
});
