import { act, render } from '@testing-library/react';
import type { TopGunClient } from '@topgunbuild/client';
import { TopGunProvider } from '../../TopGunProvider';
import { useHybridSearch } from '../useHybridSearch';
import { useVectorSearch } from '../useVectorSearch';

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
  ['useHybridSearch', useHybrid],
  ['useVectorSearch', useVector],
])('%s shows only what belongs to its client and map', (_name, useHook) => {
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
});
