/**
 * RBAC integration tests: verifies that permission policies are enforced
 * by the Tower authorization middleware before operations reach domain services.
 *
 * Uses a single shared server instance across all 5 test cases to avoid
 * repeated cargo/server startup overhead. Policies are seeded via the admin
 * API in beforeAll and remain for the lifetime of the test suite.
 *
 * Write denials are detected via OP_BATCH: a forbidden operation comes back
 * as an OP_REJECTED frame naming that operation, with `permanent: true`,
 * because no retry of a policy denial can ever succeed. Write successes are
 * confirmed by OP_ACK.
 *
 * Note: policies use map scoping (no role conditions) because the predicate
 * engine does not have an array-containment operator. The admin role bypass
 * is exercised in Test 3 using the PolicyEvaluator's built-in "admin" check.
 * Role-condition evaluation is covered at the unit level in policy.rs.
 */

import {
  spawnRustServer,
  createRustTestClient,
  createTestToken,
  createLWWRecord,
  createORRecord,
  waitForSync,
  waitUntil,
  MemoryStorageAdapter,
  SpawnedServer,
  TestClient,
} from './helpers';
import { TopGunClient } from '@topgunbuild/client';
import { serialize } from '@topgunbuild/core';

// Admin JWT token — uses the "admin" role so it can call /api/admin/policies.
// The test server uses "test-e2e-secret" as the JWT secret.
const adminToken = createTestToken('admin-setup', ['admin']);

/**
 * Creates a single OP_BATCH payload containing one CLIENT_OP write.
 *
 * OP_BATCH is used for write operations because the WebSocket dispatch
 * handler attributes a refusal to the individual operation, making denials
 * observable from the client side. Plain CLIENT_OP errors are silently
 * discarded by the handler in the current implementation.
 */
function makeWriteBatch(mapName: string, key: string): object {
  return {
    type: 'OP_BATCH',
    payload: {
      ops: [
        {
          id: `op-${Date.now()}-${Math.random().toString(36).slice(2)}`,
          mapName,
          opType: 'PUT',
          key,
          record: createLWWRecord({ value: 'test' }),
        },
      ],
    },
  };
}

/**
 * Creates an OP_BATCH payload that writes `value` as the record value.
 * Used for testing record-level write conditions.
 */
function makeValueWriteBatch(mapName: string, key: string, value: object): object {
  return {
    type: 'OP_BATCH',
    payload: {
      ops: [
        {
          id: `op-${Date.now()}-${Math.random().toString(36).slice(2)}`,
          mapName,
          opType: 'PUT',
          key,
          record: createLWWRecord(value),
        },
      ],
    },
  };
}

/**
 * Asserts that a response is a policy denial.
 *
 * A denial is attributed to the operation it refused and is marked permanent:
 * a policy decision cannot be changed by re-sending the same write, so the
 * client must retire the operation rather than retry it forever.
 */
function expectDenied(resp: { type: string; payload?: any }): void {
  expect(resp.type).toBe('OP_REJECTED');
  expect(resp.payload?.permanent).toBe(true);
  expect(resp.payload?.code).toBe(403);
}

/**
 * Sends a pre-built message and resolves with the first server response:
 * OP_ACK for success, OP_REJECTED for a per-operation refusal, ERROR for a
 * batch-level failure that names no operation.
 */
async function sendAndWaitForResponse(
  client: TestClient,
  message: object,
  context = 'send',
): Promise<{ type: string; payload?: any }> {
  const baseIndex = client.messages.length;

  client.send(message);

  return new Promise((resolve, reject) => {
    const timeout = setTimeout(() => {
      reject(new Error(`Timeout waiting for response on ${context}`));
    }, 5000);

    const check = () => {
      for (let i = baseIndex; i < client.messages.length; i++) {
        const msg = client.messages[i];
        if (msg.type === 'OP_ACK' || msg.type === 'OP_REJECTED' || msg.type === 'ERROR') {
          clearTimeout(timeout);
          resolve(msg);
          return;
        }
      }
      setTimeout(check, 50);
    };
    check();
  });
}

