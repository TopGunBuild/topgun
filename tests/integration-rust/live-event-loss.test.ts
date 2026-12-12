/**
 * Integration: a live subscriber that misses an event it is owed is
 * disconnected, reconnects, and ends with the view a fresh query gives
 * (TG-LIVE-003), on a real server.
 *
 * S is a TopGunClient in a process of its own (helpers/client-subscriber-process.js)
 * holding a live query of map `M` (no filter, sort or limit) and a live search
 * of `M` for `needle`, and a live query of the OR-Map `live_loss_or` that no
 * value matches (its snapshot stays empty, yet S is owed every SERVER_EVENT of
 * that map). W is a protocol-level connection of the test that writes
 * raw OP_BATCHes of 100 ops, ~1 KiB values, keys `k0000`…`k3999`; the values of
 * `k0000`…`k0399` carry the word `needle`, no other value does. W waits for each
 * batch's OP_ACK and sends at most one batch per 10 ms, and keeps a ledger of the
 * last value per key.
 *
 * Main arm (every run on a fresh server): S blocks its event loop (`block`), so
 * it reads nothing from its socket. W first writes keys without `needle` (they
 * owe S no search update) until `topgun_live_stage_entries` reads above 0: S's
 * query updates and the LWW map's SERVER_EVENTs are then waiting in its stage
 * (TG-LIVE-004). Then, until the server logs the loss line (`a live event owed
 * to a subscriber was lost`), at most 8 000 of them, W writes batches of 100
 * OR-Map adds of ~4 KiB values, each to a key of its own. An OR-Map's
 * SERVER_EVENT is not staged: it is enqueued on S's outbound queue or lost, and
 * S reads nothing, so once the socket's buffers and the queue are full the next
 * one is lost, however the threads are scheduled. (The live search's updates
 * would get only the quarter of the queue the stage leaves free, and only while
 * the stage holds the rest, so they need not reach a loss.) Every loss counted
 * by then must be of cause `channel_full`, at least one. It cancels S's
 * connection with LWW entries still staged. W then writes every key of `M` once while S, cut off,
 * still reads nothing. Then S is released, and W rewrites every key once and
 * removes every eighth (500 keys, 50 of them `needle` keys), so ENTER, UPDATE
 * and LEAVE are all owed also after the reconnect. Once S has settled —
 * connected again after its last disconnect and after the server's last loss
 * line, the query's and the search's resubscribe responses received, no
 * overflow pending, and its view unchanged for 1 s — its query rows must equal a
 * fresh `queryOnce` and W's ledger, and its search key set a fresh search's.
 *
 * Sensitivity arm (`LIVE_LOSS_ARM=base`, run against a build without the fix):
 * S runs an event-loop hog instead of the block, so it drains its socket
 * intermittently and the server's drops are interleaved with successful sends;
 * W writes every key once, rewrites each once and removes 500; the outcome is
 * recorded, not asserted.
 *
 * Stage arms (TG-LIVE-004, every run on a fresh server): S is a raw
 * connection of the test holding 400 live queries of map `M2`, each over every
 * value; W writes distinct keys of `M2`, one op per OP_BATCH, each acked. Every
 * write then owes S 400 QUERY_UPDATEs and one SERVER_EVENT of the LWW map,
 * which the server stages once S's queue is three quarters full. S stops
 * reading; W writes one key at a time until `topgun_live_stage_entries` first
 * reads above 0, then 55 more: the stage passes its 20 000 entries within 50
 * of them, while the SERVER_EVENTs hold at most 56 of them, far below the half
 * of a bound at which map events drive the stage's overflows. S then resumes.
 * Over that span the server re-snapshots the queries whose streams overflowed
 * instead of disconnecting S, and once S has settled each of its 400 views
 * equals a fresh query.
 * The second arm runs the same on a chunk-capable connection with ~2 KiB
 * values, so a re-snapshot's QUERY_RESP is longer than a CHUNK, and W updates
 * one row after a re-snapshot is queued and before S resumes: every view must
 * end with the update. That an update never passes a re-snapshot on the wire is
 * shown by the writer test `a_held_update_is_written_after_the_last_chunk_of_its_resnapshot`.
 *
 * Environment:
 *
 * - RUST_SERVER_BINARY  — the server to launch (default `target/release/topgun-server`);
 * - LIVE_LOSS_RUNS      — number of runs (default 3);
 * - LIVE_LOSS_ARM       — `main` (default) or `base`;
 * - LIVE_LOSS_HOG_BUSY_MS / LIVE_LOSS_HOG_PERIOD_MS — the base arm's hog (8 / 10);
 * - LIVE_LOSS_OUT       — a JSONL file each run appends its record to;
 * - LIVE_LOSS_COMMIT    — the server's commit, written to the record;
 * - LIVE_LOSS_LOG_DIR   — a directory each run writes the server's stdout to.
 */

import * as child_process from 'child_process';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

import { TopGunClient, SyncState } from '@topgunbuild/client';
import { deserialize, serialize } from '@topgunbuild/core';
import WebSocket from 'ws';

import { createTestToken, MemoryStorageAdapter } from './helpers';
import { TestClient } from './helpers/test-client';
import {
  connectWithin,
  firstFrame,
  plainLines,
  sleep,
  spawnBinary,
  SpawnedBinary,
} from './helpers/two-binary';

