/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act } from '@testing-library/react';
import React from 'react';
import { TextDecoder, TextEncoder } from 'util';
import type { TopGunClient as Client } from '@topgunbuild/client';

// What the server renderer and the client need and the browser-like test environment lacks. Both
// read them when they load, so they are loaded after it.
Object.assign(globalThis, { TextDecoder, TextEncoder });
/* eslint-disable @typescript-eslint/no-require-imports */
const { renderToString } = require('react-dom/server') as typeof import('react-dom/server');
const { hydrateRoot } = require('react-dom/client') as typeof import('react-dom/client');
const { TopGunClient } = require('@topgunbuild/client') as typeof import('@topgunbuild/client');
const hooks = require('../index') as typeof import('../index');
/* eslint-enable @typescript-eslint/no-require-imports */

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
const pages: Record<string, () => unknown> = {
  useEventJournal: () => hooks.useEventJournal().events.length,
  useHybridSearch: () => hooks.useHybridSearch('m', '').results.length,
  useHybridSearchSubscribe: () => hooks.useHybridSearchSubscribe('m', 'a').results.length,
  useMap: () => hooks.useMap('m').size,
  useMapWithSyncState: () => typeof hooks.useMapWithSyncState('m'),
  useMutation: () => typeof hooks.useMutation('m').create,
  useORMap: () => hooks.useORMap('o').size,
  useORMapWithSyncState: () => typeof hooks.useORMapWithSyncState('o'),
  usePNCounter: () => hooks.usePNCounter('c').value,
  useQuery: () => hooks.useQuery('m').data.length,
  useSearch: () => hooks.useSearch('m', 'a').results.length,
  useSyncState: () => String(hooks.useSyncState('m', 'k')),
  useTopic: () => typeof hooks.useTopic('t'),
  useVectorSearch: () => hooks.useVectorSearch('m', null).results.length,
  useWriteRejections: () => hooks.useWriteRejections().rejections.length,
};

describe('rendering on a server', () => {
  const clients: Client[] = [];
  const page = (use: () => unknown) => {
    const client = new TopGunClient({ storage, nodeId: 'page' });
    clients.push(client);
    const Page = () => <p>{String(use())}</p>;
    return (
      <hooks.TopGunProvider client={client}>
        <Page />
      </hooks.TopGunProvider>
    );
  };
  afterEach(() => {
    for (const client of clients.splice(0)) client.close();
  });

  it('covers every hook of the package', () => {
    const all = Object.keys(hooks).filter((name) => name.startsWith('use') && name !== 'useClient');
    expect(Object.keys(pages)).toEqual(all.sort());
  });

  it.each(Object.keys(pages))('%s renders, and the browser takes the page over', async (name) => {
    const html = renderToString(page(pages[name]));
    expect(html).toMatch(/^<p>.+<\/p>$/);

    const container = document.createElement('div');
    container.innerHTML = html;
    const served = container.firstChild;
    const errors: unknown[] = [];
    const root = await act(async () =>
      hydrateRoot(container, page(pages[name]), { onRecoverableError: (e) => errors.push(e) }),
    );
    expect(errors).toEqual([]);
    expect(container.firstChild).toBe(served);
    await act(async () => root.unmount());
  });
});