/**
 * Sends an OP_BATCH write and resolves with the first server response:
 * OP_ACK for success, OP_REJECTED for a per-operation refusal, ERROR for a
 * batch-level failure that names no operation.
 */
async function writeAndWaitForResponse(
  client: TestClient,
  mapName: string,
  key = 'k1',
): Promise<{ type: string; payload?: any }> {
  return sendAndWaitForResponse(client, makeWriteBatch(mapName, key), `write to map "${mapName}"`);
}

/**
 * Creates a policy via the admin HTTP API.
 */
async function createPolicy(
  port: number,
  policy: {
    id: string;
    mapPattern: string;
    action: string;
    effect: string;
    conditionExpr?: string;
  },
): Promise<void> {
  const body: Record<string, string> = {
    id: policy.id,
    mapPattern: policy.mapPattern,
    action: policy.action,
    effect: policy.effect,
  };
  if (policy.conditionExpr) {
    body.conditionExpr = policy.conditionExpr;
  }

  const resp = await fetch(`http://localhost:${port}/api/admin/policies`, {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      Authorization: `Bearer ${adminToken}`,
    },
    body: JSON.stringify(body),
  });

  if (!resp.ok) {
    const body = await resp.text();
    throw new Error(`Failed to create policy ${policy.id}: HTTP ${resp.status} — ${body}`);
  }
}

// ---------------------------------------------------------------------------
// Test suite
// ---------------------------------------------------------------------------