const MAP = 'live_loss_m';
const KEYS = 4_000;
const NEEDLE_KEYS = 400;
const REMOVE_EVERY = 8;
const BATCH = 100;
const BATCH_GAP_MS = 10;
const ACK_WAIT_MS = 10_000;
const STEP_WAIT_MS = 20_000;
const LOSS_CEILING_MS = 30_000;
const STAGE_FILL_CEILING_OPS = 40_000;
// 32 MB of unstaged events, several times what a socket that is not read and
// the outbound queue hold, and below the write-behind's default key bound.
const OR_ADD_CEILING = 8_000;
const SETTLE_CEILING_MS = 60_000;
const PAD = 'x'.repeat(1_000);
const OR_MAP = 'live_loss_or';
const OR_PAD = 'o'.repeat(4_000);

const LOSS_TEXT = 'a live event owed to a subscriber was lost';
const RUNS = Number(process.env.LIVE_LOSS_RUNS ?? 3);
const ARM = process.env.LIVE_LOSS_ARM === 'base' ? 'base' : 'main';
const HOG_BUSY_MS = Number(process.env.LIVE_LOSS_HOG_BUSY_MS ?? 8);
const HOG_PERIOD_MS = Number(process.env.LIVE_LOSS_HOG_PERIOD_MS ?? 10);
const REPO_ROOT = path.resolve(__dirname, '..', '..');
const BINARY =
  process.env.RUST_SERVER_BINARY ?? path.join(REPO_ROOT, 'target', 'release', 'topgun-server');

interface Change {
  from: string;
  to: string;
  at: number;
}

interface Status {
  keys: number;
  state: string;
  changes: Change[];
  serverResults: number;
  lastServerResultAt: number | null;
  overflowResults: number;
  lastOverflowAt: number | null;
  searchResults: number;
  lastSearchResultAt: number | null;
  serverResults2: number;
}

interface Dump {
  rows: Array<[string, unknown]>;
  searchRows: string[];
}

const key = (i: number) => `k${String(i).padStart(4, '0')}`;
const isNeedle = (i: number) => i < NEEDLE_KEYS;
const value = (i: number, round: number) => ({
  round,
  key: key(i),
  text: `${isNeedle(i) ? 'needle' : 'plain'} round ${round}`,
  pad: PAD,
});

/** A canonical form of a row value, so two views compare whatever their key order. */
function canonical(v: unknown): string {
  if (Array.isArray(v)) return `[${v.map(canonical).join(',')}]`;
  if (v && typeof v === 'object') {
    const o = v as Record<string, unknown>;
    return `{${Object.keys(o)
      .sort()
      .map((k) => `${JSON.stringify(k)}:${canonical(o[k])}`)
      .join(',')}}`;
  }
  return JSON.stringify(v);
}

/** The server's timestamp of a log line, ms since the epoch. */
function lineTime(line: string): number | null {
  const m = /^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z)/.exec(line.trim());
  return m ? Date.parse(m[1]) : null;
}

class Subscriber {
  readonly proc: child_process.ChildProcess;
  status: Status | null = null;
  /** When the last status arrived: S reports every 100 ms unless its event loop is blocked. */
  statusAt: number | null = null;
  /** Every distinct `lastServerResultAt` seen, ascending. */
  readonly serverResultTimes: number[] = [];
  private readonly waiting: Array<{ type: string; resolve: (m: unknown) => void }> = [];

  constructor(port: number) {
    this.proc = child_process.fork(
      path.join(__dirname, 'helpers', 'client-subscriber-process.js'),
      [String(port), MAP],
      { stdio: ['ignore', 'inherit', 'inherit', 'ipc'] },
    );
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- IPC messages of the subscriber process
    this.proc.on('message', (message: any) => {
      if (message?.type === 'status') {
        this.status = message as Status;
        this.statusAt = Date.now();
        const at = this.status.lastServerResultAt;
        if (at !== null && this.serverResultTimes[this.serverResultTimes.length - 1] !== at) {
          this.serverResultTimes.push(at);
        }
        return;
      }
      const i = this.waiting.findIndex((w) => w.type === message?.type);
      if (i >= 0) this.waiting.splice(i, 1)[0].resolve(message);
    });
  }

  send(message: Record<string, unknown>): void {
    this.proc.send(message);
  }

  reply<T>(type: string, timeoutMs: number): Promise<T> {
    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(
        () => reject(new Error(`no ${type} from S within ${timeoutMs} ms`)),
        timeoutMs,
      );
      this.waiting.push({
        type,
        resolve: (m) => {
          clearTimeout(timer);
          resolve(m as T);
        },
      });
    });
  }

  async dump(): Promise<Dump> {
    const reply = this.reply<Dump>('rows', STEP_WAIT_MS);
    this.send({ type: 'dump' });
    return reply;
  }

  kill(): void {
    this.proc.kill('SIGKILL');
  }
}

async function until(what: string, probe: () => boolean, ceilingMs: number): Promise<void> {
  const deadline = Date.now() + ceilingMs;
  for (;;) {
    if (probe()) return;
    if (Date.now() >= deadline) throw new Error(`${what}: not within ${ceilingMs} ms`);
    await sleep(25);
  }
}

