/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, fireEvent, render, screen } from '@testing-library/react';
import { randomUUID, webcrypto } from 'crypto';
import { readFileSync } from 'fs';
import { join } from 'path';
import React from 'react';
import ts from 'typescript';
import { TextEncoder as NodeTextEncoder } from 'util';
import { deserialize, Predicates, serialize } from '@topgunbuild/core';
import type { TopGunClient } from '@topgunbuild/client';

/**
 * The live search hooks over the real client and its real handles; only the socket is a
 * fake, whose other end the tests play. Every render is recorded.
 */

// What a browser has and the browser-like test environment lacks.
if (!('TextEncoder' in globalThis)) {
  Object.defineProperty(globalThis, 'TextEncoder', { value: NodeTextEncoder });
}
if (typeof globalThis.crypto?.randomUUID !== 'function') {
  const getRandomValues = webcrypto.getRandomValues.bind(webcrypto);
  Object.defineProperty(globalThis, 'crypto', { value: { randomUUID, getRandomValues } });
}

/* eslint-disable @typescript-eslint/no-explicit-any -- frames of every type, read field by field */
class FakeSocket {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSED = 3;
  static last: FakeSocket;
  /** While set, no connection opens. */
  static down = false;
  static frames: any[] = [];

  readyState = FakeSocket.CONNECTING;
  binaryType = 'blob';
  onopen?: () => void;
  onmessage?: (event: { data: ArrayBuffer }) => void;
  onclose?: (event: { code: number; reason: string }) => void;

  constructor(readonly url: string) {
    FakeSocket.last = this;
    setTimeout(() => {
      if (FakeSocket.down) return this.close();
      this.readyState = FakeSocket.OPEN;
      this.onopen?.();
    }, 1);
  }

  send(data: Uint8Array): void {
    const frame = deserialize<any>(data);
    FakeSocket.frames.push(frame);
    if (frame.type === 'DEVICE_HELLO') {
      setTimeout(() => this.say({ type: 'DEVICE_ACK', deviceId: 'device' }), 1);
    }
  }

  close(): void {
    if (this.readyState === FakeSocket.CLOSED) return;
    this.readyState = FakeSocket.CLOSED;
    this.onclose?.({ code: 1006, reason: '' });
  }

  say(message: unknown): void {
    this.onmessage?.({ data: new Uint8Array(serialize(message)).buffer });
  }
}
(globalThis as any).WebSocket = FakeSocket;

const { TopGunClient: Client } =
  jest.requireActual<typeof import('@topgunbuild/client')>('@topgunbuild/client');
const { TopGunProvider, useHybridSearch, useHybridSearchSubscribe, useQuery, useSearch } =
  jest.requireActual<typeof import('../../index')>('../../index');

interface Shown {
  results: { key: string; value?: any; score: number }[];
  loading: boolean;
  error: Error | null;
}
type Hook = (map: string, text: string, options?: any) => Shown;

const kinds: { name: string; hook: Hook; type: string }[] = [
  { name: 'useSearch', hook: useSearch, type: 'SEARCH' },
  { name: 'useHybridSearchSubscribe', hook: useHybridSearchSubscribe, type: 'HYBRID_SEARCH' },
];

let client: TopGunClient;
let mapName: string;

function connect(to: { serverUrl?: string } = { serverUrl: 'ws://fake/ws' }): void {
  const none = async () => undefined;
  const empty = async () => [];
  const storage = {
    ...{ initialize: none, close: none, get: none, put: none, remove: none, getMeta: none },
    ...{ setMeta: none, batchPut: none, markOpsSynced: none, deleteOp: none },
    ...{ appendOpLog: async () => 1, commitWrite: async () => 1 },
    ...{ getPendingOps: empty, getAllKeys: empty, getAllMetaKeys: empty },
  };
  client = new Client({ ...to, storage: storage as any });
}

const pass = (ms: number) =>
  act(async () => {
    await jest.advanceTimersByTimeAsync(ms);
  });

beforeEach(async () => {
  jest.useFakeTimers();
  FakeSocket.down = false;
  mapName = 'docs';
  connect();
  await pass(50);
  expect(client.getConnectionState()).toBe('CONNECTED');
  FakeSocket.frames = [];
});

afterEach(async () => {
  await client.close();
  jest.useRealTimers();
});

