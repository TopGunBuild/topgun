import { useEffect, useMemo, useState } from 'react';
import type { TopGunClient } from '@topgunbuild/client';
import { useClient } from '../useClient';
import { isAnswerDue } from './useLiveSearch';

interface Answer<R> {
  /** Who was asked, and for which map: nobody else may see it. */
  client: TopGunClient;
  mapName: string;
  request: object;
  results: R[];
  error: Error | null;
}

/**
 * One search for each (client, map, `requestKey`), sent in an effect: once there is a connection,
 * and again on every new one, which may be the session of another user. `loading` ends with the
 * first answer or error and does not come back; what is shown stays until the next answer.
 *
 * What a render shows is decided in that render: rows of another client, which may be the session
 * of another user, or of another map never show, and neither do any while `skip` is set. While
 * another search of the same client and map is loading, the rows of the one before stay.
 *
 * @param requestKey - the content of the search: an object written in the call is new in every render
 */
export function useOneShotSearch<R>(
  mapName: string,
  skip: boolean,
  requestKey: string,
  send: (client: TopGunClient) => Promise<R[]>,
): { results: R[]; loading: boolean; error: Error | null } {
  const client = useClient();
  // Its identity stands for the search. It has an empty list of its own: the caller may change
  // the list it gets, and a shared one would show that to others.
  const request = useMemo(() => ({ noRows: [] as R[] }), [client, mapName, requestKey, skip]);
  const [answer, setAnswer] = useState<Answer<R> | null>(null);

  useEffect(() => {
    if (skip) {
      // Or its rows would be back while the next search is loading.
      setAnswer(null);
      return;
    }
    let turn = 0;
    let ended = false;
    const ask = () => {
      // No new connection answers what the one before was asked.
      const mine = ++turn;
      const connected = client.getConnectionState?.() === 'CONNECTED';
      // While a connection is being made, it is asked once it is there. Without one the client
      // says so, and that is the end, unless there is something to show already.
      if (!connected && (ended || isAnswerDue(client))) return;
      const show = (results: R[], error: Error | null) => {
        if (mine !== turn) return;
        ended = true;
        setAnswer({ client, mapName, request, results, error });
      };
      send(client).then(
        (results) => show(results, null),
        (err: unknown) => show(request.noRows, err instanceof Error ? err : new Error(String(err))),
      );
    };
    const stop = client.onConnectionStateChange?.(ask);
    ask();
    return () => {
      stop?.();
      turn++;
    };
    // `send` is new in every render; `request` changes with what it sends.
  }, [request]);

  const own = !skip && answer?.client === client && answer.mapName === mapName ? answer : null;
  const results = own?.results ?? request.noRows;
  const loading = !skip && own?.request !== request;
  const error = loading ? null : (own?.error ?? null);
  return useMemo(() => ({ results, loading, error }), [results, loading, error]);
}
