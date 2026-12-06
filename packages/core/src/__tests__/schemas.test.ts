import {
  MessageSchema,
  AuthMessageSchema,
  QuerySubMessageSchema,
  ClientOpMessageSchema,
  OpRejectedMessageSchema,
  ClientOpSchema,
  OpBatchMessageSchema,
  HttpSyncRequestSchema,
} from '../schemas';

describe('Message Schemas', () => {
  test('validates AUTH message', () => {
    const validAuth = {
      type: 'AUTH',
      token: 'some-jwt-token',
    };
    expect(AuthMessageSchema.safeParse(validAuth).success).toBe(true);

    const invalidAuth = {
      type: 'AUTH',
      // missing token
    };
    expect(AuthMessageSchema.safeParse(invalidAuth).success).toBe(false);
  });

  test('validates QUERY_SUB message', () => {
    const validQuery = {
      type: 'QUERY_SUB',
      payload: {
        queryId: 'q1',
        mapName: 'users',
        query: {
          where: { age: { $gt: 18 } },
          limit: 10,
        },
      },
    };
    expect(QuerySubMessageSchema.safeParse(validQuery).success).toBe(true);

    const invalidQuery = {
      type: 'QUERY_SUB',
      payload: {
        // missing queryId
        mapName: 'users',
        query: {},
      },
    };
    expect(QuerySubMessageSchema.safeParse(invalidQuery).success).toBe(false);
  });

  test('validates CLIENT_OP message (LWW)', () => {
    const validOp = {
      type: 'CLIENT_OP',
      payload: {
        id: 'op1',
        mapName: 'users',
        key: 'user1',
        opType: 'PUT',
        record: {
          value: { name: 'Alice' },
          timestamp: { millis: 100, counter: 0, nodeId: 'client1' },
        },
      },
    };
    expect(ClientOpMessageSchema.safeParse(validOp).success).toBe(true);
  });

  test('validates full MessageSchema union', () => {
    const msg = {
      type: 'SYNC_INIT',
      mapName: 'todos',
      lastSyncTimestamp: 123456,
    };
    const result = MessageSchema.safeParse(msg);
    expect(result.success).toBe(true);
    if (result.success) {
      expect(result.data.type).toBe('SYNC_INIT');
    }
  });

  test('OP_REJECTED requires permanent', () => {
    const validRejection = {
      type: 'OP_REJECTED',
      payload: {
        opId: 'op1',
        reason: 'write access denied for map: users',
        code: 403,
        permanent: true,
      },
    };
    expect(OpRejectedMessageSchema.safeParse(validRejection).success).toBe(true);

    // Omitting `permanent` must throw rather than default: a client that cannot
    // tell a terminal refusal from a transient one retries a doomed write forever.
    const payloadWithoutPermanent: Record<string, unknown> = { ...validRejection.payload };
    delete payloadWithoutPermanent.permanent;
    expect(() =>
      OpRejectedMessageSchema.parse({
        type: 'OP_REJECTED',
        payload: payloadWithoutPermanent,
      }),
    ).toThrow();

    // `code` stays optional -- only `permanent` is required on both sides.
    expect(
      OpRejectedMessageSchema.safeParse({
        type: 'OP_REJECTED',
        payload: { opId: 'op2', reason: 'server overloaded', permanent: false },
      }).success,
    ).toBe(true);
  });

  test('rejects unknown message types', () => {
    const unknownMsg = {
      type: 'UNKNOWN_TYPE',
      payload: {},
    };
    const result = MessageSchema.safeParse(unknownMsg);
    expect(result.success).toBe(false);
  });
});

describe('Op origin and floors on the wire', () => {
  const origin = '0123456789abcdef0123456789abcdef';
  const op = { id: '1', mapName: 'm', key: 'k', opType: 'PUT' };
  const clientHlc = { millis: 1, counter: 0, nodeId: 'n' };

  test('a client op keeps a 32-hex lowercase opOrigin', () => {
    const parsed = ClientOpSchema.safeParse({ ...op, opOrigin: origin });
    expect(parsed.success).toBe(true);
    expect(parsed.success && (parsed.data as Record<string, unknown>).opOrigin).toBe(origin);
  });

  test('a client op refuses an uppercase, 31- or 33-character opOrigin', () => {
    for (const bad of [origin.toUpperCase(), origin.slice(1), origin + 'a', `x${origin}`]) {
      expect(ClientOpSchema.safeParse({ ...op, opOrigin: bad }).success).toBe(false);
    }
  });

  test('an op-less OP_BATCH keeps its opOriginFloors', () => {
    const floors = { [origin]: 7, ['f'.repeat(32)]: 2 ** 33 };
    const parsed = OpBatchMessageSchema.safeParse({
      type: 'OP_BATCH',
      payload: { ops: [], opOriginFloors: floors },
    });
    expect(parsed.success).toBe(true);
    expect(
      parsed.success && (parsed.data.payload as Record<string, unknown>).opOriginFloors,
    ).toEqual(floors);
  });

  test('floors refuse a negative or fractional value and a malformed origin', () => {
    for (const floors of [{ [origin]: -1 }, { [origin]: 1.5 }, { [origin.toUpperCase()]: 1 }]) {
      expect(
        OpBatchMessageSchema.safeParse({
          type: 'OP_BATCH',
          payload: { ops: [], opOriginFloors: floors },
        }).success,
      ).toBe(false);
      expect(
        HttpSyncRequestSchema.safeParse({ clientId: 'c', clientHlc, opOriginFloors: floors })
          .success,
      ).toBe(false);
    }
  });

  test('an HTTP sync request keeps opOriginFloors and the opOrigin of its operations', () => {
    const parsed = HttpSyncRequestSchema.safeParse({
      clientId: 'c',
      clientHlc,
      operations: [{ ...op, opOrigin: origin }],
      opOriginFloors: { [origin]: 3 },
    });
    expect(parsed.success).toBe(true);
    expect(parsed.success && (parsed.data as Record<string, unknown>).opOriginFloors).toEqual({
      [origin]: 3,
    });
    expect(
      parsed.success && (parsed.data.operations?.[0] as Record<string, unknown>).opOrigin,
    ).toBe(origin);
  });
});
