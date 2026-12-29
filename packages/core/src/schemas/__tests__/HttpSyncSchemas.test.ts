import { HttpSyncRequestSchema, HttpSyncResponseSchema } from '../http-sync-schemas';

describe('HttpSyncSchemas', () => {
  const validTimestamp = { millis: 1700000000000, counter: 1, nodeId: 'node-1' };

  describe('HttpSyncRequestSchema', () => {
    it('validates a full request with all fields', () => {
      const input = {
        clientId: 'client-1',
        clientHlc: validTimestamp,
        operations: [
          {
            mapName: 'users',
            key: 'user-1',
            record: { value: { name: 'Alice' }, timestamp: validTimestamp },
          },
        ],
        queries: [
          {
            queryId: 'q1',
            mapName: 'users',
            query: {
              where: { name: 'Alice' },
              sort: [{ field: 'name', direction: 'asc' }],
              limit: 10,
            },
            fields: ['name'],
          },
        ],
      };

      const result = HttpSyncRequestSchema.safeParse(input);
      expect(result.success).toBe(true);
    });

    it('validates a request with only operations', () => {
      const input = {
        clientId: 'client-1',
        clientHlc: validTimestamp,
        operations: [
          {
            mapName: 'users',
            key: 'user-1',
            record: { value: { name: 'Bob' }, timestamp: validTimestamp },
          },
        ],
      };

      const result = HttpSyncRequestSchema.safeParse(input);
      expect(result.success).toBe(true);
    });

    it('takes a query as the payload of a QUERY_SUB and not in the shape of 2.x', () => {
      const withItem = (item: object) =>
        HttpSyncRequestSchema.safeParse({
          clientId: 'client-1',
          clientHlc: validTimestamp,
          queries: [item],
        }).success;
      expect(withItem({ queryId: 'q1', mapName: 'users', query: {} })).toBe(true);
      expect(withItem({ queryId: 'q1', mapName: 'users', filter: null })).toBe(false);
      // The order of the fields counts, and a record promises none.
      const query = { sort: { name: 'asc' } };
      expect(withItem({ queryId: 'q1', mapName: 'users', query })).toBe(false);
    });

    it('validates an empty request (heartbeat/probe)', () => {
      const input = {
        clientId: 'client-1',
        clientHlc: validTimestamp,
      };

      const result = HttpSyncRequestSchema.safeParse(input);
      expect(result.success).toBe(true);
    });

    it('rejects request missing clientId', () => {
      const input = {
        clientHlc: validTimestamp,
      };

      const result = HttpSyncRequestSchema.safeParse(input);
      expect(result.success).toBe(false);
    });

    it('rejects request missing clientHlc', () => {
      const input = {
        clientId: 'client-1',
      };

      const result = HttpSyncRequestSchema.safeParse(input);
      expect(result.success).toBe(false);
    });
  });

  describe('HttpSyncResponseSchema', () => {
    it('validates a response with errors', () => {
      const input = {
        serverHlc: validTimestamp,
        errors: [
          { code: 403, message: 'Access denied', context: 'Operation on users/key-1' },
          { code: 500, message: 'Internal error' },
        ],
      };

      const result = HttpSyncResponseSchema.safeParse(input);
      expect(result.success).toBe(true);
    });

    it('validates a response with ack and query results', () => {
      const input = {
        serverHlc: validTimestamp,
        ack: {
          lastId: 'op-5',
          results: [{ opId: 'op-5', success: true, achievedLevel: 'MEMORY' }],
        },
        queryResults: [
          {
            queryId: 'q1',
            results: [{ key: 'user-1', value: { name: 'Alice' } }],
            hasMore: false,
            cursorStatus: 'none',
          },
          { queryId: 'q2', results: [], error: 'refused', code: 'QUERY_FAILED' },
        ],
      };

      const result = HttpSyncResponseSchema.safeParse(input);
      expect(result.success).toBe(true);
    });

    it('rejects rows without their keys', () => {
      const result = HttpSyncResponseSchema.safeParse({
        serverHlc: validTimestamp,
        queryResults: [{ queryId: 'q1', results: [{ name: 'Alice' }] }],
      });
      expect(result.success).toBe(false);
    });

    it('validates a minimal response with only serverHlc', () => {
      const input = {
        serverHlc: validTimestamp,
      };

      const result = HttpSyncResponseSchema.safeParse(input);
      expect(result.success).toBe(true);
    });
  });
});
