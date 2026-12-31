import { HLC } from '../HLC';
import { LWWMap } from '../LWWMap';
import { ORMap } from '../ORMap';

/**
 * Who is told of a change of a map, and how often. A notification copies the whole map, so
 * a batch of n records with a notification for each is quadratic.
 */

type Entries = Array<[string, unknown]>;

interface Subject {
  subscribe(listener: (entries: Entries) => void): () => void;
  /** Runs `change` while the listeners are held. */
  together<T>(change: () => T): T;
  silently(change: () => void): void;
  tell(): void;
  /** Takes the server's record of the key. */
  take(key: string): unknown;
  /** A write of this device. */
  write(key: string): void;
  /** How often the content was copied for the listeners. */
  copies(): number;
}

const held = <T>(map: { hold(): () => void }, change: () => T): T => {
  const release = map.hold();
  try {
    return change();
  } finally {
    release();
  }
};

const server = new HLC('server');

const lww = (): Subject => {
  const map = new LWWMap<string, string>(new HLC('device'));
  const copies = jest.spyOn(map, 'entries');
  return {
    subscribe: (listener) => map.subscribe(listener),
    together: (change) => held(map, change),
    silently: (change) => map.silently(change),
    tell: () => map.tell(),
    take: (key) => map.merge(key, { value: 'v', timestamp: server.now() }),
    write: (key) => void map.set(key, 'v'),
    copies: () => copies.mock.calls.length,
  };
};

const or = (): Subject => {
  const map = new ORMap<string, string>(new HLC('device'));
  const copies = jest.spyOn(map, 'allKeys');
  return {
    subscribe: (listener) => map.subscribe(listener),
    together: (change) => held(map, change),
    silently: (change) => map.silently(change),
    tell: () => map.tell(),
    take: (key) => {
      const timestamp = server.now();
      return map.apply(key, { value: 'v', timestamp, tag: HLC.toString(timestamp) });
    },
    write: (key) => void map.add(key, 'v'),
    copies: () => copies.mock.calls.length,
  };
};

const names = (n: number) => Array.from({ length: n }, (_, i) => `k${i}`);

describe.each([
  ['LWWMap', lww],
  ['ORMap', or],
])('%s: the listeners of a change', (_name, make) => {
  /** The keys of every call a listener got. */
  const listen = (map: Subject): string[][] => {
    const calls: string[][] = [];
    map.subscribe((entries) => void calls.push(entries.map(([key]) => key)));
    return calls;
  };

  it('are told once of a batch, of all of it, and the map is copied once', () => {
    const map = make();
    const calls = listen(map);

    map.together(() => names(50).forEach((key) => map.take(key)));

    expect(calls).toEqual([names(50)]);
    expect(map.copies()).toBe(1);
  });

  it('are not told of a batch that changed nothing', () => {
    const map = make();
    const calls = listen(map);

    expect(map.together(() => 'nothing')).toBe('nothing');

    expect(calls).toEqual([]);
  });

  it('are told once at the end of the outermost batch', () => {
    const map = make();
    const calls = listen(map);

    map.together(() => {
      map.take('a');
      map.together(() => map.take('b'));
      expect(calls).toEqual([]);
      map.take('c');
    });

    expect(calls).toEqual([['a', 'b', 'c']]);
  });

  it('are told what a batch did before it threw, and of the next change at once', () => {
    const map = make();
    const calls = listen(map);

    expect(() =>
      map.together(() => {
        map.take('a');
        throw new Error('a bad record');
      }),
    ).toThrow('a bad record');
    expect(calls).toEqual([['a']]);

    map.write('b');
    expect(calls).toEqual([['a'], ['a', 'b']]);
  });

  it('one that throws at a batch: the batch gives its result and the others are told', () => {
    const map = make();
    map.subscribe(() => {
      throw new Error('a listener throws');
    });
    const calls = listen(map);

    expect(map.together(() => map.take('a'))).toBe(true);

    expect(calls).toEqual([['a']]);
  });

  it('one that throws at a single change: the others are told, then the caller hears of it', () => {
    const map = make();
    map.subscribe(() => {
      throw new Error('a listener throws');
    });
    const calls = listen(map);

    expect(() => map.write('a')).toThrow('a listener throws');

    expect(calls).toEqual([['a']]);
  });

  it.each(['a write', 'a batch'])('one that answers with %s: everybody ends on it', (kind) => {
    const map = make();
    const first = listen(map);
    map.subscribe((entries) => {
      if (entries.length > 1) return;
      if (kind === 'a write') map.write('answer');
      else map.together(() => map.take('answer'));
    });
    const last = listen(map);

    map.together(() => map.take('a'));

    expect(first).toEqual([['a'], ['a', 'answer']]);
    // Not told of the state without the answer after the one with it.
    expect(last).toEqual([['a', 'answer']]);
  });

  it('are told at once of each write of the device', () => {
    const map = make();
    const calls = listen(map);

    map.write('a');
    expect(calls).toEqual([['a']]);
    map.write('b');
    expect(calls).toEqual([['a'], ['a', 'b']]);
  });

  it('are not told of silent changes until they are asked to be, and then once', () => {
    const map = make();
    const calls = listen(map);

    names(50).forEach((key) => map.silently(() => map.take(key)));
    expect(calls).toEqual([]);

    map.tell();
    map.tell();
    expect(calls).toEqual([names(50)]);
    expect(map.copies()).toBe(1);
  });

  it.each(['a write', 'a batch'])('are told of silent changes with %s that follows', (kind) => {
    const map = make();
    const calls = listen(map);

    map.silently(() => map.take('a'));
    if (kind === 'a write') map.write('b');
    else map.together(() => map.take('b'));
    expect(calls).toEqual([['a', 'b']]);

    map.tell();
    expect(calls).toEqual([['a', 'b']]);
  });

  it('are not told of silent changes by a batch that changed nothing', () => {
    const map = make();
    const calls = listen(map);

    map.silently(() => map.take('a'));
    map.together(() => undefined);
    expect(calls).toEqual([]);

    map.tell();
    expect(calls).toEqual([['a']]);
  });

  it('are told at once of the change after a silent one that threw', () => {
    const map = make();
    const calls = listen(map);

    expect(() =>
      map.silently(() => {
        map.take('a');
        throw new Error('a bad record');
      }),
    ).toThrow('a bad record');
    map.write('b');
    expect(calls).toEqual([['a', 'b']]);
  });

  it('one that throws when told of silent changes: the others are told, and the caller goes on', () => {
    const map = make();
    map.subscribe(() => {
      throw new Error('a listener throws');
    });
    const calls = listen(map);

    map.silently(() => map.take('a'));
    map.tell();

    expect(calls).toEqual([['a']]);
  });
});
