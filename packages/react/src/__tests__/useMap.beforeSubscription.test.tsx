/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, cleanup, render } from '@testing-library/react';
import React from 'react';
import { emptyStorage } from './helpers/fakeServer';
import type { TopGunClient } from '@topgunbuild/client';

/**
 * A hook subscribes in an effect, after the render that read the map. The effects of its children
 * run before that, so what a child writes there comes in between. Over the real client and maps.
 */

const { TopGunClient: Client } =
  jest.requireActual<typeof import('@topgunbuild/client')>('@topgunbuild/client');
const { TopGunProvider, useMap, useMapWithSyncState, useORMap, useORMapWithSyncState } =
  jest.requireActual<typeof import('../index')>('../index');

let client: TopGunClient;
let renders: string[];

const inFuture = () => ({ millis: Date.now() + 1000, counter: 0, nodeId: 'other' });
const lww = {
  read: (map: ReturnType<typeof useMap>) => [...map.entries()].flat().join(),
  write: (name: string, value: string) => void client.getMap(name).set('k', value),
  receive: (name: string, value: string) =>
    void client.getMap(name).merge('k', { value, timestamp: inFuture() }),
  remove: (name: string) => void client.getMap(name).remove('k'),
};
const or = {
  read: (map: ReturnType<typeof useORMap>) =>
    map
      .allKeys()
      .flatMap((key) => [key, ...map.get(key)])
      .join(),
  write: (name: string, value: string) => void client.getORMap(name).add('k', value),
  receive: (name: string, value: string) =>
    void client.getORMap(name).apply('k', { value, timestamp: inFuture(), tag: 'other' }),
  remove: (name: string) => {
    const map = client.getORMap(name);
    for (const value of map.get('k')) map.remove('k', value);
  },
};

const hooks = [
  { hook: 'useMap', ...lww, use: (name: string) => lww.read(useMap(name)) },
  {
    hook: 'useMapWithSyncState',
    ...lww,
    use: (name: string) => lww.read(useMapWithSyncState(name).map),
  },
  { hook: 'useORMap', ...or, use: (name: string) => or.read(useORMap(name)) },
  {
    hook: 'useORMapWithSyncState',
    ...or,
    use: (name: string) => or.read(useORMapWithSyncState(name).map),
  },
];

/**
 * Shows a map; a child does `early` in its first effect, and again for another name.
 * A test that writes ends with `cleanup()`: the sync state of a write changes after its turn.
 */
function mount(use: (name: string) => string, early?: (name: string) => void, strict = false) {
  const Child = ({ name }: { name: string }) => {
    React.useEffect(() => {
      early?.(name);
    }, [name]);
    return null;
  };
  const View = ({ name }: { name: string }) => {
    const content = use(name);
    renders.push(content);
    return (
      <>
        {content}
        <Child name={name} />
      </>
    );
  };
  const tree = (name: string) => {
    const view = (
      <TopGunProvider client={client}>
        <View name={name} />
      </TopGunProvider>
    );
    return strict ? <React.StrictMode>{view}</React.StrictMode> : view;
  };
  const { container, rerender } = render(tree('one'));
  const show = (name: string) => {
    renders = [];
    rerender(tree(name));
  };
  return { shown: () => container.textContent, show };
}

beforeEach(() => {
  client = new Client({ storage: emptyStorage() });
  renders = [];
});
afterEach(async () => {
  await act(() => client.close());
});

describe.each(hooks)('$hook', ({ use, write, receive, remove }) => {
  describe.each([false, true])('in StrictMode: %s', (strict) => {
    it('shows what a child wrote in its first effect', () => {
      const { shown } = mount(use, (name) => write(name, 'early'), strict);
      // A set of an OR-Map keeps both writes of a StrictMode child.
      expect(new Set(shown()?.split(','))).toEqual(new Set(['k', 'early']));
      cleanup();
    });

    it('shows a record of the server that came before the subscription', () => {
      const { shown } = mount(use, (name) => receive(name, 'theirs'), strict);
      expect(shown()).toBe('k,theirs');
    });

    it('does not show what a child removed in its first effect', () => {
      write('one', 'stored');
      const { shown } = mount(use, remove, strict);
      expect(shown()).toBe('');
      cleanup();
    });

    it('shows a write to the map of another name', () => {
      write('one', 'first');
      const { shown, show } = mount(
        use,
        (name) => {
          if (name === 'two') receive(name, 'second');
        },
        strict,
      );
      expect(shown()).toBe('k,first');
      show('two');
      expect(shown()).toBe('k,second');
      cleanup();
    });
  });

  it('renders once when the map did not change before the subscription', () => {
    write('one', 'stored');
    write('two', 'stored too');
    const { show } = mount(use, () => write('another', 'x'));
    expect(renders).toEqual(['k,stored']);
    show('two');
    expect(renders).toEqual(['k,stored too']);
    cleanup();
  });

  it('hears the map of the new name, and the old one no more', () => {
    const { show } = mount(use);
    show('two');
    act(() => receive('one', 'old'));
    expect(renders).toEqual(['']);
    act(() => receive('two', 'new'));
    expect(renders).toEqual(['', 'k,new']);
  });

  it('renders once more for all that came before the subscription', () => {
    mount(use, (name) => {
      write(name, 'a');
      remove(name);
      write(name, 'b');
    });
    expect(renders).toEqual(['', 'k,b']);
    cleanup();
  });
});
