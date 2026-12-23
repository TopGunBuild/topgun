/**
 * The server's end of a client's WebSocket, scripted: it ends a connection on a message
 * above 2 MiB as the real one does, and may apply the frames it holds in the reverse of
 * their arrival.
 */
import { deserialize, serialize } from '@topgunbuild/core';
import type { OpLogEntry } from '../../SyncEngine';

const KIB = 1024;
export const MESSAGE_LIMIT = 2 * KIB * KIB;

// eslint-disable-next-line @typescript-eslint/no-explicit-any -- decoded frames are read field by field
export type Message = any;
/** What the server does with a frame of ops. */
export type Verdict = 'apply' | 'error' | { retryable: string };

export interface Frame {
  at: number;
  bytes: number;
  data: Uint8Array;
  ids: string[];
  ops: OpLogEntry[];
  socket: Socket;
  answered: boolean;
}

export class Server {
  readonly sockets: Socket[] = [];
  readonly frames: Frame[] = [];
  readonly messages: Message[] = [];
  /** The value of each LWW key, by map and key; a removed key has none. */
  readonly state = new Map<string, unknown>();
  /** ORMAP_PUSH_DIFF records the server holds, by key and tag. */
  readonly records = new Map<string, Set<string>>();
  /** At each new frame, how many had no answer and were first sent less than 30 s ago. */
  private readonly open: number[] = [];
  latency = 1;
  /** While set, no connection opens. */
  down = false;
  /** While set, frames wait for `release()`. */
  held = false;
  reversed = false;
  verdict: (frame: Frame) => Verdict = () => 'apply';
  private waiting: Frame[] = [];
  readonly applied = new Set<string>();
  private readonly firstSent = new Map<string, number>();

  receive(socket: Socket, data: Uint8Array): void {
    if (data.length > MESSAGE_LIMIT) {
      setTimeout(() => socket.end(), 0);
      return;
    }
    const message = deserialize<Message>(data);
    this.messages.push(message);
    if (message.type === 'AUTH') setTimeout(() => socket.say({ type: 'AUTH_ACK' }), 0);
    if (message.type === 'PING') {
      socket.say({ type: 'PONG', timestamp: message.timestamp, serverTime: Date.now() });
    }
    if (message.type === 'QUERY_SUB') {
      const { queryId } = message.payload;
      setTimeout(() => socket.say({ type: 'QUERY_RESP', payload: { queryId, results: [] } }), 0);
    }
    if (message.type !== 'OP_BATCH' || message.payload.ops.length === 0) return;

    const ops: OpLogEntry[] = message.payload.ops;
    const ids = ops.map((op) => op.id);
    const at = performance.now();
    const frame = { at, bytes: data.length, data, ids, ops, socket, answered: false };
    this.frames.push(frame);
    this.waiting.push(frame);
    const id = ids[ids.length - 1];
    if (!this.firstSent.has(id)) {
      this.firstSent.set(id, at);
      const open = new Set(
        this.frames
          .filter((f) => !f.answered)
          .map((f) => f.ids[f.ids.length - 1])
          .filter((last) => at - this.firstSent.get(last)! < 30_000),
      );
      this.open.push(open.size);
    }
    if (!this.held) setTimeout(() => this.release(), this.latency);
  }

  /** The most frames open at once while ops were left to cut: what is left at the end goes whole. */
  mostOpen(framesAtOnce = 1): number {
    return Math.max(...this.open.slice(0, -framesAtOnce));
  }

  /** Answers what waits; reversed, the frame that came last is applied first. */
  release(which: (frame: Frame) => boolean = () => true): void {
    // Slow answers go one by one, each its latency after its frame.
    const due = this.waiting.filter(
      (f) => which(f) && (this.held || performance.now() - f.at >= this.latency),
    );
    this.waiting = this.waiting.filter((frame) => !due.includes(frame));
    for (const frame of this.reversed ? due.reverse() : due) this.answer(frame);
  }

  /** Applies the frame and answers it. */
  answer(frame: Frame): void {
    const verdict = this.verdict(frame);
    if (verdict === 'error') {
      frame.socket.say({ type: 'ERROR', payload: { code: 429, message: 'rate limit exceeded' } });
      return;
    }
    const refused = typeof verdict === 'object' ? verdict.retryable : undefined;
    const taken = frame.ops.filter((op) => op.id !== refused);
    for (const op of taken) {
      const mark = `${op.opOrigin}/${op.id}`;
      if (this.applied.has(mark)) continue;
      this.applied.add(mark);
      const slot = `${op.mapName}/${op.key}`;
      if (op.opType === 'PUT') this.state.set(slot, op.record?.value);
      if (op.opType === 'REMOVE') this.state.delete(slot);
    }
    if (refused !== undefined) {
      frame.socket.say({
        type: 'OP_REJECTED',
        payload: { opId: refused, reason: 'later', code: 500, permanent: false },
      });
    }
    if (taken.length === 0) return;
    frame.answered = true;
    const lastId = taken[taken.length - 1].id;
    frame.socket.say({
      type: 'OP_ACK',
      payload: {
        lastId,
        achievedLevel: 'APPLIED',
        ...(refused !== undefined && {
          results: taken.map(({ id }) => ({ opId: id, success: true, achievedLevel: 'APPLIED' })),
        }),
      },
    });
  }

  /** The keys of each frame of ops, in the order they came. */
  keys(from = 0): string[][] {
    return this.frames.slice(from).map((frame) => frame.ops.map((op) => op.key));
  }
}

let server: Server;

/** The server that every connection opened from now on ends in. */
export function startServer(): Server {
  server = new Server();
  return server;
}

/** The server's end of one connection. */
export class Socket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSED = 3;

  readyState = Socket.CONNECTING;
  binaryType = 'blob';
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: ArrayBuffer }) => void) | null = null;
  onclose: ((event: { code: number }) => void) | null = null;
  onerror: ((error: unknown) => void) | null = null;

  constructor(readonly url: string) {
    server.sockets.push(this);
    setTimeout(() => {
      if (this.readyState !== Socket.CONNECTING) return;
      if (server.down) return this.end();
      this.readyState = Socket.OPEN;
      this.onopen?.();
    }, 0);
  }

  send(data: Uint8Array): void {
    if (this.readyState === Socket.OPEN) server.receive(this, data);
  }

  say(message: unknown): void {
    if (this.readyState !== Socket.OPEN) return;
    this.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
  }

  close(): void {
    this.readyState = Socket.CLOSED;
  }

  /** The connection is lost. */
  end(): void {
    if (this.readyState === Socket.CLOSED) return;
    this.readyState = Socket.CLOSED;
    this.onclose?.({ code: 1006 });
  }
}