/** The search frames sent since `from`, as `sub:text` and `unsub`. */
const sent = (from = 0): string[] =>
  FakeSocket.frames
    .slice(from)
    .filter((f) => /SEARCH_(UN)?SUB$/.test(f.type))
    .map((f) =>
      f.type.endsWith('UNSUB') ? 'unsub' : `sub:${f.payload.query ?? f.payload.queryText}`,
    );

/** The id of the last subscription to `text`. */
function idOf(text: string): string {
  const frame = FakeSocket.frames
    .filter(
      (f) => f.type.endsWith('SEARCH_SUB') && (f.payload.query ?? f.payload.queryText) === text,
    )
    .pop();
  if (!frame) throw new Error(`no subscription to "${text}"`);
  return frame.payload.subscriptionId;
}

const row = (key: string, value: unknown = { title: key }, score = 1) => ({
  ...{ key, value, score },
  ...{ matchedTerms: ['t'], methodScores: { fullText: score } },
});

const say = (message: unknown) => act(() => FakeSocket.last.say(message));

const answer = (type: string, id: string, rows: unknown[], error?: string) =>
  say({
    type: `${type}_RESP`,
    payload: { requestId: id, results: rows, totalCount: rows.length, searchTimeMs: 1, error },
  });

const update = (type: string, id: string, changed: ReturnType<typeof row>, changeType: string) =>
  say({ type: `${type}_UPDATE`, payload: { subscriptionId: id, ...changed, changeType } });

/** Mounts the hook in a component that records what every render of it got. */
function mount(
  hook: Hook,
  first: string,
  optionsOf: () => unknown = () => undefined,
  strict = false,
) {
  const renders: Shown[] = [];
  const View = ({ map, text, options }: { map: string; text: string; options: unknown }) => {
    renders.push(hook(map, text, options));
    return null;
  };
  const tree = (text: string) => {
    const view = (
      <TopGunProvider client={client}>
        <View map={mapName} text={text} options={optionsOf()} />
      </TopGunProvider>
    );
    return strict ? <React.StrictMode>{view}</React.StrictMode> : view;
  };
  const root = render(tree(first));
  return {
    renders,
    unmount: root.unmount,
    /** Renders with `text` and gives what the renders got since. */
    type(text: string): Shown[] {
      const from = renders.length;
      root.rerender(tree(text));
      return renders.slice(from);
    },
    get last() {
      return renders[renders.length - 1];
    },
  };
}

const keys = (shown: Shown) => shown.results.map((r) => r.key);
const IDLE = { results: [], loading: false, error: null };
const WAITING = { results: [], loading: true, error: null };

