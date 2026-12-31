/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, render } from '@testing-library/react';
import React from 'react';
import { emptyStorage } from './helpers/fakeServer';
import type { TopGunClient } from '@topgunbuild/client';

/**
 * Opening a map the device has stored renders the page for the map, not for each of its keys.
 * Over the real client and maps.
 */

const { TopGunClient: Client } =
  jest.requireActual<typeof import('@topgunbuild/client')>('@topgunbuild/client');
const { TopGunProvider, useMap, useORMap } =
  jest.requireActual<typeof import('../index')>('../index');

const KEYS = 200;
const stamp = (i: number) => ({ millis: Date.now(), counter: i, nodeId: 'server' });

let client: TopGunClient;
afterEach(() => client.close());

it.each([
  {
    hook: 'useMap',
    stored: (i: number): unknown => ({ value: i, timestamp: stamp(i) }),
    use: () => [...useMap('items').entries()].length,
  },
  {
    hook: 'useORMap',
    stored: (i: number): unknown => [{ value: i, timestamp: stamp(i), tag: `tag-${i}` }],
    use: () => useORMap('items').allKeys().length,
  },
])('$hook renders a stored map once for each step it is shown in', async ({ stored, use }) => {
  const kv = new Map(Array.from({ length: KEYS }, (_, i) => [`items:k${i}`, stored(i)]));
  client = new Client({
    storage: {
      ...emptyStorage(),
      getAllKeys: async () => [...kv.keys()],
      // In a turn of its own, as IndexedDB answers.
      get: (key: string) => new Promise((answer) => setTimeout(() => answer(kv.get(key)), 0)),
    },
  });
  const renders: number[] = [];
  const View = () => {
    renders.push(use());
    return null;
  };
  render(
    <TopGunProvider client={client}>
      <View />
    </TopGunProvider>,
  );
  for (let i = 0; i < 200 && renders[renders.length - 1] !== KEYS; i++) {
    await act(() => new Promise<void>((next) => setTimeout(next, 10)));
  }

  expect(renders[renders.length - 1]).toBe(KEYS);
  // Empty, then after 1, 10, 100 and all keys; React may take some of them together.
  expect(renders.length).toBeLessThanOrEqual(5);
});
