import { MAX_TRACKED_ORIGINS, OpOrigins } from '../OpOrigins';

const HEX32 = /^[0-9a-f]{32}$/;

/** Commit a row under the current origin and return its id. */
function commit(origins: OpOrigins, id: number): string {
  const handle = origins.commitStarted(origins.current);
  origins.commitReturned(handle, String(id));
  return String(id);
}

function settle(origins: OpOrigins, ...ids: number[]): void {
  origins.accepted(ids.map(String));
  origins.deleted(ids.map(String));
}

describe('OpOrigins', () => {
  const realCrypto = globalThis.crypto;
  afterEach(() => {
    Object.defineProperty(globalThis, 'crypto', { value: realCrypto, configurable: true });
    jest.restoreAllMocks();
  });

  describe('mint', () => {
    test('an origin is 32 lowercase hex from getRandomValues', () => {
      const spy = jest.spyOn(globalThis.crypto, 'getRandomValues');
      const origins = new OpOrigins();
      expect(origins.current).toMatch(HEX32);
      expect(spy).toHaveBeenCalledTimes(1);
    });

    test('no Math.random fallback', () => {
      const random = jest.spyOn(Math, 'random');
      Object.defineProperty(globalThis, 'crypto', { value: undefined, configurable: true });
      const origins = new OpOrigins();
      expect(origins.current).toBeUndefined();
      expect(random).not.toHaveBeenCalled();
    });

    test('a getRandomValues that throws at construction leaves the engine without an origin for life', () => {
      Object.defineProperty(globalThis, 'crypto', {
        value: {
          getRandomValues: () => {
            throw new Error('no entropy');
          },
        },
        configurable: true,
      });
      const origins = new OpOrigins();
      expect(origins.current).toBeUndefined();
      Object.defineProperty(globalThis, 'crypto', { value: realCrypto, configurable: true });
      origins.commitRejected(origins.commitStarted(origins.current));
      expect(origins.current).toBeUndefined();
      expect(origins.floors()).toEqual({});
    });

    test('a getRandomValues that throws at a rotation: no current origin, earlier floors still reported', () => {
      const origins = new OpOrigins();
      const first = origins.current!;
      commit(origins, 1);
      commit(origins, 2);
      settle(origins, 1);
      Object.defineProperty(globalThis, 'crypto', {
        value: {
          getRandomValues: () => {
            throw new Error('gone');
          },
        },
        configurable: true,
      });
      origins.notAccepted('2');
      expect(origins.current).toBeUndefined();
      expect(origins.floors()).toEqual({ [first]: 2 });
    });
  });

  describe('settled and floor', () => {
    test('the floor passes an id only after its ack and its delete', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      commit(origins, 1);
      expect(origins.floors()).toEqual({ [o]: 1 });
      origins.accepted(['1']);
      expect(origins.floors()).toEqual({ [o]: 1 });
      origins.deleted(['1']);
      expect(origins.floors()).toEqual({ [o]: 2 });
    });

    test('a delete resolved for an id this engine did not see accepted settles nothing', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      commit(origins, 1);
      origins.deleted(['1']);
      expect(origins.floors()).toEqual({ [o]: 1 });
    });

    test('a refused, evicted or discarded id pins its origin and a later delete settles nothing', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      commit(origins, 1);
      origins.notAccepted('1');
      origins.deleted(['1']);
      origins.accepted(['1']);
      origins.deleted(['1']);
      expect(origins.floors()).toEqual({ [o]: 1 });
    });

    test('the floor is bounded while a commit of that origin is unreturned', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      const five = origins.commitStarted(o);
      const six = origins.commitStarted(o);
      origins.commitReturned(six, '6');
      settle(origins, 6);
      // Nothing was issued before the commit of 5 started: no floor yet.
      expect(origins.floors()[o] ?? 0).toBeLessThanOrEqual(5);
      origins.commitReturned(five, '5');
      expect(origins.floors()).toEqual({ [o]: 5 });
    });

    test('out of order with an earlier id: the floor stays at M0 + 1 while 5 is in flight', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      commit(origins, 4);
      settle(origins, 4);
      expect(origins.floors()).toEqual({ [o]: 5 });
      const five = origins.commitStarted(o);
      const six = origins.commitStarted(o);
      origins.commitReturned(six, '6');
      settle(origins, 6);
      expect(origins.floors()).toEqual({ [o]: 5 });
      origins.commitReturned(five, '5');
      settle(origins, 5);
      expect(origins.floors()).toEqual({ [o]: 7 });
    });

    test('an engine that always has a commit in flight still raises its floor', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      let previous = origins.commitStarted(o);
      for (let id = 1; id <= 5; id++) {
        const next = origins.commitStarted(o);
        origins.commitReturned(previous, String(id));
        settle(origins, id);
        previous = next;
      }
      // M0 of the commit still in flight is 4 (it started before 5 returned).
      expect(origins.floors()).toEqual({ [o]: 5 });
    });

    test('a rejected commit freezes its origin floor for good and rotates it', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      commit(origins, 1);
      settle(origins, 1);
      const before = origins.commitStarted(o);
      const ghost = origins.commitStarted(o);
      origins.commitRejected(ghost); // its row may be 3, written all the same
      expect(origins.current).not.toBe(o);
      expect(origins.current).toMatch(HEX32);
      origins.commitReturned(before, '4');
      settle(origins, 4);
      expect(origins.floors()[o]).toBe(2);
    });

    test('commits that return in another order than their ids: the floor is the smallest', () => {
      const origins = new OpOrigins();
      const [first, second] = [
        origins.commitStarted(origins.current),
        origins.commitStarted(origins.current),
      ];
      origins.commitReturned(second, '2');
      origins.commitReturned(first, '1');
      commit(origins, 3);
      expect(Object.values(origins.floors())).toEqual([1]);
    });

    test('a floor never decreases', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      commit(origins, 10);
      settle(origins, 10);
      expect(origins.floors()).toEqual({ [o]: 11 });
      commit(origins, 3); // out of contract: below the reported floor
      expect(origins.floors()).toEqual({ [o]: 11 });
    });

    test('an origin with a non-decimal id is never reported', () => {
      const origins = new OpOrigins();
      commit(origins, 1);
      origins.commitReturned(origins.commitStarted(origins.current), 'row-7');
      settle(origins, 1);
      expect(origins.floors()).toEqual({});
    });

    test('an ack or delete reported for an id before it is issued settles nothing', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      const slow = origins.commitStarted(o);
      settle(origins, 1); // the load-race copy of row 1 acked and deleted
      origins.commitReturned(slow, '1');
      expect(origins.floors()).toEqual({ [o]: 1 });
      settle(origins, 1); // the original entry acked and deleted
      expect(origins.floors()).toEqual({ [o]: 2 });
    });

    test('a floor is computed over more than 150 000 unsettled ids', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      // The first commit stays unreturned with no id issued before it, so no floor
      // is computed until it returns, over every id issued meanwhile.
      const first = origins.commitStarted(o);
      for (let id = 2; id <= 150_002; id++) {
        origins.commitReturned(origins.commitStarted(o), String(id));
      }
      origins.commitReturned(first, '1');
      expect(origins.floors()).toEqual({ [o]: 1 });
      settle(origins, 1);
      expect(origins.floors()).toEqual({ [o]: 2 });
    });

    test('rise callback fires only when a floor rises', () => {
      const onRise = jest.fn();
      const origins = new OpOrigins(onRise);
      commit(origins, 1);
      expect(onRise).toHaveBeenCalledTimes(1);
      origins.accepted(['1']);
      expect(onRise).toHaveBeenCalledTimes(1);
      origins.deleted(['1']);
      expect(onRise).toHaveBeenCalledTimes(2);
    });
  });

  describe('rotation and bound', () => {
    test('a refusal of a current-origin op rotates; the old floor stays at the refused id', () => {
      const origins = new OpOrigins();
      const o = origins.current!;
      commit(origins, 1);
      origins.notAccepted('1');
      const next = origins.current!;
      expect(next).toMatch(HEX32);
      expect(next).not.toBe(o);
      commit(origins, 2);
      settle(origins, 2);
      expect(origins.floors()).toEqual({ [o]: 1, [next]: 3 });
    });

    test('a refusal of an op of an older own origin does not rotate', () => {
      const origins = new OpOrigins();
      commit(origins, 1);
      commit(origins, 2);
      origins.notAccepted('2');
      const current = origins.current;
      origins.notAccepted('1');
      expect(origins.current).toBe(current);
    });

    test('an id this engine did not issue rotates nothing', () => {
      const origins = new OpOrigins();
      const o = origins.current;
      origins.notAccepted('42');
      expect(origins.current).toBe(o);
    });

    test('takeMinted names every origin minted, those no longer tracked included', () => {
      const origins = new OpOrigins();
      const all = [origins.current!];
      for (let id = 1; id <= MAX_TRACKED_ORIGINS + 1; id++) {
        commit(origins, id);
        origins.notAccepted(String(id));
        all.push(origins.current!);
      }
      expect([...origins.takeMinted()]).toEqual(all);
    });

    test('the 65th origin forgets the oldest non-current one, which is never reported again', () => {
      const origins = new OpOrigins();
      const first = origins.current!;
      commit(origins, 1);
      settle(origins, 1);
      let id = 2;
      for (let i = 0; i < MAX_TRACKED_ORIGINS - 1; i++) {
        commit(origins, id);
        origins.notAccepted(String(id++));
      }
      expect(Object.keys(origins.floors())).toContain(first);
      commit(origins, id);
      origins.notAccepted(String(id++));
      const floors = origins.floors();
      expect(Object.keys(floors)).not.toContain(first);
      expect(Object.keys(floors)).toHaveLength(MAX_TRACKED_ORIGINS - 1);
      expect(origins.current).toMatch(HEX32);
    });
  });
});