describe.each(kinds)('$name', ({ hook, type }) => {
  it('is loading from the first render of a text to its answer, without rows of another text', () => {
    const view = mount(hook, '');
    expect(view.last).toEqual(IDLE);

    for (const text of ['a', 'ab']) {
      const due = view.type(text);
      expect(due.length).toBeGreaterThan(0);
      for (const shown of due) expect(shown).toEqual(WAITING);
      const from = view.renders.length;
      answer(type, idOf(text), [row(`row of ${text}`)]);
      const answered = view.renders.slice(from);
      expect(answered.length).toBeGreaterThan(0);
      for (const shown of answered) {
        expect(shown.loading).toBe(false);
        expect(keys(shown)).toEqual([`row of ${text}`]);
      }
    }
  });

  it('ends loading with an empty answer', () => {
    const view = mount(hook, 'a');
    expect(view.last).toEqual(WAITING);
    answer(type, idOf('a'), []);
    expect(view.last).toEqual(IDLE);
  });

  it('shows nothing under an emptied text, and the rows again when it is typed again', () => {
    const view = mount(hook, 'ab');
    const old = idOf('ab');
    answer(type, old, [row('x')]);

    const emptied = FakeSocket.frames.length;
    view.type('');
    expect(view.last).toEqual(IDLE);
    const from = view.renders.length;
    update(type, old, row('late'), 'ENTER');
    expect(view.last).toEqual(IDLE);
    expect(sent(emptied)).toEqual(['unsub']);

    for (const shown of view.type('ab')) expect(shown).toEqual(WAITING);
    answer(type, idOf('ab'), [row('x')]);
    expect(view.last.loading).toBe(false);
    expect(keys(view.last)).toEqual(['x']);
    expect(view.renders.slice(from).flatMap(keys)).not.toContain('late');
  });

  it('keeps the old text and its rows until the debounce ends, also for an emptied text', async () => {
    const view = mount(hook, 'a', () => ({ debounceMs: 300 }));
    answer(type, idOf('a'), [row('x')]);
    const before = view.last;

    for (const shown of view.type('ab')) expect(shown).toBe(before);
    await pass(299);
    expect(view.last).toBe(before);
    expect(sent()).toEqual(['sub:a']);
    await pass(1);
    expect(view.last).toEqual(WAITING);
    expect(sent()).toEqual(['sub:a', 'unsub', 'sub:ab']);
    answer(type, idOf('ab'), [row('y')]);
    expect(keys(view.last)).toEqual(['y']);

    view.type('');
    await pass(299);
    expect(keys(view.last)).toEqual(['y']);
    await pass(1);
    expect(view.last).toEqual(IDLE);
  });

  it('debounces from the text of the moment when a delay is added later', () => {
    let options = {};
    const view = mount(hook, 'a', () => options);
    view.type('ab');
    answer(type, idOf('ab'), [row('y')]);
    options = { debounceMs: 300 };
    view.type('ab');
    expect(keys(view.last)).toEqual(['y']);
    expect(sent()).toEqual(['sub:a', 'unsub', 'sub:ab']);
  });

  it('shows the rows of the last text when the answers come in the wrong order', () => {
    const view = mount(hook, 'a');
    const first = idOf('a');
    view.type('ab');
    answer(type, idOf('ab'), [row('row of ab')]);
    answer(type, first, [row('row of a')]);
    expect(view.last.loading).toBe(false);
    expect(view.renders.flatMap(keys)).not.toContain('row of a');
    expect(keys(view.last)).toEqual(['row of ab']);
  });

  it('gives the error of a refused search, and ends loading with it', () => {
    const view = mount(hook, 'a');
    answer(type, idOf('a'), [], 'the search could not be served: forbidden');
    expect(view.last.loading).toBe(false);
    expect(view.last.results).toEqual([]);
    expect(view.last.error?.message).toBe('the search could not be served: forbidden');

    for (const shown of view.type('ab')) expect(shown).toEqual(WAITING);
    answer(type, idOf('ab'), [], 'the search could not be served: forbidden');
    expect(view.last.error).not.toBeNull();
    view.type('');
    expect(view.last).toEqual(IDLE);
  });

  it('ends loading when the connection is lost, also over the reconnect', async () => {
    const view = mount(hook, 'a');
    expect(view.last).toEqual(WAITING);
    const lost = view.renders.length;
    FakeSocket.frames = [];
    act(() => FakeSocket.last.close());
    expect(view.last).toEqual(IDLE);

    await pass(5_000);
    expect(client.getConnectionState()).toBe('CONNECTED');
    expect(sent()).toEqual(['sub:a']);
    answer(type, idOf('a'), [row('x')]);
    expect(keys(view.last)).toEqual(['x']);
    expect(view.renders.slice(lost).every((shown) => !shown.loading)).toBe(true);
  });

  it('keeps the rows, not loading, over a reconnect after the answer', async () => {
    const view = mount(hook, 'a');
    answer(type, idOf('a'), [row('x')]);
    const before = view.last;
    act(() => FakeSocket.last.close());
    await pass(5_000);
    expect(client.getConnectionState()).toBe('CONNECTED');
    expect(view.last).toBe(before);
  });

  it('is loading only while the first attempt to reach the server runs', async () => {
    await client.close();
    FakeSocket.down = true;
    connect();
    const view = mount(hook, 'a');
    expect(view.last).toEqual(WAITING);
    await pass(50);
    expect(client.getConnectionState()).toBe('DISCONNECTED');
    expect(view.last).toEqual(IDLE);
    for (const shown of view.type('ab')) expect(shown).toEqual(IDLE);
  });

  it('is not loading in a client without a server, where nobody is asked', async () => {
    await client.close();
    connect({});
    const view = mount(hook, 'a');
    view.type('ab');
    await pass(60_000);
    for (const shown of view.renders) expect(shown).toEqual(IDLE);
  });

  it.each(['after', 'just before'])(
    'is loading until the answer for a page mounted %s a login',
    async (when) => {
      let view!: ReturnType<typeof mount>;
      const login = () => client.setAuthToken('user');
      const page = () => {
        view = mount(hook, 'a');
      };
      act(() => {
        for (const step of when === 'after' ? [login, page] : [page, login]) step();
      });
      FakeSocket.frames = [];
      await pass(2_000);
      say({ type: 'AUTH_ACK' });
      expect(client.getConnectionState()).toBe('CONNECTED');
      for (const shown of view.renders) expect(shown).toEqual(WAITING);
      answer(type, idOf('a'), [row('x')]);
      expect(keys(view.last)).toEqual(['x']);
      expect(view.last.loading).toBe(false);
    },
  );

  it('works under StrictMode, which mounts twice', () => {
    const view = mount(hook, 'a', undefined, true);
    expect(sent()).toEqual(['sub:a', 'unsub', 'sub:a']);
    for (const shown of view.renders) expect(shown).toEqual(WAITING);
    answer(type, idOf('a'), [row('x')]);
    expect(view.last.loading).toBe(false);
    expect(keys(view.last)).toEqual(['x']);
    for (const shown of view.type('ab')) expect(shown).toEqual(WAITING);
  });

  it('makes one subscription for one text, and one of each frame for the next', () => {
    const view = mount(hook, 'a');
    expect(sent()).toEqual(['sub:a']);
    view.type('ab');
    expect(sent()).toEqual(['sub:a', 'unsub', 'sub:ab']);
    view.unmount();
    expect(sent()).toEqual(['sub:a', 'unsub', 'sub:ab', 'unsub']);
  });

  it('compares options written in the call by their content', () => {
    let weight = 2;
    const view = mount(hook, 'a', () => ({
      boost: { title: weight },
      predicate: Predicates.equal('n', weight),
    }));
    answer(type, idOf('a'), [row('x')]);
    const before = view.last;
    for (let i = 0; i < 10; i++) view.type('a');
    expect(sent()).toEqual(['sub:a']);
    expect(view.last).toBe(before);

    weight = 3;
    for (const shown of view.type('a')) expect(shown).toEqual(WAITING);
    expect(sent()).toEqual(['sub:a', 'unsub', 'sub:a']);
  });

  it('takes a bigint in the options, and another bigint as another search', () => {
    let n = 1n;
    const view = mount(hook, 'a', () => ({ predicate: Predicates.equal('n', n) }));
    view.type('a');
    expect(sent()).toEqual(['sub:a']);
    n = 2n;
    view.type('a');
    expect(sent()).toEqual(['sub:a', 'unsub', 'sub:a']);
  });

  it('gives a changed row as a new object and the others as they were', () => {
    const view = mount(hook, 'a');
    answer(type, idOf('a'), [row('x', { n: 1 }, 2), row('y', { n: 1 }, 1)]);
    const before = view.last.results;
    update(type, idOf('a'), row('x', { n: 2 }, 2), 'UPDATE');
    const after = view.last.results;
    expect(after.map((r) => r.value)).toEqual([{ n: 2 }, { n: 1 }]);
    expect(after[0]).not.toBe(before[0]);
    expect(after[1]).toBe(before[1]);
    expect(before.map((r) => r.value)).toEqual([{ n: 1 }, { n: 1 }]);
  });

  it('waits for the end of the typing, not for each text', async () => {
    const view = mount(hook, 'a', () => ({ debounceMs: 300 }));
    view.type('ab');
    await pass(100);
    view.type('abc');
    await pass(299);
    expect(sent()).toEqual(['sub:a']);
    await pass(1);
    expect(sent()).toEqual(['sub:a', 'unsub', 'sub:abc']);
  });

  it('hears nothing of the connection for a text that was left', () => {
    const view = mount(hook, 'a');
    view.type('ab');
    answer(type, idOf('ab'), [row('x')]);
    const before = view.last;
    act(() => FakeSocket.last.close());
    expect(view.last).toBe(before);
  });

  it('shows nothing of another client', async () => {
    const view = mount(hook, 'a');
    answer(type, idOf('a'), [row('x')]);
    const old = client;
    connect();
    await pass(50);
    for (const shown of view.type('a')) expect(shown).toEqual(WAITING);
    await old.close();
  });

  it('takes a bigint and its text as two searches', () => {
    let n: unknown = 1n;
    const view = mount(hook, 'a', () => ({ predicate: Predicates.equal('n', n) }));
    n = '1';
    view.type('a');
    expect(sent()).toEqual(['sub:a', 'unsub', 'sub:a']);
  });

  it('sends a text still kept by the delay to no other client', async () => {
    const view = mount(hook, 'secret', () => ({ debounceMs: 300 }));
    const old = client;
    connect();
    await pass(50);
    const from = FakeSocket.frames.length;
    for (const shown of view.type('')) expect(shown).toEqual(IDLE);
    await pass(300);
    expect(sent(from)).toEqual(['unsub']);
    await old.close();
  });

  it('sends a text still kept by the delay to no other map', async () => {
    const view = mount(hook, 'a', () => ({ debounceMs: 300 }));
    const from = FakeSocket.frames.length;
    mapName = 'other';
    for (const shown of view.type('b')) expect(shown).toEqual(WAITING);
    expect(sent(from)).toEqual(['unsub', 'sub:b']);
    expect(FakeSocket.frames.pop().payload.mapName).toBe('other');

    // From here on the delay holds in the new map.
    view.type('bc');
    await pass(299);
    expect(sent(from)).toEqual(['unsub']);
    await pass(1);
    expect(sent(from)).toEqual(['unsub', 'unsub', 'sub:bc']);
  });

  it.each(['map', 'client'])(
    'asks another %s for the same text at once, and delays the next text',
    async (changed) => {
      const view = mount(hook, 'a', () => ({ debounceMs: 300 }));
      const old = client;
      if (changed === 'map') mapName = 'other';
      else connect();
      await pass(50);
      FakeSocket.frames = [];

      view.type('a');
      expect(sent()).toEqual(['unsub', 'sub:a']);
      view.type('ab');
      await pass(299);
      expect(sent()).toEqual(['unsub', 'sub:a']);
      await pass(1);
      expect(sent()).toEqual(['unsub', 'sub:a', 'unsub', 'sub:ab']);
      if (old !== client) await old.close();
    },
  );
});