describe('Integration: RBAC Policy Enforcement (Rust Server)', () => {
  let server: SpawnedServer;

  beforeAll(async () => {
    // The data-plane RBAC admin bypass is server-anchored: only subjects listed
    // in TOPGUN_ADMIN_SUBJECTS receive it, never a roles:["admin"] JWT claim. The
    // legitimate admin subjects exercised by Test 3 / Test 8 are configured here;
    // a roles:["admin"] token whose subject is NOT listed is denied (Test 3b).
    server = await spawnRustServer({
      env: { TOPGUN_ADMIN_SUBJECTS: 'admin-1,admin-owner-test' },
    });
    const { port } = server;

    // Seed policies used across test cases.
    // Policies are unconditional (no role conditions) because the predicate engine
    // does not yet support array-containment checks needed for $auth.roles membership.
    // Map scoping alone is sufficient to exercise the authorization middleware.

    // Allow writes to the "docs" map.
    await createPolicy(port, {
      id: 'p-docs-write',
      mapPattern: 'docs',
      action: 'write',
      effect: 'allow',
    });

    // Allow reads from the "docs" map.
    await createPolicy(port, {
      id: 'p-docs-read',
      mapPattern: 'docs',
      action: 'read',
      effect: 'allow',
    });

    // Allow writes to the "posts" map.
    await createPolicy(port, {
      id: 'p-posts-write',
      mapPattern: 'posts',
      action: 'write',
      effect: 'allow',
    });
  });

  afterAll(async () => {
    await server.cleanup();
  });

  // -------------------------------------------------------------------------
  // Test 1: Write to covered map succeeds, write to uncovered map is denied
  // -------------------------------------------------------------------------
  test('Test 1: write to docs (policy exists) succeeds, write to restricted-map (no policy) denied', async () => {
    const client = await createRustTestClient(server.port, {
      userId: 'user-t1',
      roles: ['OWNER'],
    });

    try {
      await client.waitForMessage('AUTH_ACK', 8000);

      // Write to "docs" — p-docs-write policy allows it.
      const docsResp = await writeAndWaitForResponse(client, 'docs', 'key-t1-docs');
      expect(docsResp.type).toBe('OP_ACK');

      // Write to "restricted-map" — no policy exists, default-deny applies.
      const restrictedResp = await writeAndWaitForResponse(
        client,
        'restricted-map',
        'key-t1-restricted',
      );
      expectDenied(restrictedResp);
    } finally {
      client.close();
    }
  });

  // -------------------------------------------------------------------------
  // Test 2: Map-scoped write access — "posts" allowed, "admin-settings" denied
  // -------------------------------------------------------------------------
  test('Test 2: write to posts (policy exists) succeeds, write to admin-settings (no policy) denied', async () => {
    const client = await createRustTestClient(server.port, {
      userId: 'editor-1',
      roles: ['EDITOR'],
    });

    try {
      await client.waitForMessage('AUTH_ACK', 8000);

      // Write to "posts" — p-posts-write policy allows it.
      const postsResp = await writeAndWaitForResponse(client, 'posts', 'post-1');
      expect(postsResp.type).toBe('OP_ACK');

      // Write to "admin-settings" — no policy exists for this map.
      const adminResp = await writeAndWaitForResponse(client, 'admin-settings', 'setting-1');
      expectDenied(adminResp);
    } finally {
      client.close();
    }
  });

  // -------------------------------------------------------------------------
  // Test 3: A server-configured admin SUBJECT bypasses all policy checks
  // -------------------------------------------------------------------------
  test('Test 3: server-configured admin subject bypasses all policies regardless of map', async () => {
    const adminClient = await createRustTestClient(server.port, {
      // 'admin-1' is in TOPGUN_ADMIN_SUBJECTS (server-trusted). The bypass is
      // anchored to the subject, not the role claim.
      userId: 'admin-1',
      roles: ['admin'],
    });

    try {
      await adminClient.waitForMessage('AUTH_ACK', 8000);

      // Write to a completely uncovered map — admin bypass should allow it
      // without any matching policy.
      const resp = await writeAndWaitForResponse(adminClient, 'no-policy-map', 'admin-key');
      expect(resp.type).toBe('OP_ACK');
    } finally {
      adminClient.close();
    }
  });

  // -------------------------------------------------------------------------
  // Test 3b (F5 negative control): a roles:["admin"] JWT whose subject is NOT
  // on the server allow-list must NOT receive the bypass — this is the
  // self-grant vector (an attacker minting/exchanging a token with an admin
  // role claim). It must be denied on an uncovered map.
  // -------------------------------------------------------------------------
  test('Test 3b: roles:["admin"] claim alone does NOT bypass (self-grant blocked)', async () => {
    const fakeAdmin = await createRustTestClient(server.port, {
      userId: 'not-allow-listed-admin',
      roles: ['admin'],
    });

    try {
      await fakeAdmin.waitForMessage('AUTH_ACK', 8000);

      // Same uncovered map as Test 3 — but this subject is not server-trusted,
      // so default-deny applies despite the admin role claim.
      const resp = await writeAndWaitForResponse(fakeAdmin, 'no-policy-map', 'forged-admin-key');
      expectDenied(resp);
    } finally {
      fakeAdmin.close();
    }
  });

  // -------------------------------------------------------------------------
  // Test 4: Authenticated client denied when no policy covers the target map
  // -------------------------------------------------------------------------
  test('Test 4: authenticated client denied when no matching policy exists for map', async () => {
    const client = await createRustTestClient(server.port, {
      userId: 'unroled-1',
      roles: ['NOROLE'],
    });

    try {
      await client.waitForMessage('AUTH_ACK', 8000);

      // Write to "completely-unknown" — no policy exists, default-deny applies.
      const resp = await writeAndWaitForResponse(client, 'completely-unknown', 'key-denied');
      expectDenied(resp);
    } finally {
      client.close();
    }
  });

  // -------------------------------------------------------------------------
  // Test 5: Policy hot-reload — write denied, add policy via admin API, then allowed
  // -------------------------------------------------------------------------
  test('Test 5: policy hot-reload — write to new-map denied then allowed after policy creation', async () => {
    const client = await createRustTestClient(server.port, {
      userId: 'editor-reload',
      roles: ['EDITOR'],
    });

    try {
      await client.waitForMessage('AUTH_ACK', 8000);

      // Before adding the policy, write to "new-map" should be denied.
      const beforeResp = await writeAndWaitForResponse(client, 'new-map', 'pre-policy');
      expectDenied(beforeResp);

      // Add the policy via admin API (no server restart required).
      await createPolicy(server.port, {
        id: 'p-editor-newmap-write',
        mapPattern: 'new-map',
        action: 'write',
        effect: 'allow',
      });

      // Allow a brief moment for the policy store to settle before re-evaluating.
      await waitForSync(50);

      // After adding the policy, the same write should now succeed.
      const afterResp = await writeAndWaitForResponse(client, 'new-map', 'post-policy');
      expect(afterResp.type).toBe('OP_ACK');
    } finally {
      client.close();
    }
  });

  // -------------------------------------------------------------------------
  // Test 6: Record owner can write own record (record-level condition)
  // -------------------------------------------------------------------------
  test('Test 6: record owner can write own record via owner condition', async () => {
    // Create an owner-only policy for the "owned-docs" map.
    await createPolicy(server.port, {
      id: 'p-owned-docs-owner-write',
      mapPattern: 'owned-docs',
      action: 'write',
      effect: 'allow',
      conditionExpr: 'auth.id == data.ownerId',
    });

    const client = await createRustTestClient(server.port, {
      userId: 'owner-user-1',
      roles: ['user'],
    });

    try {
      await client.waitForMessage('AUTH_ACK', 8000);

      // Write with ownerId matching the authenticated user's id.
      const resp = await sendAndWaitForResponse(
        client,
        makeValueWriteBatch('owned-docs', 'doc-owned', { ownerId: 'owner-user-1' }),
        'owner write (matching)',
      );

      expect(resp.type).toBe('OP_ACK');
    } finally {
      client.close();
    }
  });

  // -------------------------------------------------------------------------
  // Test 7: Non-owner is denied writing another user's record
  // -------------------------------------------------------------------------
  test("Test 7: non-owner is denied writing another user's record", async () => {
    // Reuses the "owned-docs" policy from Test 6 (conditionExpr: 'auth.id == data.ownerId').
    const client = await createRustTestClient(server.port, {
      userId: 'non-owner-user',
      roles: ['user'],
    });

    try {
      await client.waitForMessage('AUTH_ACK', 8000);

      // Write with ownerId that does NOT match the authenticated user's id.
      const resp = await sendAndWaitForResponse(
        client,
        makeValueWriteBatch('owned-docs', 'doc-stolen', { ownerId: 'someone-else' }),
        'owner write (mismatched)',
      );

      expectDenied(resp);
    } finally {
      client.close();
    }
  });

  // -------------------------------------------------------------------------
  // Test 8: A server-configured admin subject bypasses record-level conditions
  // -------------------------------------------------------------------------
  test('Test 8: admin subject bypasses record-level conditions', async () => {
    // Reuses the "owned-docs" policy from Test 6. 'admin-owner-test' is in
    // TOPGUN_ADMIN_SUBJECTS, so the bypass applies regardless of the condition.
    const adminClient = await createRustTestClient(server.port, {
      userId: 'admin-owner-test',
      roles: ['admin'],
    });

    try {
      await adminClient.waitForMessage('AUTH_ACK', 8000);

      // Admin writes with an ownerId that does NOT match admin's id.
      // The admin bypass should allow it regardless of the condition.
      const resp = await sendAndWaitForResponse(
        adminClient,
        makeValueWriteBatch('owned-docs', 'admin-override', { ownerId: 'any-other-user' }),
        'admin write (bypassing condition)',
      );

      expect(resp.type).toBe('OP_ACK');
    } finally {
      adminClient.close();
    }
  });

  // -------------------------------------------------------------------------
  // `auth.…` in a condition names the authenticated caller; a value carrying
  // its own `auth` object must not be able to impersonate one.
  // -------------------------------------------------------------------------
  test('a forged auth object in the value does not satisfy an auth.id literal condition', async () => {
    await createPolicy(server.port, {
      id: 'p-forged-auth-bob-write',
      mapPattern: 'forged-auth-docs',
      action: 'write',
      effect: 'allow',
      conditionExpr: "auth.id == 'bob'",
    });

    const alice = await createRustTestClient(server.port, { userId: 'alice', roles: ['user'] });
    const bob = await createRustTestClient(server.port, { userId: 'bob', roles: ['user'] });

    try {
      await alice.waitForMessage('AUTH_ACK', 8000);
      await bob.waitForMessage('AUTH_ACK', 8000);

      const forged = await sendAndWaitForResponse(
        alice,
        makeValueWriteBatch('forged-auth-docs', 'doc-forged', { auth: { id: 'bob' }, title: 'x' }),
        'alice write with a forged auth object',
      );
      expectDenied(forged);

      const genuine = await sendAndWaitForResponse(
        bob,
        makeValueWriteBatch('forged-auth-docs', 'doc-genuine', { title: 'y' }),
        'bob write without an auth field',
      );
      expect(genuine.type).toBe('OP_ACK');
    } finally {
      alice.close();
      bob.close();
    }
  });

  // -------------------------------------------------------------------------
  // A condition the server cannot use would open access under `not`, and a
  // misspelt field would store the policy without its condition.
  // -------------------------------------------------------------------------
  test('a malformed condition and an unknown field are refused, and nothing is stored', async () => {
    const url = `http://localhost:${server.port}/api/admin/policies`;
    const headers = {
      'Content-Type': 'application/json',
      Authorization: `Bearer ${adminToken}`,
    };
    const condition = {
      op: 'not',
      children: [{ op: 'regex', attribute: 'title', value: '(' }],
    };
    const post = (policy: object) =>
      fetch(url, {
        method: 'POST',
        headers,
        body: JSON.stringify({
          mapPattern: 'malformed-docs',
          action: 'write',
          effect: 'allow',
          ...policy,
        }),
      });

    const malformed = await post({ id: 'p-malformed', condition });
    expect(malformed.status).toBe(400);
    const refusal = (await malformed.json()) as { field: string; message: string };
    expect(refusal.field).toBe('condition');
    expect(refusal.message).toContain('policy p-malformed: condition.children[0]: `regex`');

    const misspelt = await post({ id: 'p-misspelt', conditon: condition });
    expect(misspelt.status).toBe(422);
    expect(await misspelt.text()).toContain('conditon');

    const listed = await fetch(url, { headers });
    const { policies } = (await listed.json()) as { policies: { id: string }[] };
    const ids = policies.map(({ id }) => id);
    expect(ids).toContain('p-docs-write');
    expect(ids).not.toContain('p-malformed');
    expect(ids).not.toContain('p-misspelt');
  });

  // -------------------------------------------------------------------------
  // `auth.roles` is a list: compared with a text by `!=` it would hold for every
  // caller. `contains` asks for one role.
  // -------------------------------------------------------------------------
  test('a role is asked for with contains, and a comparison or a depth that opens access is refused', async () => {
    const mapPattern = 'role-docs';
    const url = `http://localhost:${server.port}/api/admin/policies`;
    const post = (conditionExpr: string) =>
      fetch(url, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          Authorization: `Bearer ${adminToken}`,
        },
        body: JSON.stringify({ mapPattern, action: 'write', effect: 'allow', conditionExpr }),
      });
    for (const [conditionExpr, reason] of [
      ["auth.roles != 'banned'", "auth.roles contains '…'"],
      [`${'!'.repeat(65)}(data.x == 1)`, 'nested deeper than 64 levels'],
    ]) {
      const refused = await post(conditionExpr);
      expect(refused.status).toBe(400);
      const refusal = (await refused.json()) as { field: string; message: string };
      expect(refusal.field).toBe('conditionExpr');
      expect(refusal.message).toContain(reason);
    }

    await createPolicy(server.port, {
      id: 'p-role-docs-allow',
      mapPattern,
      action: 'write',
      effect: 'allow',
    });
    await createPolicy(server.port, {
      id: 'p-role-docs-banned',
      mapPattern,
      action: 'write',
      effect: 'deny',
      conditionExpr: "auth.roles contains 'banned'",
    });

    const banned = await createRustTestClient(server.port, {
      userId: 'role-banned',
      roles: ['user', 'banned'],
    });
    const member = await createRustTestClient(server.port, {
      userId: 'role-member',
      roles: ['user'],
    });
    try {
      await banned.waitForMessage('AUTH_ACK', 8000);
      await member.waitForMessage('AUTH_ACK', 8000);
      expectDenied(await writeAndWaitForResponse(banned, mapPattern, 'by-banned'));
      expect((await writeAndWaitForResponse(member, mapPattern, 'by-member')).type).toBe('OP_ACK');
    } finally {
      banned.close();
      member.close();
    }
  });

  // -------------------------------------------------------------------------
  // A read sees no record, so a condition on a record field could hide nothing
  // there. On a write it judges what is stored: whatever else the message holds,
  // and whichever way a field is written.
  // -------------------------------------------------------------------------
  test('a condition on a record field is for writes, and no write goes past it', async () => {
    const mapPattern = 'vault.**';
    const conditionExpr = 'data.secret == true';
    const refused = await fetch(`http://localhost:${server.port}/api/admin/policies`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Authorization: `Bearer ${adminToken}`,
      },
      body: JSON.stringify({ mapPattern, action: 'read', effect: 'deny', conditionExpr }),
    });
    expect(refused.status).toBe(400);
    const refusal = (await refused.json()) as { field: string; message: string };
    expect(refusal.field).toBe('conditionExpr');
    expect(refusal.message).toContain('a read is decided for the whole map and sees no record');

    for (const action of ['read', 'write']) {
      await createPolicy(server.port, {
        id: `p-vault-${action}`,
        mapPattern,
        action,
        effect: 'allow',
      });
    }
    await createPolicy(server.port, {
      id: 'p-vault-no-secrets',
      mapPattern,
      action: 'write',
      effect: 'deny',
      conditionExpr,
    });

    const client = await createRustTestClient(server.port, {
      userId: 'vault-user',
      roles: ['user'],
    });
    try {
      await client.waitForMessage('AUTH_ACK', 8000);
      const batch = (mapName: string, key: string, op: object) => ({
        type: 'OP_BATCH',
        payload: { ops: [{ id: `vault-${key}`, mapName, key, ...op }] },
      });
      const put = (key: string, value: object) =>
        batch('vault.docs', key, { opType: 'PUT', record: createLWWRecord(value) });
      const add = (key: string, beside: object) =>
        batch('vault.tags', key, {
          opType: 'OR_ADD',
          orRecord: createORRecord({ secret: true }),
          ...beside,
        });

      expectDenied(await sendAndWaitForResponse(client, put('secret', { secret: true })));
      expectDenied(await sendAndWaitForResponse(client, add('added', {})));
      expectDenied(
        await sendAndWaitForResponse(
          client,
          add('beside', { record: createLWWRecord({ secret: false }) }),
        ),
      );

      // No encoder writes a name twice, so the second one is put right in the bytes.
      const twice = Buffer.from(serialize(put('twice', { secret: false, secreX: true })));
      twice.write('secret', twice.indexOf('secreX'));
      const before = client.messages.length;
      client.ws.send(twice);
      await waitUntil(() => client.messages.length > before);
      expectDenied(client.messages[before]);

      const open = await sendAndWaitForResponse(client, put('open', { secret: false }));
      expect(open.type).toBe('OP_ACK');
      const gone = await sendAndWaitForResponse(client, put('gone', { title: 'a draft' }));
      expect(gone.type).toBe('OP_ACK');
      const remove = batch('vault.docs', 'gone', { opType: 'REMOVE', record: null });
      expect((await sendAndWaitForResponse(client, remove)).type).toBe('OP_ACK');

      client.send({
        type: 'QUERY_SUB',
        payload: { queryId: 'q-vault', mapName: 'vault.docs', query: {} },
      });
      const { payload: found } = await client.waitForMessage('QUERY_RESP');
      expect(found.results.map(({ key }: { key: string }) => key)).toEqual(['open']);

      client.send({
        type: 'ORMAP_DIFF_REQUEST',
        payload: { mapName: 'vault.tags', keys: ['added', 'beside'] },
      });
      const { payload: tags } = await client.waitForMessage('ORMAP_DIFF_RESPONSE');
      const records = tags.entries.flatMap(({ records }: { records: unknown[] }) => records);
      expect(records).toEqual([]);
    } finally {
      client.close();
    }
  });

  // -------------------------------------------------------------------------
  // The condition, the store and a client each read a name sent twice, an
  // extension or a name that is no text in their own way. Whichever way a client
  // reads it, a value the condition refuses must not reach it.
  // -------------------------------------------------------------------------
  test('a live query never shows a value that a condition on a record field refuses', async () => {
    const mapPattern = 'limits';
    for (const action of ['read', 'write']) {
      await createPolicy(server.port, {
        id: `p-limits-${action}`,
        mapPattern,
        action,
        effect: 'allow',
      });
    }
    for (const [id, conditionExpr] of [
      ['p-limits-over', 'data.x > 1000'],
      ['p-limits-null', "data.null == 'bad'"],
    ]) {
      await createPolicy(server.port, {
        id,
        mapPattern,
        action: 'write',
        effect: 'deny',
        conditionExpr,
      });
    }

    const reader = new TopGunClient({
      serverUrl: `ws://localhost:${server.port}/ws`,
      storage: new MemoryStorageAdapter(),
      auth: { getToken: async () => createTestToken('limits-reader', ['user']) },
    });
    const writer = await createRustTestClient(server.port, {
      userId: 'limits-writer',
      roles: ['user'],
    });
    try {
      await writer.waitForMessage('AUTH_ACK', 8000);
      const live = reader.query<Record<string, unknown>>(mapPattern, {});
      const shown: Record<string, unknown>[] = [];
      live.subscribe((rows) => shown.push(...rows.map(({ _key, ...row }) => row)));
      await live.whenSettled();

      const put = (value: object) => makeValueWriteBatch(mapPattern, 'k', value);
      expect((await sendAndWaitForResponse(writer, put({ x: 1 }))).type).toBe('OP_ACK');
      await waitUntil(() => shown.length > 0);

      // No encoder of ours writes these, so they are put right in the bytes.
      const placed = (value: object, ...swaps: [string, number[]][]) =>
        swaps.reduce(
          (bytes, [text, by]) => {
            const at = bytes.indexOf(serialize(text));
            expect(at).toBeGreaterThan(0);
            const rest = bytes.subarray(at + serialize(text).length);
            return Buffer.concat([bytes.subarray(0, at), Buffer.from(by), rest]);
          },
          Buffer.from(serialize(put(value))),
        );
      const x = [...serialize('x')];
      const above = [0xcf, ...Array(8).fill(0xff)];
      const answers: { type: string; payload?: any }[] = [];
      for (const bytes of [
        placed({ x: 0, other: 'above' }, ['other', x], ['above', above]),
        placed({ x: 'extension' }, ['extension', [0xd7, 0x42, 0, 0, 0, 0, 0, 0, 0x13, 0x88]]),
        placed({ 'no text': 'bad' }, ['no text', [0xc0]]),
      ]) {
        const before = writer.messages.length;
        writer.ws.send(bytes);
        await waitUntil(() => writer.messages.length > before);
        answers.push(writer.messages[before]);
      }

      // The last write is the control: by the time it is shown, the others would be.
      expect((await sendAndWaitForResponse(writer, put({ x: 2 }))).type).toBe('OP_ACK');
      await waitUntil(() => shown.some((row) => row.x === 2));
      expect(shown.filter((row) => row.x !== 1 && row.x !== 2)).toEqual([]);
      for (const answer of answers) expectDenied(answer);
    } finally {
      writer.close();
      await reader.close();
    }
  });
});
