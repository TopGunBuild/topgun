/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, render } from '@testing-library/react';
import { emptyStorage, FakeSocket } from '../../__tests__/helpers/fakeServer';
import type { TopGunClient } from '@topgunbuild/client';
import { TopGunProvider } from '../../TopGunProvider';
import { useHybridSearch } from '../useHybridSearch';
import { useVectorSearch } from '../useVectorSearch';

const { TopGunClient: Client } =
  jest.requireActual<typeof import('@topgunbuild/client')>('@topgunbuild/client');

type Shown = { results: { key: string }[]; loading: boolean; error: Error | null };
/** `text` stands for the text or the vector; '' for the one that asks for nothing. */
type Props = { map: string; text: string; enabled?: boolean; k?: number };

const useHybrid = ({ map, text, ...options }: Props): Shown => useHybridSearch(map, text, options);
const useVector = ({ map, text, ...options }: Props): Shown =>
  useVectorSearch(map, text ? [text.length] : null, options);

/** A client that answers when the test says so. */
function fakeClient() {
  const calls: {
    args: unknown[];
    resolve(keys: string[]): Promise<void>;
    reject(e: Error): Promise<void>;
  }[] = [];
  const search = (...args: unknown[]) =>
    new Promise((resolve, reject) => {
      calls.push({
        args,
        resolve: (keys) => act(async () => resolve(keys.map((key) => ({ key, score: 1 })))),
        reject: (error) => act(async () => reject(error)),
      });
    });
  return {
    client: { hybridSearch: search, vectorSearch: search } as unknown as TopGunClient,
    calls,
  };
}