/** W: raw OP_BATCHes of at most 100 ops, each awaited, at most one per 10 ms. */
class Writer {
  readonly ledger = new Map<string, unknown>();
  ops = 0;
  /** The longest an OP_ACK took, so a missed loss tells a slow writer from a quiet server. */
  slowestAckMs = 0;
  /** OR-Map adds written, each to a key of its own. */
  orAdded = 0;
  private batchNo = 0;
  private lastSend = 0;

  constructor(private readonly raw: TestClient) {}

  async batch(
    items: Array<{ i: number; round: number } | { i: number; remove: true }>,
  ): Promise<void> {
    const ops = items.map((item, n) => {
      const id = `w-${this.batchNo}-${n}`;
      const timestamp = { millis: Date.now(), counter: n, nodeId: 'live-loss-writer' };
      if ('remove' in item) {
        return {
          id,
          mapName: MAP,
          opType: 'REMOVE',
          key: key(item.i),
          record: { value: null, timestamp },
        };
      }
      return {
        id,
        mapName: MAP,
        opType: 'PUT',
        key: key(item.i),
        record: { value: value(item.i, item.round), timestamp },
      };
    });
    await this.send(ops);
    for (const item of items) {
      if ('remove' in item) this.ledger.delete(key(item.i));
      else this.ledger.set(key(item.i), value(item.i, item.round));
    }
  }

  /** Sends one OP_BATCH and waits for the OP_ACK of its last op. */
  private async send(ops: Array<{ id: string }>): Promise<void> {
    this.batchNo += 1;
    const gap = this.lastSend + BATCH_GAP_MS - Date.now();
    if (gap > 0) await sleep(gap);
    this.raw.messages.length = 0;
    this.lastSend = Date.now();
    this.raw.send({ type: 'OP_BATCH', payload: { ops } });
    const frame = await firstFrame(this.raw, ['OP_ACK', 'OP_REJECTED', 'ERROR'], ACK_WAIT_MS);
    this.slowestAckMs = Math.max(this.slowestAckMs, Date.now() - this.lastSend);
    const lastId = ops[ops.length - 1].id;
    if (frame?.type !== 'OP_ACK' || frame.payload?.lastId !== lastId) {
      throw new Error(
        `batch ending ${lastId}: ${JSON.stringify(frame)?.slice(0, 400) ?? 'no ack within 10 s'}`,
      );
    }
    this.ops += ops.length;
  }

  /** Writes every key once with `round`, in batches. */
  async round(round: number): Promise<void> {
    for (let at = 0; at < KEYS; at += BATCH) {
      const items = [];
      for (let i = at; i < Math.min(at + BATCH, KEYS); i++) items.push({ i, round });
      await this.batch(items);
    }
  }

  /**
   * One OP_BATCH of `BATCH` OR-Map adds of `OR_MAP`, each to a key of its own.
   * Their `SERVER_EVENT`s are not staged: each goes into a query holder's
   * outbound queue or is lost.
   */
  async orAdds(): Promise<void> {
    const ops = [];
    for (let n = 0; n < BATCH; n++) {
      const timestamp = { millis: Date.now(), counter: n, nodeId: 'live-loss-writer' };
      const tag = `${timestamp.millis}:${n}:live-loss-writer`;
      ops.push({
        id: `o-${this.batchNo}-${n}`,
        mapName: OR_MAP,
        opType: 'OR_ADD',
        key: `o${this.orAdded + n}`,
        orRecord: { value: { pad: OR_PAD }, timestamp, tag },
      });
    }
    await this.send(ops);
    this.orAdded += ops.length;
  }

  async removeEveryEighth(): Promise<void> {
    const items: Array<{ i: number; remove: true }> = [];
    for (let i = 0; i < KEYS; i += REMOVE_EVERY) items.push({ i, remove: true });
    for (let at = 0; at < items.length; at += BATCH) await this.batch(items.slice(at, at + BATCH));
  }
}

function makeClient(port: number, userId: string): TopGunClient {
  const token = createTestToken(userId, ['ADMIN']);
  return new TopGunClient({
    serverUrl: `ws://localhost:${port}/ws`,
    storage: new MemoryStorageAdapter(),
    auth: { getToken: async () => token },
  });
}

/**
 * The last disconnect and the first CONNECTED after it. A disconnect is a
 * change into a state outside SYNCING and CONNECTED: a further AUTH_ACK on the
 * same socket (an older client's duplicate handshake ack) moves CONNECTED →
 * SYNCING → CONNECTED without losing the connection or its live query, so it
 * moves neither time. `changes` starts after the first CONNECTED, so with no
 * disconnect both are null.
 */
function lastReconnect(changes: Change[]): {
  disconnectAt: number | null;
  connectedAt: number | null;
} {
  let disconnectAt: number | null = null;
  let connectedAt: number | null = null;
  for (const c of changes) {
    if (c.to === SyncState.CONNECTED) {
      if (disconnectAt !== null) connectedAt ??= c.at;
    } else if (c.to !== SyncState.SYNCING) {
      disconnectAt = c.at;
      connectedAt = null;
    }
  }
  return { disconnectAt, connectedAt };
}

/**
 * Why S has not settled yet, or null once it has (main-arm conditions). `losses`
 * are the times of the server's loss lines: a loss after S's last CONNECTED has
 * cancelled that connection, whose socket closes seconds later, while S still
 * looks connected and its view, which the server no longer feeds, looks stable.
 */
