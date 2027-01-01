/** @jest-environment-options {"customExportConditions": ["node", "node-addons"]} */
import { act, cleanup, render, screen } from '@testing-library/react';
import React from 'react';
import { FakeSocket, emptyStorage } from './helpers/fakeServer';
import { LWWMap, HLC, ORMap } from '@topgunbuild/core';
import { TopGunClient } from '@topgunbuild/client';
import { TopGunProvider } from '../TopGunProvider';
import { useMap } from '../hooks/useMap';
import { useORMap } from '../hooks/useORMap';

/**
 * A page of a router is mounted on an open connection: its maps are asked for then and
 * stay live, also while the page is left and entered again (TG-SYNC-006).
 */

const hlc = new HLC('server');
const lww = new LWWMap<string, string>(hlc);
const or = new ORMap<string, string>(hlc);

/* eslint-disable @typescript-eslint/no-explicit-any -- frames of every type, read field by field */
/** The answer of a server that holds `lww` and `or` under the names `l` and `o`. */
function answer(frame: any): unknown {
  const payload = frame.payload ?? {};
  const mapName = frame.mapName ?? payload.mapName;
  const tree = mapName === 'l' ? lww.getMerkleTree() : or.getMerkleTree();
  const prefix = mapName === 'l' ? '' : 'ORMAP_';
  if (frame.type === `${prefix}SYNC_INIT`) {
    const rootHash = tree.getRootHash();
    return { type: `${prefix}SYNC_RESP_ROOT`, payload: { mapName, rootHash } };
  }
  if (frame.type !== `${prefix}MERKLE_REQ_BUCKET`) return undefined;
  const { path } = payload;
  const entries = tree.getNode(path)?.entries;
  if (!entries) {
    const buckets = tree.getBuckets(path);
    return { type: `${prefix}SYNC_RESP_BUCKETS`, payload: { mapName, path, buckets } };
  }
  const keys = [...entries.keys()];
  const leaf =
    mapName === 'l'
      ? { records: keys.map((key) => ({ key, record: lww.getRecord(key) })) }
      : { entries: keys.map((key) => ({ key, records: or.getRecords(key), tombstones: [] })) };
  return { type: `${prefix}SYNC_RESP_LEAF`, payload: { mapName, path, ...leaf } };
}

const send = FakeSocket.prototype.send;
beforeAll(() => {
  FakeSocket.prototype.send = function (data) {
    send.call(this, data);
    const said = answer(FakeSocket.frames[FakeSocket.frames.length - 1]);
    if (said) setTimeout(() => this.say(said), 1);
  };
});
afterAll(() => {
  FakeSocket.prototype.send = send;
});

const inits = () => FakeSocket.frames.filter((frame) => /SYNC_INIT/.test(frame.type));

function Page() {
  const map = useMap<string, string>('l');
  const list = useORMap<string, string>('o');
  const values = [...map.entries()].map(([, value]) => value);
  const shown = [...values, ...list.allKeys().flatMap((key) => list.get(key))];
  return <p>{shown.sort().join(' ')}</p>;
}

test('a page mounted on an open connection shows the content of its maps and every change', async () => {
  const client = new TopGunClient({ serverUrl: 'ws://fake', storage: emptyStorage() });
  const tree = (page: React.ReactNode) => <TopGunProvider client={client}>{page}</TopGunProvider>;
  try {
    lww.set('k', 'lww');
    or.add('k', 'or');
    const { rerender } = render(tree(null));
    await act(async () => {
      await client.start();
    });
    // The client is admitted: what it opens from here on is opened late.
    await act(async () => {
      while (client.getConnectionState() !== 'CONNECTED') {
        await new Promise((resolve) => setTimeout(resolve, 1));
      }
    });
    expect(inits()).toEqual([]);

    rerender(tree(<Page />));
    await screen.findByText('lww or');

    const event = (mapName: string, eventType: string, key: string, rest: object) =>
      FakeSocket.last.say({ type: 'SERVER_EVENT', payload: { mapName, eventType, key, ...rest } });
    rerender(tree(null));
    await act(async () => {
      event('l', 'PUT', 'away', { record: lww.set('away', 'away-lww') });
      event('o', 'OR_ADD', 'away', { orRecord: or.add('away', 'away-or') });
    });
    rerender(tree(<Page />));
    await screen.findByText('away-lww away-or lww or');
    expect(inits().map((frame) => frame.mapName)).toEqual(['l', 'o']);
  } finally {
    cleanup();
    await client.close();
  }
}, 15_000);
