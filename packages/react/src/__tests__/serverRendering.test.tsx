/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act } from '@testing-library/react';
import React from 'react';
import { randomUUID, webcrypto } from 'crypto';
import { TextDecoder, TextEncoder } from 'util';
import type { TopGunClient as Client } from '@topgunbuild/client';

// What the server renderer and the client need and the browser-like test environment lacks. Both
// read them when they load, so they are loaded after it.
Object.assign(globalThis, { TextDecoder, TextEncoder });
if (typeof globalThis.crypto?.randomUUID !== 'function') {
  const getRandomValues = webcrypto.getRandomValues.bind(webcrypto);
  Object.defineProperty(globalThis, 'crypto', { value: { randomUUID, getRandomValues } });
}
/* eslint-disable @typescript-eslint/no-require-imports */
const { renderToString } = require('react-dom/server') as typeof import('react-dom/server');
const { hydrateRoot } = require('react-dom/client') as typeof import('react-dom/client');
const { TopGunClient } = require('@topgunbuild/client') as typeof import('@topgunbuild/client');
const hooks = require('../index') as typeof import('../index');
/* eslint-enable @typescript-eslint/no-require-imports */

/** A connection that is being made and never opens. */
Object.assign(globalThis, {
  WebSocket: class {
    close() {}
  },
});

/** A storage that holds nothing. */
const storage = new Proxy(
  {},
  {
    get: (_target, name) =>
      name === 'then'
        ? undefined
        : async () => (/^get(All|Pending)/.test(String(name)) ? [] : undefined),
  },
) as ConstructorParameters<typeof Client>[0]['storage'];

/** Each hook of the package that reads from the client, and what a page would show of it. */
const pages: Record<string, () => unknown[]> = {
  useEventJournal: () => [hooks.useEventJournal().events.length],
  useHybridSearch: () => of(hooks.useHybridSearch('m', '')),
  useHybridSearchSubscribe: () => of(hooks.useHybridSearchSubscribe('m', 'a')),
  useMap: () => [hooks.useMap('m').size],
  useMapWithSyncState: () => [hooks.useMapWithSyncState('m').syncState.size],
  useMutation: () => [typeof hooks.useMutation('m').create],
  useORMap: () => [hooks.useORMap('o').size],
  useORMapWithSyncState: () => [hooks.useORMapWithSyncState('o').syncState.size],
  usePNCounter: () => [hooks.usePNCounter('c').value],
  useQuery: () => {
    const { data, loading, error } = hooks.useQuery('m');
    return of({ results: data, loading, error });
  },
  useSearch: () => of(hooks.useSearch('m', 'a')),
  useSyncState: () => [hooks.useSyncState('m', 'k')],
  useTopic: () => [typeof hooks.useTopic('t')],
  useVectorSearch: () => of(hooks.useVectorSearch('m', null)),
  useWriteRejections: () => [hooks.useWriteRejections().rejections.length],
};

const of = (read: { results: unknown[]; loading: boolean; error: Error | null }) => [
  read.results.length,
  read.loading ? 'loading' : 'done',
  read.error?.message ?? 'fine',
];

describe('rendering on a server', () => {
  const clients: Client[] = [];
  const newClient = () => {
    const client = new TopGunClient({ serverUrl: 'ws://fake', storage, nodeId: 'page' });
    clients.push(client);
    return client;
  };
  const page = (client: Client, use: () => unknown[]) => {
    const Page = () => <p>{use().join(' ')}</p>;
    return (
      <hooks.TopGunProvider client={client}>
        <Page />
      </hooks.TopGunProvider>
    );
  };
  afterEach(() => {
    for (const client of clients.splice(0)) client.close();
  });

  /** Renders on the server, takes the page over in the browser, and gives what each showed. */
  async function serve(use: () => unknown[], onServer: Client, inBrowser: Client) {
    const container = document.createElement('div');
    container.innerHTML = renderToString(page(onServer, use));
    const served = container.firstChild!;
    const html = served.textContent;
    const errors: unknown[] = [];
    const root = await act(async () =>
      hydrateRoot(container, page(inBrowser, use), { onRecoverableError: (e) => errors.push(e) }),
    );
    expect(errors).toEqual([]);
    expect(container.firstChild).toBe(served);
    const shown = served.textContent;
    await act(async () => root.unmount());
    return [html, shown];
  }

  it('covers every hook of the package', () => {
    const all = Object.keys(hooks).filter((name) => name.startsWith('use') && name !== 'useClient');
    expect(Object.keys(pages)).toEqual(all.sort());
  });

  it.each(Object.keys(pages))('%s renders, and the browser takes the page over', async (name) => {
    const [html] = await serve(pages[name], newClient(), newClient());
    expect(html).not.toBe('');
    expect(html).not.toMatch(/is not a function/);
  });

  // `useMap` and `useORMap` are not here: they return the live map, so the page is what it holds.
  it.each<[string, string, string, (client: Client) => void]>([
    ['usePNCounter', '0', '1', (client) => client.getPNCounter('c').increment()],
    ['useSyncState', 'synced', 'local-only', (client) => client.getMap('m').set('k', 1)],
    ['useMapWithSyncState', '0', '1', (client) => client.getMap('m').set('k', 1)],
    ['useORMapWithSyncState', '0', '1', (client) => client.getORMap('o').add('k', 1)],
    ['useQuery', '0 loading fine', '0 done fine', (client) => client.close()],
    ['useSearch', '0 loading fine', '0 done fine', (client) => client.close()],
    ['useHybridSearchSubscribe', '0 loading fine', '0 done fine', (client) => client.close()],
  ])(
    '%s: what only one of the two clients has does not drop the served page',
    async (name, empty, changed, change) => {
      const [onServer, inBrowser] = [newClient(), newClient()];
      change(onServer);
      change(inBrowser);
      expect(await serve(pages[name], onServer, newClient())).toEqual([empty, empty]);
      expect(await serve(pages[name], newClient(), inBrowser)).toEqual([empty, changed]);
    },
  );
});