it('useHybridSearchSubscribe applies enabled at once', () => {
  let enabled = true;
  const view = mount(useHybridSearchSubscribe, 'a', () => ({ enabled, debounceMs: 300 }));
  answer('HYBRID_SEARCH', idOf('a'), [row('x')]);
  enabled = false;
  for (const shown of view.type('a')) expect(shown).toEqual(IDLE);
  expect(sent()).toEqual(['sub:a', 'unsub']);
});

it('useQuery and useHybridSearch take a bigint, and another bigint as another filter', () => {
  let n = 1n;
  const queries = jest.spyOn(client, 'query');
  const searches = jest.spyOn(client, 'hybridSearch').mockReturnValue(new Promise(() => {}));
  const View = () => {
    useQuery('docs', { where: { n } });
    useHybridSearch('docs', 'a', { predicate: Predicates.equal('n', n) });
    return null;
  };
  const tree = () => (
    <TopGunProvider client={client}>
      <View />
    </TopGunProvider>
  );
  const { rerender } = render(tree());
  rerender(tree());
  expect(queries).toHaveBeenCalledTimes(1);
  expect(searches).toHaveBeenCalledTimes(1);
  n = 2n;
  rerender(tree());
  expect(queries).toHaveBeenCalledTimes(2);
  expect(searches).toHaveBeenCalledTimes(2);
});

