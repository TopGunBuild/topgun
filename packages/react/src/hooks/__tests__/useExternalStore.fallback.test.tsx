/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, render } from '@testing-library/react';
import React from 'react';
import { emptyStorage } from '../../__tests__/helpers/fakeServer';
import type { TopGunClient } from '@topgunbuild/client';

/** What the hooks do on React 16 and 17, which have no `useSyncExternalStore`. */
jest.mock('react', () => ({
  ...jest.requireActual<typeof React>('react'),
  useSyncExternalStore: undefined,
}));

const { useExternalStore, useLocalStore, useMapVersion } = jest.requireActual<
  typeof import('../internal/useExternalStore')
>('../internal/useExternalStore');
const { TopGunProvider, useQuery } =
  jest.requireActual<typeof import('../../index')>('../../index');
const { TopGunClient: Client } =
  jest.requireActual<typeof import('@topgunbuild/client')>('@topgunbuild/client');

it('runs without useSyncExternalStore', () => {
  expect(React.useSyncExternalStore).toBeUndefined();
});

/** A store with one value, and whoever listens to it. */
function storeOf(value: string) {
  const listeners = new Set<() => void>();
  const store = {
    value,
    listeners,
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    get: () => store.value,
    set: (next: string) => {
      store.value = next;
      for (const listener of listeners) listener();
    },
  };
  return store;
}

describe('the store of a render', () => {
  let seen: string[];
  const Reader = ({ store }: { store: ReturnType<typeof storeOf> }) => {
    seen.push(useExternalStore(store.subscribe, store.get));
    return null;
  };
  beforeEach(() => {
    seen = [];
  });

  it('is the one that render was given, never the one before', () => {
    const [one, two] = [storeOf('one'), storeOf('two')];
    const { rerender } = render(<Reader store={one} />);
    seen = [];
    rerender(<Reader store={two} />);
    expect(new Set(seen)).toEqual(new Set(['two']));
    expect(one.listeners.size).toBe(0);
    act(() => two.set('two, changed'));
    expect(seen.pop()).toBe('two, changed');
  });

  it('is rendered again when it changed before the subscription', () => {
    const store = storeOf('a');
    // Its effect runs before that of the reader, whose store it changes.
    const Early = () => {
      React.useEffect(() => store.set('b'), []);
      return null;
    };
    render(
      <>
        <Early />
        <Reader store={store} />
      </>,
    );
    expect(seen).toEqual(['a', 'b']);
  });

  it('is still heard when it changed and went back before the subscription', () => {
    const store = storeOf('a');
    const Early = () => {
      React.useEffect(() => {
        store.set('b');
        store.set('a');
      }, []);
      return null;
    };
    render(
      <>
        <Early />
        <Reader store={store} />
      </>,
    );
    expect(seen).toEqual(['a']);
    act(() => store.set('b'));
    expect(seen).toEqual(['a', 'b']);
  });

  it('is read anew for another key, with the same subscription', () => {
    const { subscribe, set } = storeOf('');
    const Key = ({ name }: { name: string }) => {
      seen.push(useExternalStore(subscribe, () => `value of ${name}`));
      return null;
    };
    const { rerender } = render(<Key name="one" />);
    seen = [];
    rerender(<Key name="two" />);
    expect(new Set(seen)).toEqual(new Set(['value of two']));
    const renders = seen.length;
    act(() => set('of no matter'));
    expect(seen).toHaveLength(renders);
  });

  it('is compared with what was rendered last, also when it goes back', () => {
    const store = storeOf('a');
    const { rerender } = render(<Reader store={store} />);
    // Changed without a word, and seen by a render that had another reason.
    store.value = 'b';
    rerender(<Reader store={store} />);
    act(() => store.set('a'));
    expect(seen).toEqual(['a', 'b', 'a']);
  });

  it('is not rendered again while it stays the same', () => {
    const store = storeOf('a');
    render(<Reader store={store} />);
    act(() => store.set('a'));
    act(() => {
      store.set('b');
      store.set('a');
    });
    expect(new Set(seen)).toEqual(new Set(['a']));
    expect(seen.length).toBeLessThanOrEqual(2);
  });

  it('is not heard after the component is gone, also by a store that still calls', () => {
    const store = storeOf('a');
    let late!: () => void;
    const subscribe = (listener: () => void) => {
      late = listener;
      return () => {};
    };
    const Late = () => {
      seen.push(useExternalStore(subscribe, store.get));
      return null;
    };
    const errors = jest.spyOn(console, 'error').mockImplementation(() => {});
    const reads = jest.spyOn(store, 'get');
    const { unmount } = render(<Late />);
    unmount();
    reads.mockClear();
    store.value = 'b';
    act(() => late());
    expect(reads).not.toHaveBeenCalled();
    expect(errors).not.toHaveBeenCalled();
    errors.mockRestore();
  });
});

