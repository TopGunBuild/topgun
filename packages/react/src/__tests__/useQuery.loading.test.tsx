/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, render } from '@testing-library/react';
import React from 'react';
import { emptyStorage, FakeSocket } from './helpers/fakeServer';
import type { IStorageAdapter, QueryFilter, TopGunClient } from '@topgunbuild/client';

/**
 * What each render of `useQuery` returns, `loading` above all, over the real client and its real handles; only the socket is a fake,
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

  it('does not end with an own write alone while the device is still being read', async () => {
    await client.close();
    let read!: (keys: string[]) => void;
    // One for all who read: the map reads its keys too.
    const keys = new Promise<string[]>((resolve) => (read = resolve));
    connect(ONLINE, {
      getAllKeys: () => keys,
      get: async (key) => (key.startsWith('todos:') ? { value: { n: 1 } } : undefined),
    });
    await pass(50);
    mount();
    client.getMap('todos').set('mine', { n: 1 });
    await pass(100);
    // Its sync state renders the component, and the row is there for every render.
    act(() => client.getMap('todos').set('mine', { n: 2 }));
    await pass(100);
    expect(renders.every(([, loading]) => loading)).toBe(true);
    await act(async () => read(['todos:s1', 'todos:s2']));
    await pass(10);
    expect(last()).toEqual(['mine,s1,s2', false, undefined]);
    for (const [shown, loading] of renders) expect(loading).toBe(shown !== 'mine,s1,s2');
  });

  it("ends with the server's rows, however long the device is read", async () => {
    await client.close();
    connect(ONLINE, { getAllKeys: () => new Promise(() => {}) });
    await pass(50);
    mount();
    await pass(10);
    answer(['a']);
    expect(last()).toEqual(['a', false, undefined]);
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

describe('what a render returns belongs to its client and filter', () => {
  type Returned = ReturnType<typeof useQuery>;
  const EMPTY = {
    ...{ data: [], loading: true, error: null, changes: [], lastChange: null },
    ...{ hasMore: false, nextCursor: undefined, cursorStatus: 'none', syncState: new Map() },
  };
  let returned: Returned[];
  let show: (n: number) => void;
  const now = () => returned[returned.length - 1];
  const pages = () => FakeSocket.frames.filter((f) => f.payload?.snapshotOnly).length;

  /** Has something in every field: a row and a next page of the server, and an own write. */
  const fill = async (n: number) => {
    await pass(10);
    const { queryId } = FakeSocket.frames.filter((f) => f.type === 'QUERY_SUB').pop().payload;
    const page = { nextCursor: `after ${n}`, hasMore: true, cursorStatus: 'valid' };
    const results = [{ key: `row of ${n}`, value: { n } }];
    act(() => FakeSocket.last.say({ type: 'QUERY_RESP', payload: { queryId, results, ...page } }));
    client.getMap('todos').set(`own of ${n}`, { n });
    await pass(10);
    expect(now().data).toHaveLength(2);
    expect(now()).toMatchObject({ ...page, lastChange: { key: `own of ${n}` } });
    expect(now().changes.map((change) => change.key)).toEqual([`row of ${n}`, `own of ${n}`]);
    expect(now().syncState.get(`own of ${n}`)).toBe('pending');
  };

  beforeEach(async () => {
    connect(ONLINE);
    await pass(50);
    returned = [];
    const View = ({ n }: { n: number }) => {
      returned.push(useQuery('todos', { where: { n }, sort: { n: 'asc' }, limit: 5 }));
      return null;
    };
    const tree = (n: number) => (
      <TopGunProvider client={client}>
        <View n={n} />
      </TopGunProvider>
    );
    const root = render(tree(1));
    show = (n) => {
      returned = [];
      root.rerender(tree(n));
    };
    await fill(1);
  });

  it.each(['client', 'filter'])('in every render after another %s', async (changed) => {
    const before = client;
    if (changed === 'client') {
      connect(ONLINE);
      await pass(50);
    }
    show(changed === 'client' ? 1 : 2);
    await pass(10);
    expect(returned.length).toBeGreaterThan(0);
    for (const seen of returned) expect(seen).toMatchObject(EMPTY);
    if (before !== client) await before.close();
  });

  it('so its functions do nothing to the query that came after it', async () => {
    const old = now();
    show(2);
    await fill(2);
    const [shown, asked] = [now(), pages()];
    act(() => {
      old.clearChanges();
      void old.loadMore();
    });
    expect(now()).toBe(shown);
    expect(pages()).toBe(asked);

    act(() => shown.clearChanges());
    expect(now()).toMatchObject({ changes: [], lastChange: null });
    act(() => void shown.loadMore());
    expect(pages()).toBe(asked + 1);
  });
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
