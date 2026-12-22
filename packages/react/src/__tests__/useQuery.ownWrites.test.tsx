/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, render, screen } from '@testing-library/react';
import { randomUUID } from 'crypto';
import React from 'react';
import { TextEncoder as NodeTextEncoder } from 'util';
import { TopGunClient } from '@topgunbuild/client';
import type { IStorageAdapter, StorageMutation } from '@topgunbuild/client';
import { useQuery } from '../hooks/useQuery';
import { TopGunProvider } from '../TopGunProvider';

/**
 * A component sees the writes its own client makes without a server
 * (TG-LIVE-008): over a real client that never connects, because the row comes
 * from the client's query, which a mocked `client.query` would not have.
 */

// The browser-like test environment lacks two globals the client relies on.
if (typeof globalThis.TextEncoder === 'undefined') {
  (globalThis as any).TextEncoder = NodeTextEncoder;
}
if (typeof (globalThis as any).crypto?.randomUUID !== 'function') {
  Object.defineProperty(globalThis, 'crypto', { value: { randomUUID }, configurable: true });
}

function memoryStorage(): IStorageAdapter {
  const stored = { value: { text: 'stored' }, timestamp: { millis: 1, counter: 0, nodeId: 'n' } };
  const kv = new Map<string, unknown>([['todos:z', stored]]);
  let lastId = 0;
  return {
    initialize: async () => {},
    close: async () => {},
    get: async (key: string) => kv.get(key),
    put: async (key: string, value: unknown) => void kv.set(key, value),
    remove: async (key: string) => void kv.delete(key),
    getMeta: async () => undefined,
    setMeta: async () => {},
    batchPut: async () => {},
    appendOpLog: async () => ++lastId,
    getPendingOps: async () => [],
    deleteOp: async () => {},
    commitWrite: async (mutations: StorageMutation[]) => {
      for (const m of mutations) {
        if (m.store === 'kv' && m.type === 'put') kv.set(m.key, m.value);
      }
      return ++lastId;
    },
    getAllKeys: async () => [...kv.keys()],
    getAllMetaKeys: async () => [],
  };
}

interface Todo {
  text: string;
}

function Todos() {
  const { data, loading } = useQuery<Todo>('todos', {});
  return <output>{loading ? 'loading' : data.map((todo) => todo.text).join(',')}</output>;
}

const turn = () => act(() => new Promise<void>((resolve) => setTimeout(resolve, 0)));

describe('useQuery and the writes of its own client', () => {
  let client: TopGunClient;
  beforeEach(() => {
    client = new TopGunClient({ storage: memoryStorage() });
  });
  afterEach(() => client.close());

  it('re-renders with an own set and an own remove, never connected', async () => {
    render(
      <TopGunProvider client={client}>
        <Todos />
      </TopGunProvider>,
    );
    const shown = () => screen.getByRole('status').textContent;
    await turn();
    expect(shown()).toBe('stored');

    const todos = client.getMap<string, Todo>('todos');
    todos.set('a', { text: 'buy milk' });
    await turn();
    expect(shown()).toBe('buy milk,stored');

    todos.set('b', { text: 'call home' });
    todos.remove('a');
    await turn();
    expect(shown()).toBe('call home,stored');
  });
});
