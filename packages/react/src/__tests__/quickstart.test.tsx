/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, fireEvent, render, screen } from '@testing-library/react';
import { randomUUID, webcrypto } from 'crypto';
import { readFileSync } from 'fs';
import { join } from 'path';
import React from 'react';
import ts from 'typescript';
import { TextEncoder as NodeTextEncoder } from 'util';
import { runInThisContext } from 'vm';
import type { TopGunClient } from '@topgunbuild/client';

/**
 * The code printed on the quickstart page keeps its data over a reload: it is read
 * from the page, compiled and run as it stands, over the real client and `IDBAdapter`.
 */

const root = join(__dirname, '../../../..');
const adapters = join(root, 'packages/adapters');

// What a browser has and the browser-like test environment lacks.
const globals: Record<string, unknown> = {
  TextEncoder: NodeTextEncoder,
  structuredClone: runInThisContext('structuredClone'),
};
for (const [name, value] of Object.entries(globals)) {
  if (!(name in globalThis)) Object.defineProperty(globalThis, name, { value, writable: true });
}
if (typeof globalThis.crypto?.randomUUID !== 'function') {
  const getRandomValues = webcrypto.getRandomValues.bind(webcrypto);
  Object.defineProperty(globalThis, 'crypto', { value: { randomUUID, getRandomValues } });
}
jest.requireActual(require.resolve('fake-indexeddb/auto', { paths: [adapters] }));

const page = readFileSync(join(root, 'apps/docs-astro/src/content/docs/quickstart.mdx'), 'utf8');

/** The value of a template literal the page exports. */
function printed(constant: string): string {
  const literal = new RegExp(`export const ${constant} = (\`(?:\\\\.|[^\`\\\\])*\`);`).exec(page);
  if (!literal) throw new Error(`quickstart.mdx exports no ${constant}`);
  return new Function(`return ${literal[1]}`)() as string;
}

const modules: Record<string, () => unknown> = {
  react: () => React,
  'react/jsx-runtime': () => jest.requireActual('react/jsx-runtime'),
  '@topgunbuild/react': () => jest.requireActual('../index'),
  '@topgunbuild/client': () => jest.requireActual('@topgunbuild/client'),
  '@topgunbuild/adapters': () => jest.requireActual(join(adapters, 'src/index.ts')),
};

interface AppModule {
  client: TopGunClient;
  default: React.ComponentType;
}

/** Evaluates the page's module, as loading the page does. */
function load(): AppModule {
  const { outputText } = ts.transpileModule(printed('canonicalAppCode'), {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2020,
      jsx: ts.JsxEmit.ReactJSX,
    },
  });
  const app = { exports: {} as AppModule };
  const load = (name: string) => modules[name]();
  new Function('require', 'module', 'exports', outputText)(load, app, app.exports);
  return app.exports;
}

const pause = (ms: number) => act(() => new Promise<void>((resolve) => setTimeout(resolve, ms)));

it('the quickstart app shows after a reload what was added before it', async () => {
  const first = load();
  const { unmount } = render(<first.default />);
  await pause(50);
  expect(screen.queryAllByRole('listitem')).toHaveLength(0);
  fireEvent.click(screen.getByText('Add'));
  expect(await screen.findByText('Ship v2')).toBeTruthy();
  await pause(200);
  unmount();
  await first.client.close();

  const second = load();
  expect(second.client).not.toBe(first.client);
  render(<second.default />);
  await pause(200);
  try {
    expect(screen.queryAllByRole('listitem').map((row) => row.textContent)).toEqual(['Ship v2']);
  } finally {
    await second.client.close();
  }
  // The first load compiles the client and the adapters, which takes most of the
  // default 5 s on a busy machine.
}, 30_000);