function unsettled(s: Status | null, losses: number[]): string | null {
  if (!s) return 'no status from S';
  if (s.state !== SyncState.CONNECTED) return `S is ${s.state}`;
  const { disconnectAt, connectedAt } = lastReconnect(s.changes);
  if (disconnectAt !== null && (connectedAt === null || connectedAt < disconnectAt)) {
    return 'S has not reconnected after its last disconnect';
  }
  const since = connectedAt ?? 0;
  if (losses.some((t) => t >= since)) {
    return 'a loss after the last CONNECTED is not yet followed by a reconnect';
  }
  if (s.lastServerResultAt === null || s.lastServerResultAt < since) {
    return "the live query's resubscribe response has not arrived";
  }
  if (s.lastSearchResultAt === null || s.lastSearchResultAt < since) {
    return "the live search's resubscribe response has not arrived";
  }
  if (s.lastOverflowAt !== null && s.lastOverflowAt >= s.lastServerResultAt) {
    return 'an overflow resubscribe is pending (or the overflow is terminal)';
  }
  return null;
}

describe('Integration: a subscriber that loses an owed live event resyncs (TG-LIVE-003)', () => {
  let server: SpawnedBinary | null = null;
  let subscriber: Subscriber | null = null;
  const raws: TestClient[] = [];
  const clients: TopGunClient[] = [];

  afterEach(async () => {
    const stopped = server;
    // A dead S has no IPC channel, and sending to it would throw a second
    // error over the failure that explains why it died.
    if (subscriber?.proc.connected) subscriber.send({ type: 'exit' });
    await sleep(100);
    subscriber?.kill();
    subscriber = null;
    for (const raw of raws.splice(0)) raw.close();
    for (const client of clients.splice(0)) await client.close().catch(() => undefined);
    await server?.stop('SIGTERM', 10_000).catch(() => undefined);
    server = null;
    // Written after the stop, so a panic or abort at shutdown is in the log;
    // best effort, because a diagnostics write must not fail a passing run.
    if (stopped && process.env.LIVE_LOSS_LOG_DIR) {
      try {
        fs.mkdirSync(process.env.LIVE_LOSS_LOG_DIR, { recursive: true });
        const name = expect.getState().currentTestName?.replace(/[^a-z0-9]+/gi, '-') ?? 'run';
        fs.writeFileSync(path.join(process.env.LIVE_LOSS_LOG_DIR, `${name}.log`), stopped.stdout());
        fs.writeFileSync(path.join(process.env.LIVE_LOSS_LOG_DIR, `${name}.err`), stopped.stderr());
      } catch {
        // diagnostics only
      }
    }
  });

  for (let run = 1; run <= RUNS; run++) {
    test(`${ARM} arm, run ${run} of ${RUNS}`, async () => {
      if (!fs.existsSync(BINARY)) {
        throw new Error(`no server binary at ${BINARY}: build it or set RUST_SERVER_BINARY`);
      }
      // The log is read from the capture spawnBinary starts in the spawn's own
      // tick, never from a single chunk: a line can be split across chunks.
      server = await spawnBinary({ binaryPath: BINARY, label: `live-event-loss ${ARM} ${run}` });
      if (server.port === null)
        throw new Error(`the server did not start: ${server.stderr().slice(-2000)}`);
      const port = server.port;
      const log = () => plainLines(server!.stdout());
      const lossLines = () => log().filter((l) => l.includes(LOSS_TEXT));

      const s = new Subscriber(port);
      subscriber = s;
      await until(
        'S connects and holds its empty snapshot',
        () => (s.status?.serverResults ?? 0) >= 1,
        STEP_WAIT_MS,
      );
      s.send({ type: 'search', query: 'needle', limit: 1_000 });
      await until(
        'S holds its empty search result',
        () => (s.status?.searchResults ?? 0) >= 1,
        STEP_WAIT_MS,
      );
      // A live query of the OR-Map that no value matches: its snapshot stays
      // empty, but S is owed every SERVER_EVENT of the map.
      s.send({ type: 'watch2', map: OR_MAP, query2: { where: { never: true } } });
      await until(
        "S holds the OR-Map query's empty snapshot",
        () => (s.status?.serverResults2 ?? 0) >= 1,
        STEP_WAIT_MS,
      );

      const raw = await connectWithin(port, 'live-loss-writer', STEP_WAIT_MS);
      raws.push(raw);
      const w = new Writer(raw);

      const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'live-loss-'));
      const sentinel = path.join(dir, 'release');
      let round = 0;
      let unblocked: Promise<{ found: boolean }> | null = null;
      let stagedAtFirstOrAdd: number | null = null;
      if (ARM === 'main') {
        unblocked = s.reply<{ found: boolean }>('unblocked', LOSS_CEILING_MS + 30_000);
        let unblockedAt: number | null = null;
        unblocked.then(
          () => (unblockedAt = Date.now()),
          () => undefined,
        );
        s.send({ type: 'block', sentinel, maxMs: LOSS_CEILING_MS + 15_000 });
        const blockedAt = Date.now();
        // When the forced loss is not reached, the server put nothing owed to S
        // into a filling channel: S was gone, registered without subscriptions,
        // or not blocked. Read the server's view before S is released, so the
        // queue and stage are as the writes left them, then S's own view (a
        // blocked S sends no status and answers `unblocked` only once released).
        const releaseAndExplain = async (): Promise<string> => {
          const series = [
            'topgun_live_stage_entries',
            'topgun_live_stage_bytes',
            'topgun_live_stage_folds_total',
            'topgun_live_stage_dropped_total',
            'topgun_live_event_loss_disconnects_total',
            'topgun_outbound_queue_depth_max',
            'topgun_active_connections',
          ];
          const unblockedBeforeRelease = unblockedAt === null ? null : unblockedAt - blockedAt;
          // A dead or stalled server must not replace the miss message with a
          // fetch error or a test timeout.
          const values = await Promise.all(
            series.map((name) =>
              Promise.race([
                metricSum(port, name),
                sleep(3_000).then(() => 'unavailable (no answer in 3 s)'),
              ]).catch((e) => `unavailable (${e})`),
            ),
          );
          const releasedAt = Date.now();
          fs.writeFileSync(sentinel, '');
          await Promise.race([unblocked, sleep(2_000)]).catch(() => undefined);
          const since = (t: number | null) => (t === null ? null : t - blockedAt);
          const liveness = {
            exitCode: s.proc.exitCode,
            signal: s.proc.signalCode,
            ipcConnected: s.proc.connected,
            state: s.status?.state ?? null,
            lastStatusMsAfterBlock: since(s.statusAt),
            unblockedMsAfterBlock: unblockedBeforeRelease,
            unblockedMsAfterRelease: unblockedAt === null ? null : unblockedAt - releasedAt,
            changesMsAfterBlock: (s.status?.changes ?? []).map((c) => ({ ...c, at: since(c.at) })),
          };
          // Every /metrics scrape logs a `conjunct snapshot` line, so the
          // test's own polling would fill the tail and push out a warning or
          // a panic.
          const tail = (text: string, n: number) =>
            plainLines(text)
              .filter((l) => l.trim() !== '' && !l.includes('conjunct snapshot'))
              .slice(-n)
              .map((l) => `  ${l.slice(0, 400)}`)
              .join('\n');
          return (
            series.map((name, n) => `${name}=${values[n]}`).join(' ') +
            `\nS: ${JSON.stringify(liveness)}` +
            `\nserver stdout tail:\n${tail(server!.stdout(), 40)}` +
            `\nserver stderr tail:\n${tail(server!.stderr(), 10)}`
          );
        };
        await sleep(200);
        const started = Date.now();
        // LWW writes of the keys without `needle`, which owe S no search update,
        // until S's stage holds entries: the loss below cancels the connection
        // with LWW events and query updates staged, and the resync has to bring
        // them back.
        let at = NEEDLE_KEYS;
        while ((stagedAtFirstOrAdd = await metricSum(port, 'topgun_live_stage_entries')) === 0) {
          if (w.ops >= STAGE_FILL_CEILING_OPS) {
            throw new Error(
              `S's stage held no entry after ${w.ops} ops; ${await releaseAndExplain()}`,
            );
          }
          const items = [];
          for (let i = at; i < at + BATCH; i++) items.push({ i, round });
          await w.batch(items);
          at = at + BATCH >= KEYS ? NEEDLE_KEYS : at + BATCH;
        }
        const lost = () =>
          lossLines().length > 0 ||
          Date.now() - started > LOSS_CEILING_MS ||
          w.orAdded >= OR_ADD_CEILING;
        while (!lost()) await w.orAdds();
        if (lossLines().length === 0) {
          throw new Error(
            `forced loss not reached: ${w.ops} ops (${w.orAdded} OR-Map adds) in ` +
              `${Date.now() - started} ms, slowest ack ${w.slowestAckMs} ms; ` +
              (await releaseAndExplain()),
          );
        }
        // The loss is an event that found S's queue full, not one of another cause.
        expect(
          await metricSum(port, 'topgun_live_event_loss_disconnects_total', 'cause="channel_full"'),
        ).toBeGreaterThanOrEqual(1);
        expect(await metricSum(port, 'topgun_live_event_loss_disconnects_total')).toBe(
          await metricSum(port, 'topgun_live_event_loss_disconnects_total', 'cause="channel_full"'),
        );
        // Owed to S, which no longer gets any of it and still reads nothing.
        await w.round(round);
        fs.writeFileSync(sentinel, '');
        expect((await unblocked).found).toBe(true);
      } else {
        s.send({ type: 'hog', busyMs: HOG_BUSY_MS, periodMs: HOG_PERIOD_MS });
        await w.round(round);
      }
      round += 1;
      await w.round(round);
      await w.removeEveryEighth();
      if (ARM === 'base') s.send({ type: 'hog', off: true });
      const lastAck = Date.now();

      // Settle.
      const disconnected = () =>
        (s.status?.changes ?? []).some((c) => c.from === SyncState.CONNECTED);
      let dump: Dump | null = null;
      let stableFor = 0;
      for (;;) {
        const lossTimes = lossLines()
          .map(lineTime)
          .filter((t): t is number => t !== null);
        const why = ARM === 'main' || disconnected() ? unsettled(s.status, lossTimes) : null;
        if (why === null) {
          const next = await s.dump();
          if (dump && canonical(next) === canonical(dump)) stableFor += 250;
          else stableFor = 0;
          dump = next;
          const need = ARM === 'main' || disconnected() ? 1_000 : 2_000;
          if (stableFor >= need) break;
        } else {
          stableFor = 0;
        }
        if (Date.now() - lastAck > SETTLE_CEILING_MS) {
          throw new Error(
            `S did not settle within ${SETTLE_CEILING_MS} ms: ${why ?? 'its view kept changing'}; ` +
              `${lossLines().length} loss lines, last state changes ` +
              JSON.stringify((s.status?.changes ?? []).slice(-6)) +
              // An overflow-coded answer, retried and then terminal, also leaves
              // the resubscribe response missing: the counters tell the two apart.
              `; S's results ${JSON.stringify({ ...s.status, changes: undefined })}`,
          );
        }
        await sleep(250);
      }

      // A fresh query and a fresh search from a new client.
      const fresh = makeClient(port, 'live-loss-fresh');
      clients.push(fresh);
      await fresh.start();
      await until(
        'the fresh client connects',
        () => fresh.getConnectionState() === SyncState.CONNECTED,
        STEP_WAIT_MS,
      );
      const freshRows = await fresh.queryOnce(MAP, {}, { timeoutMs: STEP_WAIT_MS });
      const freshMap = new Map<string, string>();
      for (const row of freshRows) {
        const { _key, ...v } = row as Record<string, unknown>;
        freshMap.set(String(_key), canonical(v));
      }
      const freshSearch = (await fresh.search(MAP, 'needle', { limit: 1_000 }))
        .map((r) => r.key)
        .sort();

      const sMap = new Map(dump!.rows.map(([k, v]) => [k, canonical(v)]));
      const ledgerMap = new Map([...w.ledger].map(([k, v]) => [k, canonical(v)]));
      const sameMap = (a: Map<string, string>, b: Map<string, string>) =>
        a.size === b.size && [...a].every(([k, v]) => b.get(k) === v);
      const queryEqual = sameMap(sMap, freshMap);
      const freshEqualsLedger = sameMap(freshMap, ledgerMap);
      const ledgerNeedles = [...w.ledger.keys()]
        .filter((k) => Number(k.slice(1)) < NEEDLE_KEYS)
        .sort();
      const searchEqual = canonical(dump!.searchRows) === canonical(freshSearch);
      const searchEqualsLedger = canonical(dump!.searchRows) === canonical(ledgerNeedles);

      // Cycles: each loss line, the CONNECTED after it, and the first server result from then on.
      const status = s.status!;
      const losses = lossLines()
        .map(lineTime)
        .filter((t): t is number => t !== null);
      const cycles = losses.map((tLoss) => {
        const conn = status.changes.find((c) => c.to === SyncState.CONNECTED && c.at > tLoss);
        const resp = conn ? s.serverResultTimes.find((t) => t >= conn.at) : undefined;
        return {
          tLoss,
          respMinusLoss: resp !== undefined ? resp - tLoss : null,
          respMinusConn: resp !== undefined && conn ? resp - conn.at : null,
        };
      });
      const firstLoss = losses[0];
      const exercised =
        firstLoss !== undefined &&
        status.changes.some((c) => c.from === SyncState.CONNECTED && c.at > firstLoss) &&
        status.changes.some((c) => c.to === SyncState.CONNECTED && c.at > firstLoss);

      const record = {
        arm: ARM,
        run,
        commit: process.env.LIVE_LOSS_COMMIT ?? null,
        sha256: server.sha256,
        hog: ARM === 'base' ? { busyMs: HOG_BUSY_MS, periodMs: HOG_PERIOD_MS } : null,
        opsWritten: w.ops,
        orAdded: w.orAdded,
        stagedAtFirstOrAdd,
        lossesSeen: losses.length,
        cycles,
        reconnects: status.changes.filter((c) => c.to === SyncState.CONNECTED).length,
        overflows: status.overflowResults,
        sQueryKeys: sMap.size,
        freshQueryKeys: freshMap.size,
        queryEqual,
        freshEqualsLedger,
        sSearchKeys: dump!.searchRows.length,
        freshSearchKeys: freshSearch.length,
        searchEqual,
        searchEqualsLedger,
        exercised,
      };
      if (process.env.LIVE_LOSS_OUT)
        fs.appendFileSync(process.env.LIVE_LOSS_OUT, `${JSON.stringify(record)}\n`);
      process.stderr.write(
        `[live-event-loss] ${JSON.stringify({ ...record, cycles: cycles.length })}\n`,
      );
      fs.rmSync(dir, { recursive: true, force: true });

      if (ARM === 'main') {
        expect(exercised).toBe(true);
        expect(freshMap.size).toBe(KEYS - KEYS / REMOVE_EVERY);
        expect(freshEqualsLedger).toBe(true);
        expect(queryEqual).toBe(true);
        expect(freshSearch.length).toBeGreaterThan(0);
        expect(searchEqual).toBe(true);
      }
    }, 240_000);
  }
});

