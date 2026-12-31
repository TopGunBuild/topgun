import { randomUUID, webcrypto } from 'crypto';
import { TextEncoder as NodeTextEncoder } from 'util';
import { deserialize, serialize } from '@topgunbuild/core';
import type { IStorageAdapter } from '@topgunbuild/client';

// What a browser has and the browser-like test environment lacks. The client reads it when it
// loads, so this file is imported before the client.
if (!('TextEncoder' in globalThis)) {
  Object.defineProperty(globalThis, 'TextEncoder', { value: NodeTextEncoder });
}
if (typeof globalThis.crypto?.randomUUID !== 'function') {
  const getRandomValues = webcrypto.getRandomValues.bind(webcrypto);
  Object.defineProperty(globalThis, 'crypto', { value: { randomUUID, getRandomValues } });
}

/* eslint-disable @typescript-eslint/no-explicit-any -- frames of every type, read field by field */
/** The client's socket; the tests play its other end. */
export class FakeSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSED = 3;
  static last: FakeSocket;
  /** While set, no connection opens. */
  static down = false;
  static frames: any[] = [];

  readyState = FakeSocket.CONNECTING;
  binaryType = 'blob';
  onopen?: () => void;
  onmessage?: (event: { data: ArrayBuffer }) => void;
  onclose?: (event: { code: number; reason: string }) => void;

  constructor(readonly url: string) {
    FakeSocket.last = this;
    setTimeout(() => {
      if (FakeSocket.down) return this.close();
      this.readyState = FakeSocket.OPEN;
      this.onopen?.();
    }, 1);
  }

  send(data: Uint8Array): void {
    const frame = deserialize<any>(data);
    FakeSocket.frames.push(frame);
    if (frame.type === 'DEVICE_HELLO') {
      setTimeout(() => this.say({ type: 'DEVICE_ACK', deviceId: 'device' }), 1);
    }
    if (frame.type === 'PING') this.say({ ...frame, type: 'PONG', serverTime: frame.timestamp });
  }

  close(): void {
    if (this.readyState === FakeSocket.CLOSED) return;
    this.readyState = FakeSocket.CLOSED;
    this.onclose?.({ code: 1006, reason: '' });
  }

  say(message: unknown): void {
    this.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
  }
}
(globalThis as any).WebSocket = FakeSocket;

/** A storage that keeps nothing. */
export function emptyStorage(): IStorageAdapter {
  const none = async () => undefined;
  const empty = async () => [];
  return {
    ...{ initialize: none, close: none, get: none, put: none, remove: none, getMeta: none },
    ...{ setMeta: none, batchPut: none, markOpsSynced: none, deleteOp: none },
    ...{ appendOpLog: async () => 1, commitWrite: async () => 1 },
    ...{ getPendingOps: empty, getAllKeys: empty, getAllMetaKeys: empty },
  } as IStorageAdapter;
}
