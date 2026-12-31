import { HLC, LWWMap, ORMap } from '@topgunbuild/core';
import type { LWWRecord, ORMapRecord } from '@topgunbuild/core';
import { TopGunClient } from '../TopGunClient';
import { logger } from '../utils/logger';
import { Disk, Storage, settle } from './helpers/orMapHarness';

/**
 * How often a map tells its listeners of what the device had stored and of what the server
 * sent. Each time copies the whole map, so once per record freezes the page.
 */

const MAP = 'items';
const OTHER = 'others';
const HOUR = 3_600_000;

const server = new HLC('server');
const lwwRecord = (value: string, aheadMs = 0): LWWRecord<string> => {
  const stamp = server.now();
  return { value, timestamp: { ...stamp, millis: stamp.millis + aheadMs } };
};
const orRecord = (value: string): ORMapRecord<string> => {
  const timestamp = server.now();
  return { value, timestamp, tag: HLC.toString(timestamp) };
};
const names = (n: number) => Array.from({ length: n }, (_, i) => `k${i}`);

type AnyMap = LWWMap<string, string> | ORMap<string, string>;

/** The number of entries in every call a listener got. */
const listen = (map: AnyMap): number[] => {
  const calls: number[] = [];
  map.subscribe((entries: unknown[]) => void calls.push(entries.length));
  return calls;
};