it.each([
  ['has no tree', {}],
  ['has a mock that returns none', { getMerkleTree: () => undefined }],
])(
  'useLocalStore and useMapVersion render again on every change of a map that %s',
  (_name, own) => {
    // As a test's own map may be: only its notifications tell of a change.
    const store = storeOf('a');
    const map = { ...own, subscribe: store.subscribe } as unknown as Parameters<
      typeof useMapVersion
    >[0];
    const local = { current: 'a' };
    let notify!: () => void;
    let seen: unknown[] = [];
    const Reader = () => {
      const [value, tell] = useLocalStore(React.useCallback(() => local.current, []));
      notify = tell;
      useMapVersion(map);
      seen = [value, store.value];
      return null;
    };
    render(<Reader />);
    expect(seen).toEqual(['a', 'a']);
    act(() => {
      local.current = 'b';
      notify();
    });
    expect(seen).toEqual(['b', 'a']);
    for (const value of ['b', 'a']) {
      act(() => store.set(value));
      expect(seen).toEqual(['b', value]);
    }
  },
);

it('useQuery shows no row of the client or of the filter before', async () => {
  const clients: TopGunClient[] = [];
  const clientOf = (n: number) => {
    const storage = {
      ...emptyStorage(),
      getAllKeys: async () => [`todos:row of ${n}`],
      get: async (key: string) => (key.startsWith('todos:') ? { value: { n } } : undefined),
    };
    clients.push(new Client({ storage }));
    return clients[n];
  };
  let seen: string[] = [];
  const Todos = ({ n }: { n: number }) => {
    const { data, loading } = useQuery('todos', { where: { n } });
    seen.push(loading ? 'loading' : data.map((row) => row._key).join() || 'nothing');
    return null;
  };
  const tree = (client: TopGunClient, n: number) => (
    <TopGunProvider client={client}>
      <Todos n={n} />
    </TopGunProvider>
  );
  const settle = () => act(() => new Promise<void>((resolve) => setTimeout(resolve, 20)));

  const [guest, user] = [clientOf(0), clientOf(1)];
  const { rerender, unmount } = render(tree(guest, 0));
  await settle();
  expect(seen.pop()).toBe('row of 0');

  for (const [client, n, end] of [
    [guest, 1, 'nothing'],
    [user, 1, 'row of 1'],
  ] as const) {
    seen = [];
    rerender(tree(client, n));
    await settle();
    expect(seen[0]).toBe('loading');
    expect([...new Set(seen)]).toEqual(['loading', end]);
  }
  unmount();
  await Promise.all(clients.map((client) => client.close()));
});

it('useQuery ends loading in the render that shows the rows, also where each change renders at once', async () => {
  const environment = globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean };
  const storage = {
    ...emptyStorage(),
    getAllKeys: async () => ['todos:stored'],
    get: async () => ({ value: { n: 1 } }),
  };
  const client = new Client({ storage });
  const seen: string[] = [];
  const Todos = () => {
    const { data, loading } = useQuery('todos');
    seen.push(`${data.length} ${loading}`);
    return null;
  };
  const warnings = jest.spyOn(console, 'error').mockImplementation(() => {});
  const { unmount } = render(
    <TopGunProvider client={client}>
      <Todos />
    </TopGunProvider>,
    { legacyRoot: true },
  );
  // Outside act(), which would hold the changes back and render them together.
  environment.IS_REACT_ACT_ENVIRONMENT = false;
  await new Promise((resolve) => setTimeout(resolve, 50));
  environment.IS_REACT_ACT_ENVIRONMENT = true;
  expect([...new Set(seen)]).toEqual(['0 true', '1 false']);
  unmount();
  warnings.mockRestore();
  await client.close();
});

// The tests of the hooks that read through it, once more.
describe('over the fallback', () => {
  /* eslint-disable @typescript-eslint/no-require-imports -- each file registers its tests here */
  describe('useQuery', () => {
    require('../../__tests__/useQuery.loading.test');
  });
  describe('maps', () => {
    require('../../__tests__/useMap.beforeSubscription.test');
  });
  describe('one-shot searches', () => {
    require('./useOneShotSearch.test');
  });
  describe('live searches', () => {
    require('./useLiveSearch.test');
  });
  /* eslint-enable @typescript-eslint/no-require-imports */
});