it('the useSearch example of the reference page shows the title and score of each text', () => {
  const page = readFileSync(
    join(__dirname, '../../../../../apps/docs-astro/src/content/docs/reference/react.mdx'),
    'utf8',
  );
  const code = /### `useSearch<T>`[^]*?```tsx\n([^]*?)```/.exec(page)![1];
  const { outputText } = ts.transpileModule(`${code}\nmodule.exports = ArticleSearch;`, {
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2020,
      jsx: ts.JsxEmit.ReactJSX,
    },
  });
  const modules: Record<string, unknown> = {
    react: React,
    'react/jsx-runtime': jest.requireActual('react/jsx-runtime'),
    '@topgunbuild/react': jest.requireActual('../../index'),
  };
  const example = { exports: {} as unknown };
  new Function('require', 'module', 'exports', outputText)(
    (name: string) => modules[name],
    example,
    example.exports,
  );
  const ArticleSearch = example.exports as React.ComponentType;
  render(
    <TopGunProvider client={client}>
      <ArticleSearch />
    </TopGunProvider>,
  );
  for (const [text, title, score] of [
    ['needle', 'First title', 2.5],
    ['other', 'Second title', 1.25],
  ] as const) {
    fireEvent.change(screen.getByRole('textbox'), { target: { value: text } });
    expect(screen.queryAllByRole('listitem')).toHaveLength(0);
    answer('SEARCH', idOf(text), [row(text, { title }, score)]);
    expect(screen.getAllByRole('listitem').map((li) => li.textContent)).toEqual([
      `${title} (${score.toFixed(2)})`,
    ]);
  }
});
