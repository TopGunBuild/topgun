import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { TopGunClient } from '@topgunbuild/client';
import { useClient } from '../useClient';
import { useLocalStore } from './useExternalStore';

/** What the live search hooks need of `SearchHandle` and `HybridSearchHandle`. */
interface LiveSearchHandle {
  subscribe(callback: () => void): () => void;
  getSnapshot(): unknown[];
  getSnapshotMeta(): { answered: boolean; error: Error | null };
  dispose(): void;
}

interface LiveSearch {
  results: unknown[];
  loading: boolean;
  error: Error | null;
}

const IDLE: LiveSearch = { results: [], loading: false, error: null };
const WAITING: LiveSearch = { results: [], loading: true, error: null };

// By name, not by the client's enum: this package takes only types from the client.
const ANSWER_DUE = ['CONNECTING', 'AUTHENTICATING', 'SYNCING', 'CONNECTED'];
// A test's own client may tell no state: nobody is asked there.
export const isAnswerDue = (client: TopGunClient) =>
  ANSWER_DUE.includes(client.getConnectionState?.());

/**
 * One live search handle for each (client, map, text, options): made in an effect, and
 * disposed of when one of them changes or the text becomes empty.
 *
 * @param open - makes the handle; must be the same function in every render
 * @param optionsKey - the content of `options`: an object written in the call is new in every render
 */
export function useLiveSearch<O>(
  open: (client: TopGunClient, mapName: string, text: string, options: O) => LiveSearchHandle,
  mapName: string,
  text: string,
  options: O,
  optionsKey: string,
  debounceMs = 0,
  enabled?: boolean,
): LiveSearch {
  const client = useClient();

  // The text whose delay is over, with what it was typed for: a text kept from another client
  // or map is not sent to this one, which may be the session of another user.
  const [settled, setSettled] = useState({ text, client, mapName });
  const delayed = debounceMs > 0 && settled.client === client && settled.mapName === mapName;
  useEffect(() => {
    const settle = () => setSettled({ text, client, mapName });
    // Without a delay it is kept up too: a delay added later starts from the text of then.
    if (!delayed) return settle();
    const timer = setTimeout(settle, debounceMs);
    return () => clearTimeout(timer);
  }, [text, debounceMs, client, mapName]);
  const current = delayed ? settled.text : text;
  const query = enabled !== false && current.trim() ? current : '';

  // Its identity stands for the search: the same text typed again later is another one.
  const search = useMemo(
    () => ({ mapName, query, options, start: query && isAnswerDue(client) ? WAITING : IDLE }),
    [client, mapName, query, optionsKey],
  );

  const entryRef = useRef({ search, shown: search.start });
  // The connection of the server's client is not that of the browser's.
  const served = useMemo(() => ({ search, shown: WAITING }), [search]);
  const [entry, notify] = useLocalStore(
    useCallback(() => entryRef.current, []),
    () => served,
  );

  useEffect(() => {
    if (!search.query) return;
    const show = (shown: LiveSearch) => {
      entryRef.current = { search, shown };
      notify();
    };
    show(search.start);

    let handle: LiveSearchHandle;
    try {
      handle = open(client, search.mapName, search.query, search.options);
    } catch (err) {
      show({ ...IDLE, error: err instanceof Error ? err : new Error(String(err)) });
      return;
    }

    const refresh = () => {
      const { shown } = entryRef.current;
      const { answered, error } = handle.getSnapshotMeta();
      const rows = handle.getSnapshot();
      const results = rows.length > 0 ? rows : IDLE.results;
      // Once ended it stays so: a reconnect asks again, but the user has seen the end.
      const loading = shown.loading && !answered && isAnswerDue(client);
      if (results !== shown.results || loading !== shown.loading || error !== shown.error) {
        show({ results, loading, error });
      }
    };
    const stopState = client.onConnectionStateChange(refresh);
    const stopRows = handle.subscribe(refresh);
    return () => {
      stopState();
      stopRows();
      handle.dispose();
    };
  }, [client, open, search, notify]);

  if (!query) return IDLE;
  return entry.search === search ? entry.shown : search.start;
}