const STAGE_MAP = 'live_stage_m2';
const STAGE_QUERIES = 400;
const STAGE_EXTRA_WRITES = 55;
const STAGE_FILL_CEILING = 5_000;
const CHUNK_LEN = 65_536;

/** The sum of every series of `name` on the server's `/metrics`. */
async function metricSum(port: number, name: string, label?: string): Promise<number> {
  const text = await (await fetch(`http://127.0.0.1:${port}/metrics`)).text();
  let sum = 0;
  for (const line of text.split('\n')) {
    if (!line.startsWith(name)) continue;
    const rest = line.slice(name.length);
    if (rest[0] !== ' ' && rest[0] !== '{') continue;
    if (label !== undefined && !rest.startsWith(`{${label}}`)) continue;
    sum += Number(rest.slice(rest.lastIndexOf(' ') + 1));
  }
  return sum;
}

/**
 * S of the stage arms: a raw connection holding `STAGE_QUERIES` live queries of
 * `STAGE_MAP`, each over every value, that keeps every query's view the way a
 * client does — a QUERY_RESP replaces it, ENTER and UPDATE upsert, LEAVE
 * removes — in arrival order, and reassembles CHUNKs.
 */
class StageSubscriber {
  readonly views = new Map<string, Map<string, string>>();
  readonly answers = new Map<string, number>();
  errors: string[] = [];
  resnapshots = 0;
  largestResnapshot = 0;
  closed = false;
  lastFrameAt = Date.now();
  private chunks: Buffer[] = [];
  private readonly ws: WebSocket;
  private readonly heartbeat: ReturnType<typeof setInterval>;