describe('the listeners of a map', () => {
  let disk: Disk;
  let storage: Storage;
  let client: TopGunClient;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- the tests hand frames to the client's engine
  let engine: any;

  const start = async () => {
    storage = new Storage(disk);
    client = new TopGunClient({ storage });
    // eslint-disable-next-line @typescript-eslint/no-explicit-any -- as above
    engine = (client as any).syncEngine;
    await settle(8);
  };

  const storedLww = (records: Record<string, LWWRecord<string>>) => {
    for (const [key, record] of Object.entries(records)) disk.kv.set(`${MAP}:${key}`, record);
  };
  const storedOr = (n: number) =>
    disk.seedMap(MAP, Object.fromEntries(names(n).map((key) => [key, [orRecord('v')]])));

  const restored = async (kind: 'LWW' | 'OR') => {
    const isRunning = () =>
      kind === 'LWW' ? engine.lwwRestoreForgotten.has(MAP) : engine.orMapStorage.busy(MAP);
    for (let i = 0; i < 2_000 && isRunning(); i++) await settle(10);
    expect(isRunning()).toBeFalsy();
  };

  const open = (kind: 'LWW' | 'OR'): AnyMap =>
    kind === 'LWW' ? client.getMap<string, string>(MAP) : client.getORMap<string, string>(MAP);

  const leaf = (records: Record<string, LWWRecord<string>>) =>
    engine.handleServerMessage({
      type: 'SYNC_RESP_LEAF',
      payload: {
        mapName: MAP,
        path: '000',
        records: Object.entries(records).map(([key, record]) => ({ key, record })),
      },
    });

  beforeEach(() => {
    disk = new Disk();
    jest.spyOn(logger, 'error').mockImplementation(() => undefined);
  });

  afterEach(async () => {
    await client.close();
    jest.restoreAllMocks();
  });

  describe('while the stored map is read', () => {
    const seed = (kind: 'LWW' | 'OR', n: number) =>
      kind === 'LWW'
        ? storedLww(Object.fromEntries(names(n).map((key) => [key, lwwRecord('v')])))
        : storedOr(n);

    it.each(['LWW', 'OR'] as const)(
      '%s: are told in a few steps, the last of the whole map, also past one that throws',
      async (kind) => {
        seed(kind, 20_001);
        await start();
        const map = open(kind);
        map.subscribe(() => {
          throw new Error('a listener throws');
        });
        const calls = listen(map);
        await restored(kind);

        expect(calls).toEqual([1, 10, 100, 1_000, 10_000, 20_000, 20_001]);
        expect(Array.from(map.allKeys())).toEqual(names(20_001));
      },
    );

    it('LWW: the map ends as with the records merged one by one', async () => {
      seed('LWW', 300);
      storedLww({ gone: { ...lwwRecord(''), value: null } });
      await start();
      const map = client.getMap<string, string>(MAP);
      await restored('LWW');

      const reference = new LWWMap<string, string>(new HLC('reference'));
      for (const [key, record] of disk.kv) {
        reference.merge(key.slice(MAP.length + 1), record as LWWRecord<string>);
      }
      expect(map.getMerkleTree().getRootHash()).toBe(reference.getMerkleTree().getRootHash());
      expect([...map.entries()]).toEqual([...reference.entries()]);
      expect(map.getRecord('gone')?.value).toBeNull();
      expect(storage.entryWrites()).toEqual([]);
    });

    it.each(['LWW', 'OR'] as const)('%s: are not told of an empty store', async (kind) => {
      await start();
      const calls = listen(open(kind));
      await restored(kind);

      expect(calls).toEqual([]);
    });

    it('OR: are told once of the stored tombstones when the map holds something already', async () => {
      const removed = names(50).map(() => orRecord('v').tag);
      disk.seedMap(MAP, {}, { K: removed });
      await start();
      const map = client.getORMap<string, string>(MAP);
      map.add('mine', 'v');
      const calls = listen(map);
      await restored('OR');

      expect(calls).toEqual([1]);
      expect(map.getTombstones()).toEqual(removed);
    });

    it.each(['LWW', 'OR'] as const)(
      '%s: are told at once of a write of the device',
      async (kind) => {
        seed(kind, 5);
        await start();
        const last = storage.hold((call) => call.op === 'get' && call.key === `${MAP}:k4`);
        const map = open(kind);
        const calls = listen(map);
        await last.reached;
        expect(calls).toEqual([1]);
        // In the map as soon as they are read, before the step they are told in ends.
        expect(Array.from(map.allKeys())).toEqual(names(4));

        if (map instanceof LWWMap) map.set('mine', 'v');
        else map.add('mine', 'v');
        expect(calls).toEqual([1, 5]);

        last.open();
        await restored(kind);
        expect(calls).toEqual([1, 5, 6]);
      },
    );

    it('LWW: are told what was read before a read failed', async () => {
      seed('LWW', 5);
      await start();
      storage.gate = (call) => {
        if (call.op === 'get' && call.key === `${MAP}:k4`) throw new Error('unreadable');
      };
      const map = client.getMap<string, string>(MAP);
      const calls = listen(map);
      await restored('LWW');

      expect(calls).toEqual([1, 4]);
      expect([...map.allKeys()]).toEqual(names(4));
    });

    describe('and a key changes after it was read and before its step ends', () => {
      const openReadUpToLast = async () => {
        // The step of the first key is over, that of the second is not.
        storedLww({ first: lwwRecord('v'), k: lwwRecord('stored', HOUR), last: lwwRecord('v') });
        await start();
        const last = storage.hold((call) => call.op === 'get' && call.key === `${MAP}:last`);
        const map = client.getMap<string, string>(MAP);
        await last.reached;
        return { map, last };
      };

      it('a REMOVE of the server is not undone', async () => {
        const { map, last } = await openReadUpToLast();
        await engine.applyServerEvent(MAP, 'REMOVE', 'k');
        last.open();
        await restored('LWW');

        expect(map.getRecord('k')).toBeUndefined();
        expect(map.get('last')).toBe('v');
      });

      it('a server record with an earlier stamp does not replace it, in memory or on the disk', async () => {
        const { map, last } = await openReadUpToLast();
        const stored = disk.kv.get(`${MAP}:k`);
        await leaf({ k: lwwRecord('server') });
        last.open();
        await restored('LWW');

        expect(map.get('k')).toBe('stored');
        expect(disk.kv.get(`${MAP}:k`)).toEqual(stored);
      });

      it('OR: a value added in that time comes after the stored ones', async () => {
        disk.seedMap(MAP, {
          first: [orRecord('v')],
          k: [orRecord('stored')],
          last: [orRecord('v')],
        });
        await start();
        const last = storage.hold((call) => call.op === 'get' && call.key === `${MAP}:last`);
        const map = client.getORMap<string, string>(MAP);
        await last.reached;
        await engine.applyServerEvent(MAP, 'OR_ADD', 'k', undefined, orRecord('server'));
        map.add('k', 'mine');
        last.open();
        await restored('OR');

        expect(map.get('k')).toEqual(['stored', 'server', 'mine']);
      });

      it('a write that is acknowledged already is not replaced by a stored record with a later stamp', async () => {
        const { map, last } = await openReadUpToLast();
        const local = map.set('k', 'local');
        await settle();
        const [op] = engine.opLog;
        await engine.handleServerMessage({
          type: 'OP_ACK',
          payload: {
            lastId: op.id,
            results: [{ opId: op.id, success: true, achievedLevel: 'APPLIED' }],
          },
        });
        expect(engine.opLog).toEqual([]);
        last.open();
        await restored('LWW');

        expect(map.getRecord('k')).toBe(local);
        expect(map.get('last')).toBe('v');
      });
    });

    it('OR: the ops of an earlier session that are not sent yet are told in one call', async () => {
      const records = names(50).map((key) => ({ key, orRecord: orRecord('v') }));
      for (const [i, { key, orRecord: record }] of records.entries()) {
        disk.rows.set(i + 1, { id: i + 1, mapName: MAP, opType: 'OR_ADD', key, orRecord: record });
      }
      const apply = jest.spyOn(ORMap.prototype, 'apply');
      const told: number[] = [];
      apply.mockImplementationOnce(function (this: ORMap<unknown, unknown>, key, record) {
        // The engine opens the map itself, in the step that applies its ops.
        this.subscribe((entries) => void told.push(entries.length));
        return this.apply(key, record);
      });
      await start();

      expect(apply).toHaveBeenCalledTimes(51);
      expect(told).toEqual([50]);
    });
  });

  describe('of what the server sent', () => {
    const opened = async () => {
      await start();
      const map = client.getMap<string, string>(MAP);
      await restored('LWW');
      return map;
    };
    const many = (n: number, value = 'v') =>
      Object.fromEntries(names(n).map((key) => [key, lwwRecord(value)]));

    it('are told once of a leaf, and all of it is stored', async () => {
      const map = await opened();
      const calls = listen(map);
      const records = many(40);
      await leaf(records);

      expect(calls).toEqual([40]);
      for (const [key, record] of Object.entries(records)) {
        expect(disk.kv.get(`${MAP}:${key}`)).toEqual(record);
      }
    });

    it('are not told of a leaf the map holds already, and nothing is stored', async () => {
      const map = await opened();
      const records = many(40);
      await leaf(records);
      const calls = listen(map);
      const from = storage.calls.length;
      await leaf(records);

      expect(calls).toEqual([]);
      expect(storage.entryWrites(from)).toEqual([]);
    });

    it('a leaf is handed to the storage at once, so a write after it is the one that stays', async () => {
      const map = await opened();
      const handled = leaf(many(3));
      await Promise.resolve();
      const mine = map.set('k2', 'mine');
      await handled;
      await settle();

      expect(disk.kv.get(`${MAP}:k2`)).toEqual(mine);
    });

    it('are told of the records before a malformed one, and those are stored', async () => {
      const map = await opened();
      const calls = listen(map);
      const records = { ...many(2), bad: null as unknown as LWWRecord<string> };
      await leaf(records);

      expect(calls).toEqual([2]);
      expect([...disk.kv.keys()]).toEqual([`${MAP}:k0`, `${MAP}:k1`]);
    });

    it('one that throws stops neither the leaf nor its storing', async () => {
      const map = await opened();
      map.subscribe(() => {
        throw new Error('a listener throws');
      });
      const calls = listen(map);
      await leaf(many(40));

      expect(calls).toEqual([40]);
      expect(disk.kv.size).toBe(40);
    });

    it('one that throws at a server event does not keep its record from being stored', async () => {
      const map = await opened();
      map.subscribe(() => {
        throw new Error('a listener throws');
      });
      const calls = listen(map);
      await engine.handleServerMessage({
        type: 'SERVER_EVENT',
        payload: { mapName: MAP, eventType: 'PUT', key: 'k', record: lwwRecord('v') },
      });

      expect(calls).toEqual([1]);
      expect(disk.kv.has(`${MAP}:k`)).toBe(true);
    });

    it('are told once, per map, of a batch of events, and every event counts as applied', async () => {
      const map = await opened();
      await leaf(many(20));
      const others = client.getORMap<string, string>(OTHER);
      await settle(8);
      const calls = listen(map);
      const otherCalls = listen(others);
      const coverage = jest.spyOn(engine, 'applyMapCoverage');

      await engine.handleServerMessage({
        type: 'SERVER_BATCH_EVENT',
        payload: {
          events: [
            ...names(10).map((key) => ({ mapName: MAP, eventType: 'REMOVE', key })),
            ...names(10).map((key, i) => ({
              mapName: OTHER,
              eventType: 'OR_ADD',
              key,
              orRecord: orRecord('v'),
              epoch: i + 1,
            })),
            { mapName: MAP, eventType: 'PUT', key: 'new', record: lwwRecord('v') },
          ],
        },
      });

      expect(calls).toEqual([11]);
      expect(otherCalls).toEqual([10]);
      const reported = coverage.mock.calls.filter(([, epoch]) => (epoch as number) > 0);
      expect(reported).toEqual(names(10).map((_, i) => [OTHER, i + 1]));
      expect([...disk.kv.keys()].filter((key) => key.startsWith(OTHER))).toHaveLength(10);
    });

    it('events of a batch that cannot be stored: each is logged, the rest is applied, and no later one counts', async () => {
      const map = await opened();
      const error = jest.spyOn(logger, 'error').mockImplementation(() => undefined);
      const coverage = jest.spyOn(engine, 'applyMapCoverage');
      const unhandled = jest.fn();
      process.on('unhandledRejection', unhandled);
      storage.gate = (call) => {
        if (call.op === 'put' && /:k[13]$/.test(call.key)) throw new Error('the disk is full');
      };
      const last = storage.hold((call) => call.op === 'put' && call.key === `${MAP}:k4`);
      let isHandled = false;
      const handled = engine.handleServerMessage({
        type: 'SERVER_BATCH_EVENT',
        payload: {
          events: Object.entries(many(5)).map(([key, record], i) => ({
            mapName: MAP,
            eventType: 'PUT',
            key,
            record,
            epoch: i + 1,
          })),
        },
      });
      void handled.then(() => (isHandled = true));
      await settle(8);
      expect(isHandled).toBe(false);
      last.open();
      await handled;
      expect([...disk.kv.keys()]).toEqual([`${MAP}:k0`, `${MAP}:k2`, `${MAP}:k4`]);
      await settle();
      process.off('unhandledRejection', unhandled);

      expect([...map.allKeys()]).toEqual(names(5));
      expect(coverage.mock.calls).toEqual([[MAP, 1]]);
      const failed = error.mock.calls.filter(
        ([, text]) => text === 'Failed to store a server event',
      );
      expect(failed.map(([fields]) => (fields as unknown as { key: string }).key)).toEqual([
        'k1',
        'k3',
      ]);
      expect(unhandled).not.toHaveBeenCalled();
    });

    it('a batch of events for 20,000 maps is applied to each of them', async () => {
      await start();
      const maps = names(20_000).map((name) => {
        const map = new LWWMap<string, string>(engine.getHLC());
        engine.maps.set(name, map);
        return { name, calls: listen(map) };
      });
      await engine.handleServerMessage({
        type: 'SERVER_BATCH_EVENT',
        payload: {
          events: maps.map(({ name }) => ({
            mapName: name,
            eventType: 'PUT',
            key: 'k',
            record: lwwRecord('v'),
          })),
        },
      });

      expect(maps.filter(({ calls }) => calls.length !== 1)).toEqual([]);
    });

    it('are told once of an acknowledgement that settles many keys on other values', async () => {
      const map = await opened();
      for (const key of names(10)) map.set(key, 'mine');
      await settle();
      for (const [key, record] of Object.entries(many(10, 'theirs'))) {
        await engine.applyServerEvent(MAP, 'PUT', key, record);
      }
      const calls = listen(map);
      const ids: string[] = engine.opLog.map(({ id }: { id: string }) => id);
      await engine.handleServerMessage({
        type: 'OP_ACK',
        payload: {
          lastId: ids[9],
          results: ids.map((opId) => ({ opId, success: true, achievedLevel: 'APPLIED' })),
        },
      });

      expect(map.get('k9')).toBe('theirs');
      expect(calls).toEqual([10]);
    });

    it.each(['ORMAP_SYNC_RESP_LEAF', 'ORMAP_DIFF_RESPONSE'])(
      'OR: are told once of a %s',
      async (type) => {
        await start();
        const map = client.getORMap<string, string>(MAP);
        await restored('OR');
        const doomed = map.add('doomed', 'v');
        const calls = listen(map);
        await engine.handleServerMessage({
          type,
          payload: {
            mapName: MAP,
            path: '000',
            entries: [
              ...names(40).map((key) => ({ key, records: [orRecord('v')], tombstones: [] })),
              { key: 'doomed', records: [], tombstones: [doomed.tag] },
            ],
          },
        });

        expect(calls).toEqual([40]);
      },
    );
  });
});
