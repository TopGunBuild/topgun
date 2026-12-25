/**
 * Every frame the client sends has to be one the schema knows, key by key.
 *
 * `sendMessage` takes `any`, so a field named differently from the schema compiles,
 * and the server drops the frame without an answer. Here real clients use every
 * feature that sends a frame against the real server, and each frame is compared
 * as decoded from the bytes at the socket.
 */

import * as fs from 'fs';
import * as path from 'path';

import { deserialize, MessageSchema, Predicates } from '@topgunbuild/core';
import { TopGunClient } from '@topgunbuild/client';

import { createTestToken, MemoryStorageAdapter, spawnRustServer, SpawnedServer } from './helpers';

interface Difference {
  type: string;
  /** Array indexes are written `*`. */
  path: string;
  kind: 'invalid value' | 'unknown key';
}

/**
 * The differences there are today, each with the task that ends it. One that no
 * longer occurs fails the test as a new one does, so an entry cannot outlive its
 * reason.
 */
const EXCEPTIONS: (Difference & { todo: string })[] = [
  { type: 'COUNTER_SYNC', path: 'payload.state.n', kind: 'invalid value', todo: 'TODO-1211' },
  { type: 'COUNTER_SYNC', path: 'payload.state.p', kind: 'invalid value', todo: 'TODO-1211' },
  { type: 'COUNTER_SYNC', path: 'payload.state.negative', kind: 'unknown key', todo: 'TODO-1211' },
  { type: 'COUNTER_SYNC', path: 'payload.state.positive', kind: 'unknown key', todo: 'TODO-1211' },
  { type: 'HYBRID_QUERY_SUBSCRIBE', path: 'type', kind: 'invalid value', todo: 'TODO-1021' },
  { type: 'HYBRID_QUERY_UNSUBSCRIBE', path: 'type', kind: 'invalid value', todo: 'TODO-1021' },
  { type: 'OP_BATCH', path: 'payload.ops.*.synced', kind: 'unknown key', todo: 'TODO-1216' },
  { type: 'OP_BATCH', path: 'payload.ops.*.timestamp', kind: 'unknown key', todo: 'TODO-1216' },
  { type: 'ORMAP_SYNC_INIT', path: 'claimedEpoch', kind: 'unknown key', todo: 'TODO-1216' },
  { type: 'QUERY_SUB', path: 'payload.query.fields', kind: 'unknown key', todo: 'TODO-1216' },
  { type: 'QUERY_SUB', path: 'payload.query.sort', kind: 'invalid value', todo: 'TODO-1216' },
];

/** Frame types in the client's source that never reach the socket. */
const NEVER_SENT: Record<string, string> = {
  OP_ACK: 'the HTTP provider builds it for its own client',
  OP_REJECTED: 'the HTTP provider builds it for its own client',
  QUERY_RESP: 'the HTTP provider builds it for its own client',
  SERVER_EVENT: 'the HTTP provider builds it for its own client',
  QUERY_SYNC_INIT: 'needs a root hash in a query answer, and the server sends none',
};

const describeDifference = ({ type, path: at, kind }: Difference) => `${type} ${at}: ${kind}`;

function differencesOf(frame: any): string[] {
  const found: string[] = [];
  const add = (at: string, kind: Difference['kind']) =>
    found.push(
      describeDifference({ type: frame.type, path: at.replace(/\.\d+(?=\.|$)/g, '.*'), kind }),
    );

  for (const issue of MessageSchema.safeParse(frame).error?.issues ?? []) {
    add(issue.path.join('.'), 'invalid value');
  }
  const schema = MessageSchema.options.find((option) => option.shape.type.value === frame.type);
  if (schema) for (const at of unknownKeys(frame, schema)) add(at, 'unknown key');
  return found;
}

/**
 * Keys the schema does not know, which a parse drops without a word. Read off the
 * schema, not off what a parse keeps: a frame with an invalid value keeps nothing.
 */