  constructor(port: number, chunked: boolean) {
    this.ws = new WebSocket(`ws://localhost:${port}/ws${chunked ? '?tg_chunks=1' : ''}`);
    this.ws.binaryType = 'nodebuffer';
    this.ws.on('message', (data: Buffer) => this.frame(data));
    this.ws.on('close', () => {
      this.closed = true;
    });
    this.ws.on('error', () => undefined);
    this.heartbeat = setInterval(() => this.send({ type: 'PING', timestamp: Date.now() }), 5_000);
  }

  private send(message: unknown): void {
    if (this.ws.readyState === WebSocket.OPEN) this.ws.send(serialize(message));
  }

  private frame(data: Buffer): void {
    this.lastFrameAt = Date.now();
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded protocol frames
    const message = deserialize(data) as any;
    if (message.type === 'CHUNK') {
      this.chunks.push(Buffer.from(message.data));
      if (message.last) {
        const whole = Buffer.concat(this.chunks);
        this.chunks = [];
        this.handle(deserialize(whole), whole.length);
      }
      return;
    }
    this.handle(message, data.length);
  }

  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded protocol frames
  private handle(message: any, size: number): void {
    switch (message.type) {
      case 'AUTH_REQUIRED':
        this.send({ type: 'AUTH', token: createTestToken('stage-subscriber', ['ADMIN']) });
        break;
      case 'AUTH_ACK':
        for (let q = 0; q < STAGE_QUERIES; q++) {
          this.send({
            type: 'QUERY_SUB',
            payload: { queryId: `q${q}`, mapName: STAGE_MAP, query: {} },
          });
        }
        break;
      case 'QUERY_RESP': {
        const { queryId, results, code } = message.payload;
        if (code !== undefined && code !== null) {
          this.errors.push(`${queryId}: ${code}`);
          break;
        }
        const n = (this.answers.get(queryId) ?? 0) + 1;
        this.answers.set(queryId, n);
        if (n > 1) {
          this.resnapshots += 1;
          this.largestResnapshot = Math.max(this.largestResnapshot, size);
        }
        this.views.set(
          queryId,
          new Map(
            // eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded rows
            (results ?? []).map((r: any) => [r.key as string, canonical(r.value)]),
          ),
        );
        break;
      }
      case 'QUERY_UPDATE': {
        const { queryId, key: k, value: v, changeType } = message.payload;
        const view = this.views.get(queryId);
        if (!view) break;
        if (changeType === 'LEAVE') view.delete(k);
        else view.set(k, canonical(v));
        break;
      }
      default:
        break;
    }
  }

