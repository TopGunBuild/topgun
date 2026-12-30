/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, render } from '@testing-library/react';
import React from 'react';
import { emptyStorage, FakeSocket } from './helpers/fakeServer';
import type { IStorageAdapter, QueryFilter, TopGunClient } from '@topgunbuild/client';

/**
 * `loading` of `useQuery` over the real client and its real handles; only the socket is a fake,
 * whose other end the tests play. Every render is recorded.
 */

const { TopGunClient: Client } =
  jest.requireActual<typeof import('@topgunbuild/client')>('@topgunbuild/client');
const { TopGunProvider, useQuery } = jest.requireActual<typeof import('../index')>('../index');

const ONLINE = { serverUrl: 'ws://fake/ws' };
const WAITING = ['', true, undefined];
const NOTHING = ['', false, undefined];

let client: TopGunClient;
let renders: unknown[][];
const last = () => renders[renders.length - 1];

const pass = (ms: number) =>
  act(async () => {
    await jest.advanceTimersByTimeAsync(ms);
  });

const connect = (to: { serverUrl?: string }, storage: Partial<IStorageAdapter> = {}) => {
  client = new Client({ ...to, storage: { ...emptyStorage(), ...storage } });
};

/** Mounts a component with the query; `show` gives it another filter. */
function mount(filter?: QueryFilter, strict = false) {
  const View = ({ query }: { query?: QueryFilter }) => {
    const { data, loading, error } = useQuery('todos', query);
    renders.push([data.map((row) => row._key).join(), loading, error?.message]);
    return null;
  };
  const tree = (query?: QueryFilter) => {
    const view = (
      <TopGunProvider client={client}>
        <View query={query} />
      </TopGunProvider>
    );
    return strict ? <React.StrictMode>{view}</React.StrictMode> : view;
  };
  const root = render(tree(filter));
  return (query: QueryFilter) => {
    renders = [];
    root.rerender(tree(query));
  };
}

/** Answers the last query the client sent. */
const answer = (keys: string[], error?: string) =>
  act(() => {
    const { queryId } = FakeSocket.frames.filter((f) => f.type === 'QUERY_SUB').pop().payload;
    const results = keys.map((key) => ({ key, value: { n: 1 } }));
    FakeSocket.last.say({ type: 'QUERY_RESP', payload: { queryId, results, error } });
  });

const expectOnly = (seen: unknown[]) => {
  expect(renders.length).toBeGreaterThan(0);
  for (const shown of renders) expect(shown).toEqual(seen);
};

beforeEach(() => {
  jest.useFakeTimers();
  FakeSocket.down = false;
  FakeSocket.frames = [];
  renders = [];
});

afterEach(async () => {
  await client.close();
  jest.useRealTimers();
});

