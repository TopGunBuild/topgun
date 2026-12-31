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
  // The read after the end of each step waits until the step was looked at.
  const steps = [1, 10, 100];
  const reached = new Map<number, () => void>();
  client = new Client({
    storage: {
      ...emptyStorage(),
      getAllKeys: async () => [...kv.keys()],
      get: (key: string) =>
        new Promise((resolve) => {
          const answer = () => resolve(kv.get(key));
          const read = Number(key.slice('items:k'.length));
          if (steps.includes(read)) reached.set(read, answer);
          // In a turn of its own, as IndexedDB answers.
          else setTimeout(answer, 0);
        }),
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
  const until = async (isTrue: () => boolean) => {
    for (let i = 0; i < 500 && !isTrue(); i++) {
      await act(() => new Promise<void>((next) => setTimeout(next, 5)));
    }
    expect(isTrue()).toBe(true);
  };
  expect(renders).toEqual([0]);
  for (const [i, step] of steps.entries()) {
    await until(() => reached.has(step));
    expect(renders).toEqual([0, ...steps.slice(0, i + 1)]);
    reached.get(step)?.();
  }
  await until(() => renders[renders.length - 1] === KEYS);
  expect(renders).toEqual([0, ...steps, KEYS]);
});