  ready(): boolean {
    return this.answers.size === STAGE_QUERIES;
  }

  pause(): void {
    this.ws.pause();
  }

  resume(): void {
    this.ws.resume();
  }

  close(): void {
    clearInterval(this.heartbeat);
    this.ws.close();
  }
}

/** W of the stage arms: one PUT per OP_BATCH, acked, with a ledger. */
class StageWriter {
  readonly ledger = new Map<string, string>();
  private n = 0;

  constructor(
    private readonly raw: TestClient,
    private readonly pad: string,
  ) {}

  async put(k: string): Promise<void> {
    const id = `sw-${this.n}`;
    const v = { n: this.n, pad: this.pad };
    this.n += 1;
    this.raw.messages.length = 0;
    this.raw.send({
      type: 'OP_BATCH',
      payload: {
        ops: [
          {
            id,
            mapName: STAGE_MAP,
            opType: 'PUT',
            key: k,
            record: { value: v, timestamp: { millis: Date.now(), counter: 0, nodeId: 'sw' } },
          },
        ],
      },
    });
    const frame = await firstFrame(this.raw, ['OP_ACK', 'OP_REJECTED', 'ERROR'], ACK_WAIT_MS);
    if (frame?.type !== 'OP_ACK' || frame.payload?.lastId !== id) {
      throw new Error(`put ${k}: ${JSON.stringify(frame)?.slice(0, 400) ?? 'no ack'}`);
    }
    this.ledger.set(k, canonical(v));
  }
}