describe.each([
  ['useHybridSearch', useHybrid, 'HYBRID_SEARCH'],
  ['useVectorSearch', useVector, 'VECTOR_SEARCH'],
])('%s', (_name, useHook, type) => {
  /** Every render since the last `show`, as [keys, loading, error message]. */
  let renders: [string, boolean, string | undefined][];
  let show: (client: TopGunClient, props: Props) => void;

  beforeEach(() => {
    renders = [];
    const Probe = (props: Props) => {
      const { results, loading, error } = useHook(props);
      renders.push([results.map((r) => r.key).join(), loading, error?.message]);
      return null;
    };
    const tree = (client: TopGunClient, props: Props) => (
      <TopGunProvider client={client}>
        <Probe {...props} />
      </TopGunProvider>
    );
    let view: ReturnType<typeof render> | undefined;
    show = (client, props) => {
      renders = [];
      if (view) view.rerender(tree(client, props));
      else view = render(tree(client, props));
    };
  });

  const last = () => renders[renders.length - 1];
  const waiting = ['', true, undefined];
  const nothing = ['', false, undefined];

  it('is loading from the first render on', async () => {
    const { client, calls } = fakeClient();
    show(client, { map: 'm', text: 'a' });
    expect(renders.every((r) => r[1])).toBe(true);
    await calls[0].resolve(['x']);
    expect(last()).toEqual(['x', false, undefined]);
  });

  it('never shows the rows of the client before, not even when they arrive late', async () => {
    const [one, two] = [fakeClient(), fakeClient()];
    show(one.client, { map: 'm', text: 'a' });
    await one.calls[0].resolve(['secret']);
    show(one.client, { map: 'm', text: 'aa' });
    show(one.client, { map: 'm', text: 'aaa' });

    show(two.client, { map: 'm', text: 'aa' });
    await one.calls[1].resolve(['late']);
    expect(renders.length).toBeGreaterThan(0);
    for (const seen of renders) expect(seen).toEqual(waiting);

    await two.calls[0].resolve(['own']);
    expect(last()).toEqual(['own', false, undefined]);
    await one.calls[2].reject(new Error('later'));
    expect(last()).toEqual(['own', false, undefined]);
  });

  it('never shows the rows of the map before', async () => {
    const { client, calls } = fakeClient();
    show(client, { map: 'm', text: 'a' });
    await calls[0].resolve(['x']);
    show(client, { map: 'n', text: 'a' });
    expect(renders.length).toBeGreaterThan(0);
    for (const seen of renders) expect(seen).toEqual(waiting);
    await calls[1].resolve(['y']);
    expect(last()).toEqual(['y', false, undefined]);
  });

  it('never shows the error of the client before', async () => {
    const [one, two] = [fakeClient(), fakeClient()];
    show(one.client, { map: 'm', text: 'a' });
    await one.calls[0].reject(new Error('refused'));
    show(two.client, { map: 'm', text: 'a' });
    for (const seen of renders) expect(seen).toEqual(waiting);
    await two.calls[0].resolve(['own']);
    expect(last()).toEqual(['own', false, undefined]);
  });

  it('keeps the rows while another search of the same map is loading', async () => {
    const { client, calls } = fakeClient();
    show(client, { map: 'm', text: 'a' });
    await calls[0].resolve(['x']);
    show(client, { map: 'm', text: 'aa' });
    for (const seen of renders) expect(seen).toEqual(['x', true, undefined]);
    await calls[1].resolve(['y']);
    expect(last()).toEqual(['y', false, undefined]);
  });

  it.each<[string, Props]>([
    ['nothing to search for', { map: 'm', text: '' }],
    ['enabled: false', { map: 'm', text: 'a', enabled: false }],
  ])('shows nothing in the same render with %s, and no old rows after it', async (_, idle) => {
    const { client, calls } = fakeClient();
    show(client, { map: 'm', text: 'a' });
    await calls[0].resolve(['x']);
    show(client, idle);
    for (const seen of renders) expect(seen).toEqual(nothing);
    show(client, { map: 'm', text: 'aa' });
    for (const seen of renders) expect(seen).toEqual(waiting);
  });

  it('searches again with other options, and does not send `enabled`', async () => {
    const { client, calls } = fakeClient();
    show(client, { map: 'm', text: 'a', enabled: true, k: 1 });
    await calls[0].resolve(['x']);
    show(client, { map: 'm', text: 'a', enabled: true, k: 1 });
    show(client, { map: 'm', text: 'a', enabled: true, k: 2 });
    expect(calls.map(({ args }) => args[2])).toEqual([{ k: 1 }, { k: 2 }]);
  });

  it('gives each caller an empty list of its own', () => {
    const lists: unknown[] = [];
    const Probe = ({ map }: { map: string }) => {
      lists.push(useHook({ map, text: '' }).results);
      return null;
    };
    render(
      <TopGunProvider client={fakeClient().client}>
        <Probe map="m" />
        <Probe map="n" />
      </TopGunProvider>,
    );
    expect(lists[0]).not.toBe(lists[1]);
  });

  it('shows no rows with an error, and no error while the next search is loading', async () => {
    const { client, calls } = fakeClient();
    show(client, { map: 'm', text: 'a' });
    await calls[0].resolve(['x']);
    show(client, { map: 'm', text: 'aa' });
    await calls[1].reject(new Error('refused'));
    expect(last()).toEqual(['', false, 'refused']);
    show(client, { map: 'm', text: 'aaa' });
    for (const seen of renders) expect(seen).toEqual(waiting);
  });

  describe('over the real client', () => {
    const offline = ['', false, 'Not connected to server'];
    const props = { map: 'm', text: 'a' };
    let client: TopGunClient;

    const pass = (ms: number) =>
      act(async () => {
        await jest.advanceTimersByTimeAsync(ms);
      });
    const connect = (to: { serverUrl?: string } = { serverUrl: 'ws://fake/ws' }) => {
      client = new Client({ ...to, storage: emptyStorage() });
    };
    const requests = () => FakeSocket.frames.filter((frame) => frame.type === type);
    /** Answers the last request. */
    const answer = (keys: string[], error?: string) =>
      act(async () => {
        const { requestId, id } = requests().pop().payload;
        const results = keys.map((key) => ({ key, score: 1, methodScores: {} }));
        FakeSocket.last.say({ type: `${type}_RESP`, payload: { requestId, id, results, error } });
      });
    const loadingEnded = () => renders.every(([, loading]) => !loading);

    beforeEach(() => {
      jest.useFakeTimers();
      FakeSocket.down = false;
      FakeSocket.frames = [];
      connect();
    });
    afterEach(async () => {
      await client.close();
      jest.useRealTimers();
    });

    it('waits for a connection that is being made, and asks once', async () => {
      show(client, props);
      await pass(1_000);
      expect(client.getConnectionState()).toBe('CONNECTED');
      for (const seen of renders) expect(seen).toEqual(waiting);
      expect(requests()).toHaveLength(1);
      await answer(['x']);
      expect(last()).toEqual(['x', false, undefined]);
    });

    it.each(['after', 'just before'])(
      'is loading until the answer for a page mounted %s a login',
      async (when) => {
        await pass(50);
        await act(async () => {
          if (when === 'after') client.setAuthToken('user');
          show(client, props);
          if (when !== 'after') client.setAuthToken('user');
        });
        FakeSocket.frames = [];
        await pass(2_000);
        await act(async () => FakeSocket.last.say({ type: 'AUTH_ACK' }));
        for (const seen of renders) expect(seen).toEqual(waiting);
        expect(requests()).toHaveLength(1);
        await answer(['x']);
        expect(last()).toEqual(['x', false, undefined]);
      },
    );

    it.each<[string, string[], string | undefined, unknown[]]>([
      ['answer', ['own'], undefined, ['own', false, undefined]],
      ['error', [], 'forbidden', ['', false, 'forbidden']],
    ])('asks again after a login: the old rows go with the %s', async (_, keys, error, shown) => {
      await pass(50);
      show(client, props);
      await answer(['of the guest']);
      renders = [];
      client.setAuthToken('user');
      await pass(2_000);
      FakeSocket.frames = [];
      await act(async () => FakeSocket.last.say({ type: 'AUTH_ACK' }));
      expect(requests()).toHaveLength(1);
      await answer(keys, error);
      expect(last()).toEqual(shown);
      expect(renders.flat().join()).not.toContain('guest');
      expect(loadingEnded()).toBe(true);
    });

    it('gives the error when the first attempt fails, and asks once there is a connection', async () => {
      FakeSocket.down = true;
      show(client, props);
      expect(last()).toEqual(waiting);
      await pass(50);
      expect(client.getConnectionState()).toBe('DISCONNECTED');
      expect(last()).toEqual(offline);

      FakeSocket.down = false;
      renders = [];
      await pass(10_000);
      expect(client.getConnectionState()).toBe('CONNECTED');
      expect(requests()).toHaveLength(1);
      await answer(['x']);
      expect(last()).toEqual(['x', false, undefined]);
      expect(loadingEnded()).toBe(true);
    });

    it('gives the error at once when the connection is lost before the answer', async () => {
      await pass(50);
      show(client, props);
      await act(async () => FakeSocket.last.close());
      expect(last()).toEqual(offline);
    });

    it('keeps the rows over a lost connection, also when the next one is lost at once', async () => {
      await pass(50);
      show(client, props);
      await answer(['x']);
      renders = [];
      for (let i = 0; i < 2; i++) {
        await act(async () => FakeSocket.last.close());
        await pass(10_000);
        expect(client.getConnectionState()).toBe('CONNECTED');
        expect(requests()).toHaveLength(i + 2);
      }
      // Past the 30 s of the first of the two requests; the last still waits for its answer.
      await pass(15_000);
      expect(renders).toEqual([]);
      await answer(['y']);
      expect(last()).toEqual(['y', false, undefined]);
    });

    it('gives the error in a client without a server', async () => {
      await client.close();
      connect({});
      show(client, props);
      await pass(50);
      expect(last()).toEqual(offline);
    });

    it('asks nobody after it is gone', async () => {
      show(client, props);
      show(client, { ...props, enabled: false });
      await pass(50);
      expect(client.getConnectionState()).toBe('CONNECTED');
      expect(requests()).toHaveLength(0);
    });
  });
});
