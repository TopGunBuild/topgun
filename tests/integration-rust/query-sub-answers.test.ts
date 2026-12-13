/**
 * Integration: every QUERY_SUB that fails is answered with a frame its client
 * routes to the query (TG-LIVE-006).
 *
 * A one-shot and a live QUERY_SUB, each carrying a cursor that does not decode,
 * are sent by a protocol-level client to the release binary. Each must get one
 * QUERY_RESP with its own queryId and `code: 'QUERY_FAILED'` within 2 s, whose
 * text names the error's kind and nothing of the request; a PING after them is
 * still answered.
 */

import { createRustTestClient, spawnRustServer, waitUntil, TestClient } from './helpers';

const ANSWER_WITHIN_MS = 2_000;

describe('Integration: a failed QUERY_SUB is answered QUERY_FAILED (Rust Server)', () => {
  let cleanup: () => Promise<void>;
  let port: number;
  const clients: TestClient[] = [];

  beforeAll(async () => {
    const server = await spawnRustServer();
    port = server.port;
    cleanup = server.cleanup;
  });

  afterAll(async () => {
    for (const client of clients) client.close();
    await cleanup();
  });

  /** The QUERY_RESP frames of `queryId` received so far. */
  const answersOf = (client: TestClient, queryId: string) =>
    client.messages.filter((m) => m.type === 'QUERY_RESP' && m.payload?.queryId === queryId);

  test('a one-shot and a live QUERY_SUB with an undecodable cursor each get one QUERY_FAILED', async () => {
    const client = await createRustTestClient(port, {
      nodeId: 'query-sub-answers',
      userId: 'query-sub-answers-user',
      roles: ['ADMIN'],
    });
    clients.push(client);
    await client.waitForMessage('AUTH_ACK');

    const sentAt = Date.now();
    for (const [queryId, snapshotOnly] of [
      ['once', true],
      ['live', false],
    ] as const) {
      client.send({
        type: 'QUERY_SUB',
        payload: {
          queryId,
          mapName: 'query-sub-answers',
          query: { cursor: 'not-a-cursor' },
          snapshotOnly,
        },
      });
    }
    await waitUntil(
      () => answersOf(client, 'once').length > 0 && answersOf(client, 'live').length > 0,
      ANSWER_WITHIN_MS,
      10,
    );
    expect(Date.now() - sentAt).toBeLessThanOrEqual(ANSWER_WITHIN_MS);

    for (const queryId of ['once', 'live']) {
      const answers = answersOf(client, queryId);
      expect(answers).toHaveLength(1);
      const answer = answers[0].payload;
      expect(answer.code).toBe('QUERY_FAILED');
      expect(answer.results ?? []).toEqual([]);
      expect(answer.error).toBe('the query could not be served: internal');
    }

    client.messages.length = 0;
    client.send({ type: 'PING', timestamp: Date.now() });
    const pong = await client.waitForMessage('PONG', ANSWER_WITHIN_MS);
    expect(pong.type).toBe('PONG');
  });
});