describe('Integration: a subscriber whose stage overflows is re-snapshotted, not disconnected (TG-LIVE-004)', () => {
  let server: SpawnedBinary | null = null;
  let subscriber: StageSubscriber | null = null;
  const raws: TestClient[] = [];

  afterEach(async () => {
    subscriber?.close();
    subscriber = null;
    for (const raw of raws.splice(0)) raw.close();
    await server?.stop('SIGTERM', 10_000).catch(() => undefined);
    server = null;
  });

  for (const chunked of [false, true]) {
    const arm = chunked ? 'chunked, an update queued behind a long re-snapshot' : 'whole messages';
    test(`stage overflow re-snapshots: ${arm}`, async () => {
      if (!fs.existsSync(BINARY)) {
        throw new Error(`no server binary at ${BINARY}: build it or set RUST_SERVER_BINARY`);
      }
      server = await spawnBinary({ binaryPath: BINARY, label: `live-event-loss stage ${arm}` });
      if (server.port === null)
        throw new Error(`the server did not start: ${server.stderr().slice(-2000)}`);
      const port = server.port;

      const s = new StageSubscriber(port, chunked);
      subscriber = s;
      await until(`S holds ${STAGE_QUERIES} live queries`, () => s.ready(), STEP_WAIT_MS);
      const raw = await connectWithin(port, 'stage-writer', STEP_WAIT_MS);
      raws.push(raw);
      const w = new StageWriter(raw, chunked ? 'y'.repeat(2_000) : '');

      const lossesBefore = await metricSum(port, 'topgun_live_event_loss_disconnects_total');
      const sentBefore = await metricSum(port, 'topgun_live_resnapshots_total', 'outcome="sent"');
      s.pause();
      let i = 0;
      while ((await metricSum(port, 'topgun_live_stage_entries')) === 0) {
        if (i >= STAGE_FILL_CEILING) throw new Error('the stage never held an entry');
        await w.put(key(i));
        i += 1;
      }
      for (let extra = 0; extra < STAGE_EXTRA_WRITES; extra++) {
        await w.put(key(i));
        i += 1;
      }
      if (chunked) {
        // A re-snapshot is queued while S reads nothing.
        const deadline = Date.now() + STEP_WAIT_MS;
        while (
          (await metricSum(port, 'topgun_live_resnapshots_total', 'outcome="sent"')) <= sentBefore
        ) {
          if (Date.now() > deadline) throw new Error('no re-snapshot was queued');
          await sleep(25);
        }
        // Owed to the re-snapshotted query after its QUERY_RESP.
        await w.put(key(0));
      }
      s.resume();

      // Settle: the stage empty, every view as long as the ledger, nothing new for 1 s.
      const deadline = Date.now() + SETTLE_CEILING_MS;
      for (;;) {
        if (s.closed) {
          const causes = ['channel_full', 'encode_failed', 'fanout_failed', 'stage_overflow'];
          const counts = await Promise.all(
            causes.map((cause) =>
              metricSum(port, 'topgun_live_event_loss_disconnects_total', `cause="${cause}"`),
            ),
          );
          throw new Error(
            `S was disconnected; loss disconnects by cause: ${causes
              .map((cause, n) => `${cause}=${counts[n]}`)
              .join(', ')}`,
          );
        }
        const staged = await metricSum(port, 'topgun_live_stage_entries');
        const complete = [...s.views.values()].every((v) => v.size === w.ledger.size);
        if (staged === 0 && complete && Date.now() - s.lastFrameAt > 1_000) break;
        if (Date.now() > deadline) {
          throw new Error(
            `S did not settle: ${staged} staged, ${s.resnapshots} re-snapshots, errors ${s.errors.slice(0, 3)}`,
          );
        }
        await sleep(100);
      }

      const lossesAfter = await metricSum(port, 'topgun_live_event_loss_disconnects_total');
      const sentAfter = await metricSum(port, 'topgun_live_resnapshots_total', 'outcome="sent"');
      raw.messages.length = 0;
      raw.send({
        type: 'QUERY_SUB',
        payload: { queryId: 'fresh', mapName: STAGE_MAP, query: {}, snapshotOnly: true },
      });
      const fresh = await firstFrame(raw, ['QUERY_RESP'], STEP_WAIT_MS);
      const freshMap = new Map<string, string>(
        // eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded rows
        (fresh?.payload?.results ?? []).map((r: any) => [r.key as string, canonical(r.value)]),
      );
      const same = (a: Map<string, string>, b: Map<string, string>) =>
        a.size === b.size && [...a].every(([k, v]) => b.get(k) === v);
      const mismatched = [...s.views].filter(([, view]) => !same(view, freshMap)).map(([q]) => q);
      process.stderr.write(
        `[live-event-loss stage] ${JSON.stringify({
          arm,
          writes: i,
          resnapshotsSent: sentAfter - sentBefore,
          resnapshotsSeen: s.resnapshots,
          largestResnapshot: s.largestResnapshot,
          losses: lossesAfter - lossesBefore,
          mismatched: mismatched.length,
          errors: s.errors.length,
        })}\n`,
      );

      expect(s.closed).toBe(false);
      expect(lossesAfter).toBe(lossesBefore);
      expect(sentAfter).toBeGreaterThan(sentBefore);
      expect(s.errors).toEqual([]);
      expect(same(freshMap, w.ledger)).toBe(true);
      expect(mismatched).toEqual([]);
      if (chunked) expect(s.largestResnapshot).toBeGreaterThan(CHUNK_LEN);
    }, 240_000);
  }
});