function unknownKeys(value: any, schema: any, prefix = ''): string[] {
  const { def } = schema;
  if (def.innerType) return unknownKeys(value, def.innerType, prefix);
  if (value === null || typeof value !== 'object' || value instanceof Uint8Array) return [];
  if (def.type === 'union') {
    const [first, ...others] = def.options.map((o: any) => unknownKeys(value, o, prefix));
    return first.filter((key: string) => others.every((keys: string[]) => keys.includes(key)));
  }
  const schemaOf = (key: string) => def.shape?.[key] ?? def.element ?? def.valueType;
  if (!def.shape && !schemaOf('')) return [];
  return Object.keys(value).flatMap((key) => {
    if (value[key] === undefined) return [];
    const inner = schemaOf(key);
    return inner ? unknownKeys(value[key], inner, `${prefix}${key}.`) : [prefix + key];
  });
}

/** The `type: 'X'` literals of the client's source. */
function typesInSource(): string[] {
  const root = path.resolve(__dirname, '..', '..', 'packages', 'client', 'src');
  const types = new Set<string>();
  for (const file of fs.readdirSync(root, { recursive: true }) as string[]) {
    if (!file.endsWith('.ts') || file.includes('__tests__')) continue;
    const source = fs.readFileSync(path.join(root, file), 'utf8');
    for (const match of source.matchAll(/\btype:\s*['"]([A-Z][A-Z0-9_]+)['"]/g)) {
      types.add(match[1]);
    }
  }
  return [...types].sort();
}

async function until(what: string, holds: () => boolean): Promise<void> {
  const deadline = Date.now() + 15_000;
  while (!holds()) {
    if (Date.now() > deadline) throw new Error(`Timed out waiting until ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

describe('Integration: the frames of the client against the schema', () => {
  const sent: any[] = [];
  const clients: TopGunClient[] = [];
  const realSend = WebSocket.prototype.send;
  let server: SpawnedServer;

  /** Does `act` and waits until a frame of each of `types` has left a client. */
  async function sends(types: string[], act: () => unknown): Promise<void> {
    const from = sent.length;
    // The answer is not the matter here: some features are refused by this server.
    void Promise.resolve(act()).catch(() => undefined);
    const left = (type: string) => sent.slice(from).some((frame) => frame.type === type);
    await until(`${types.join(', ')} left a client`, () => types.every(left));
  }

  async function connect(user: string | null, cluster = false): Promise<TopGunClient> {
    const url = `ws://localhost:${server.port}/ws`;
    const client = new TopGunClient({
      ...(cluster ? { cluster: { seeds: [url] } } : { serverUrl: url }),
      storage: new MemoryStorageAdapter(),
    });
    clients.push(client);
    if (user !== null) client.setAuthToken(createTestToken(user, ['ADMIN']));
    await client.start();
    return client;
  }

  beforeAll(async () => {
    WebSocket.prototype.send = function (data) {
      sent.push(deserialize(data instanceof ArrayBuffer ? new Uint8Array(data) : (data as any)));
      realSend.call(this, data);
    };
    server = await spawnRustServer();

    let a!: TopGunClient;
    let b!: TopGunClient;
    await sends(['AUTH'], async () => (a = await connect('a')));
    await sends(['AUTH'], async () => (b = await connect('b')));
    await sends(['DEVICE_HELLO'], () => connect(null));
    await sends(['AUTH', 'PARTITION_MAP_REQUEST'], () => connect('c', true));

    // Maps, and the walk of a client that connects with them open
    await sends(['OP_BATCH'], () => a.getMap('docs').set('k1', { title: 'hello', n: 1 }));
    expect(await a.confirmWrite('docs', 'k1')).toBe('synced');
    await sends(['OP_BATCH'], () => a.getORMap('tags').add('x', { v: 1 }));
    // A removal is what a client confirms with CLIENT_APPLY_ACK once it has it.
    await sends(['OP_BATCH'], () => a.getORMap('tags').add('y', 1));
    await sends(['OP_BATCH'], () => a.getORMap('tags').remove('y', 1));
    await until('the server has the writes', () => a.getPendingOpsCount() === 0);
    const walk = ['SYNC_INIT', 'MERKLE_REQ_BUCKET', 'ORMAP_SYNC_INIT', 'ORMAP_MERKLE_REQ_BUCKET'];
    await sends([...walk, 'CLIENT_APPLY_ACK'], () => {
      b.getMap('docs');
      b.getORMap('tags');
      b.resetConnection();
    });
    await sends(['OP_BATCH'], () => a.getMap('docs').remove('k1'));

    // Queries
    let stop!: () => void;
    const sorted = b.query('docs', { where: { n: 1 }, sort: { n: 'asc' }, limit: 5 });
    await sends(['QUERY_SUB'], () => (stop = sorted.subscribe(() => undefined)));
    await sends(['QUERY_UNSUB'], () => stop());
    await sends(['QUERY_SUB'], () => b.query('docs', { fields: ['n'] }).subscribe(() => undefined));
    const hybrid = a.hybridQuery('docs', { predicate: Predicates.match('title', 'hello') });
    await sends(['HYBRID_QUERY_SUBSCRIBE'], () => (stop = hybrid.subscribe(() => undefined)));
    await sends(['HYBRID_QUERY_UNSUBSCRIBE'], () => stop());

    // Searches
    await sends(['SEARCH'], () => a.search('docs', 'hello'));
    await sends(['SQL_QUERY'], () => a.sql('select 1'));
    await sends(['VECTOR_SEARCH'], () =>
      a.vectorSearch('docs', new Float32Array([1, 0]), { k: 1 }),
    );
    const options = { methods: ['fullText' as const], k: 3 };
    await sends(['HYBRID_SEARCH'], () => a.hybridSearch('docs', 'hello', options));
    let live!: { dispose(): void };
    await sends(['SEARCH_SUB'], () => (live = a.searchSubscribe('docs', 'hello')));
    await sends(['SEARCH_UNSUB'], () => live.dispose());
    await sends(['HYBRID_SEARCH_SUB'], () => {
      live = a.hybridSearchSubscribe('docs', 'hello', options);
    });
    await sends(['HYBRID_SEARCH_UNSUB'], () => live.dispose());

    // Topics, journal, locks, counters
    await sends(['TOPIC_SUB'], () => (stop = b.topic('t').subscribe(() => undefined)));
    await sends(['TOPIC_PUB'], () => a.topic('t').publish({ hi: 1 }));
    await sends(['TOPIC_UNSUB'], () => stop());
    const journal = a.getEventJournal();
    await sends(['JOURNAL_READ'], () => journal.readFrom(0n, 10));
    await sends(['JOURNAL_READ'], () => journal.readMapEvents('docs'));
    await sends(['JOURNAL_SUBSCRIBE'], () => {
      stop = journal.subscribe(() => undefined, { mapName: 'docs' });
    });
    await sends(['JOURNAL_UNSUBSCRIBE'], () => stop());
    const lock = a.getLock('l');
    await sends(['LOCK_REQUEST'], () => expect(lock.lock(60_000)).resolves.toBe(true));
    await sends(['LOCK_RELEASE'], async () => {
      await until('the lock is held', () => lock.isLocked());
      await lock.unlock();
    });
    await sends(['COUNTER_REQUEST', 'COUNTER_SYNC'], () => a.getPNCounter('c').increment());

    // The heartbeat, and a server that lost what the clients hold
    await sends(['PING'], () => undefined);
    await sends(['ORMAP_PUSH_DIFF'], async () => {
      const { port } = server;
      await server.cleanup();
      server = await spawnRustServer({ port });
    });
  });

  afterAll(async () => {
    await Promise.all(clients.map((client) => client.close()));
    WebSocket.prototype.send = realSend;
    await server?.cleanup();
  });

  test('every frame type in the source was sent here or is listed with a reason', () => {
    const seen = new Set(sent.map((frame) => frame.type));
    expect(typesInSource().filter((type) => !seen.has(type))).toEqual(
      Object.keys(NEVER_SENT).sort(),
    );
  });

  test('the frames differ from the schema only as listed', () => {
    const found = [...new Set(sent.flatMap(differencesOf))].sort();
    expect(found).toEqual(EXCEPTIONS.map(describeDifference).sort());
  });
});