describe('connected', () => {
  beforeEach(async () => {
    connect(ONLINE);
    await pass(50);
    expect(client.getConnectionState()).toBe('CONNECTED');
  });

  it('is true until the server says that the map is empty, and false then', async () => {
    mount();
    await pass(60_000);
    expectOnly(WAITING);
    answer([]);
    expect(last()).toEqual(NOTHING);
  });

  it('ends in the render that shows the rows', async () => {
    mount();
    await pass(10);
    answer(['a']);
    expect(renders).toContainEqual(['a', false, undefined]);
    for (const [keys, loading] of renders) expect(loading).toBe(keys === '');
  });

  it('ends with an own write, and does not come back when the server refuses it', async () => {
    mount();
    await pass(10);
    client.getMap('todos').set('mine', { n: 1 });
    await pass(10);
    expect(last()).toEqual(['mine', false, undefined]);
    expect(renders).not.toContainEqual(NOTHING);
    const { id } = FakeSocket.frames.find((f) => f.payload?.ops?.length > 0).payload.ops[0];
    act(() =>
      FakeSocket.last.say({
        type: 'OP_REJECTED',
        payload: { opId: id, reason: 'forbidden', permanent: true },
      }),
    );
    await pass(10);
    expect(last()).toEqual(NOTHING);
  });

  it('ends in the render that shows an error, and does not come back when it clears', async () => {
    mount();
    await pass(10);
    answer([], 'refused');
    expect(last()).toEqual(['', false, expect.stringContaining('refused')]);
    for (const [, loading, error] of renders) expect(loading).toBe(error === undefined);

    renders = [];
    act(() => FakeSocket.last.close());
    await pass(5_000);
    answer([]);
    expect(last()).toEqual(NOTHING);
    expect(renders.every(([, loading]) => loading === false)).toBe(true);
  });

  it('ends in the render that shows the stored rows, before the server answers', async () => {
    await client.close();
    connect(ONLINE, {
      getAllKeys: async () => ['todos:stored'],
      get: async (key) => (key === 'todos:stored' ? { value: { n: 1 } } : undefined),
    });
    await pass(50);
    mount();
    await pass(1_000);
    expect(last()).toEqual(['stored', false, undefined]);
    for (const [keys, loading] of renders) expect(loading).toBe(keys === '');
  });

  it('ends when the connection is lost, and does not come back with the next one', async () => {
    mount();
    await pass(10);
    expectOnly(WAITING);
    act(() => FakeSocket.last.close());
    expect(last()).toEqual(NOTHING);

    renders = [];
    FakeSocket.frames = [];
    await pass(5_000);
    expect(client.getConnectionState()).toBe('CONNECTED');
    expect(FakeSocket.frames.some((f) => f.type === 'QUERY_SUB')).toBe(true);
    expect(renders.every(([, loading]) => loading === false)).toBe(true);
  });

  it('is true again for another filter', async () => {
    const show = mount({ where: { n: 1 } });
    await pass(10);
    answer(['a']);
    show({ where: { n: 2 } });
    expectOnly(WAITING);
    await pass(10);
    answer([]);
    expect(last()).toEqual(NOTHING);
  });

  it('shows no error of the filter before', async () => {
    const show = mount({ where: { n: 1 } });
    await pass(10);
    answer([], 'refused');
    show({ where: { n: 2 } });
    expectOnly(WAITING);
  });

  it('works under StrictMode, which mounts twice', async () => {
    mount(undefined, true);
    await pass(10);
    expectOnly(WAITING);
    answer([]);
    expect(last()).toEqual(NOTHING);
  });

  it.each(['after', 'just before'])(
    'is true until the answer for a page mounted %s a login',
    async (when) => {
      act(() => {
        if (when === 'after') client.setAuthToken('user');
        mount();
        if (when !== 'after') client.setAuthToken('user');
      });
      FakeSocket.frames = [];
      await pass(2_000);
      act(() => FakeSocket.last.say({ type: 'AUTH_ACK' }));
      expect(client.getConnectionState()).toBe('CONNECTED');
      expectOnly(WAITING);
      answer([]);
      expect(last()).toEqual(NOTHING);
    },
  );
});

describe('nobody to ask', () => {
  const broken = async () => {
    throw new Error('no disk');
  };
  const cursor = { sort: { n: 'asc' }, limit: 1, cursor: 'next' } as QueryFilter;

  it.each<[string, Partial<IStorageAdapter>, QueryFilter | undefined]>([
    ['an empty map', {}, undefined],
    ['a storage that does not open', { initialize: broken }, undefined],
    ['a storage that cannot be read', { getAllKeys: broken }, undefined],
    ['a query only the server can answer', {}, cursor],
  ])('ends once the device was read: %s', async (_, storage, filter) => {
    connect({}, storage);
    act(() => void mount(filter));
    expect(renders[0]).toEqual(WAITING);
    await pass(50);
    expect(last()).toEqual(NOTHING);
  });

  it('does not end before the device was read', async () => {
    let read!: (keys: string[]) => void;
    connect(
      {},
      {
        getAllKeys: () => new Promise((resolve) => (read = resolve)),
        get: async () => ({ value: { n: 1 } }),
      },
    );
    mount();
    await pass(1_000);
    expectOnly(WAITING);
    await act(async () => read(['todos:stored']));
    expect(last()).toEqual(['stored', false, undefined]);
    expect(renders).not.toContainEqual(NOTHING);
  });

  it.each<[string, Partial<IStorageAdapter>, QueryFilter | undefined]>([
    ['an empty map', {}, undefined],
    ['a query only the server can answer', {}, cursor],
  ])('ends when the first attempt fails: %s', async (_, storage, filter) => {
    FakeSocket.down = true;
    connect(ONLINE, storage);
    await act(async () => void mount(filter));
    expect(client.getConnectionState()).toBe('CONNECTING');
    expectOnly(WAITING);
    await pass(50);
    expect(client.getConnectionState()).toBe('DISCONNECTED');
    expect(last()).toEqual(NOTHING);
  });
});

it('ends with the first list of a client that does not tell its connection', () => {
  let tell!: (rows: unknown[]) => void;
  const query = () => ({
    subscribe: (listener: typeof tell) => {
      tell = listener;
      return () => {};
    },
    onDelta: () => () => {},
  });
  client = { query, close: async () => {} } as unknown as TopGunClient;
  mount();
  expectOnly(WAITING);
  act(() => tell([]));
  expect(last()).toEqual(NOTHING);
});
