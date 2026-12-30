/**
 * The adapters by themselves, without a client: an answer is that of a database that was
 * asked, a write is stored whole or not at all, and a store keeps the salt of its key
 * (TG-SYNC-004 (f)). Everything here runs over the real `IDBAdapter`.
 */
import { webcrypto } from 'node:crypto';
import { IDBFactory } from 'fake-indexeddb';
import { EncryptedStorageAdapter, OpLogEntry, StorageMutation } from '@topgunbuild/client';
import { IDBAdapter } from '../IDBAdapter';

const DB = 'alone';
const SALT = '__topgun_enc_kdf__';
const wait = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));
/** 'waits', if the promise has not ended by itself after a while. */
const outcome = (promise: Promise<unknown>) =>
  Promise.race([
    promise.then(
      (value) => ({ value }),
      (error: Error) => ({ error: error.message }),
    ),
    wait(50).then(() => 'waits'),
  ]);

const realIndexedDB = globalThis.indexedDB;
const adapters: IDBAdapter[] = [];
const unhandled: unknown[] = [];
const onUnhandled = (reason: unknown) => unhandled.push(reason);

beforeAll(() => process.on('unhandledRejection', onUnhandled));
afterAll(() => {
  process.off('unhandledRejection', onUnhandled);
  globalThis.indexedDB = realIndexedDB;
});
beforeEach(() => {
  globalThis.indexedDB = new IDBFactory();
  unhandled.length = 0;
});
afterEach(async () => {
  jest.restoreAllMocks();
  await wait(5);
  for (const adapter of adapters.splice(0)) await adapter.close();
  expect(unhandled).toEqual([]);
});

function newAdapter(): IDBAdapter {
  const adapter = new IDBAdapter();
  adapters.push(adapter);
  return adapter;
}
async function openAdapter(): Promise<IDBAdapter> {
  const adapter = newAdapter();
  await adapter.initialize(DB);
  await adapter.waitForReady();
  return adapter;
}
const opOf = (key: string, value: unknown = 1): Omit<OpLogEntry, 'id'> => ({
  mapName: 'm',
  op: 'PUT',
  key,
  value,
  synced: 0,
});
/** Everything a database holds, but for its op rows only their keys. */
async function content() {
  const adapter = await openAdapter();
  return {
    records: (await adapter.getAllKeys()).sort(),
    meta: (await adapter.getAllMetaKeys()).sort(),
    ops: (await adapter.getPendingOps()).map((op) => op.key),
  };
}
const NOTHING = { records: [], meta: [], ops: [] };
const notStorable = () => 'a function cannot be stored';

describe('a read made before initialize()', () => {
  const reads: Array<[string, (adapter: IDBAdapter) => Promise<unknown>, unknown]> = [
    ['waitForReady', (a) => a.waitForReady(), undefined],
    ['get', (a) => a.get('k'), 'stored'],
    ['getMeta', (a) => a.getMeta('meta'), 'stored too'],
    ['getAllKeys', (a) => a.getAllKeys(), ['k']],
    ['getAllMetaKeys', (a) => a.getAllMetaKeys(), ['meta']],
    ['getPendingOps', async (a) => (await a.getPendingOps()).map((op) => op.key), ['op']],
    ['setMetaIfAbsent', (a) => a.setMetaIfAbsent('meta', 'new'), 'stored too'],
  ];

  it.each(reads)('%s waits, and answers what is stored', async (_name, read, stored) => {
    const seed = await openAdapter();
    await seed.put('k', 'stored');
    await seed.setMeta('meta', 'stored too');
    await seed.appendOpLog(opOf('op'));

    const adapter = newAdapter();
    const early = read(adapter);
    expect(await outcome(early)).toBe('waits');
    await adapter.initialize(DB);
    expect(await early).toEqual(stored);
  });

  it.each(reads)('%s rejects when the open fails, before and after', async (_name, read) => {
    jest.spyOn(indexedDB, 'open').mockImplementation(() => {
      throw new Error('the open failed');
    });
    const adapter = newAdapter();
    const early = outcome(read(adapter));
    await adapter.initialize(DB);
    expect(await early).toEqual({ error: 'the open failed' });
    expect(await outcome(read(adapter))).toEqual({ error: 'the open failed' });
  });
});

describe('a write of several entries that fails', () => {
  const kv = (key: string, value: unknown): StorageMutation => ({
    store: 'kv',
    type: 'put',
    key,
    value,
  });
  const meta = (key: string, value: unknown): StorageMutation => ({
    ...kv(key, value),
    store: 'meta',
  });
  type Write = (adapter: IDBAdapter) => Promise<unknown>;

  const refused: Array<[string, Write]> = [
    [
      'commitWrite, its second record',
      (a) => a.commitWrite([kv('a', 1), kv('b', notStorable)], opOf('a')),
    ],
    [
      'commitWrite, its meta entry',
      (a) => a.commitWrite([kv('a', 1), meta('b', notStorable)], opOf('a')),
    ],
    [
      'commitWrite, its op',
      (a) => a.commitWrite([kv('a', 1), meta('b', 1)], opOf('a', notStorable)),
    ],
    [
      'batchPut, its second entry',
      (a) =>
        a.batchPut(
          new Map<string, unknown>([
            ['a', 1],
            ['b', notStorable],
          ]),
        ),
    ],
  ];
  it.each(refused)('%s cannot be stored: nothing is', async (_name, write) => {
    await expect(write(await openAdapter())).rejects.toMatchObject({ name: 'DataCloneError' });
    expect(await content()).toEqual(NOTHING);
  });
  it.each(refused)(
    '%s cannot be stored, queued behind the open: nothing is',
    async (_name, write) => {
      const adapter = newAdapter();
      const written = expect(write(adapter)).rejects.toMatchObject({ name: 'DataCloneError' });
      await adapter.initialize(DB);
      await written;
      expect(await content()).toEqual(NOTHING);
    },
  );

  it('commitWrite whose op row is refused by the database: its own error, and nothing is stored', async () => {
    const adapter = await openAdapter();
    const id = await adapter.appendOpLog(opOf('first'));
    const taken = { ...opOf('second'), id } as Omit<OpLogEntry, 'id'>;
    await expect(adapter.commitWrite([kv('a', 1)], taken)).rejects.toMatchObject({
      name: 'ConstraintError',
    });
    expect(await content()).toEqual({ ...NOTHING, ops: ['first'] });
  });

  it('commitWrite returns the op-log id even if the caller empties the array right after', async () => {
    const adapter = await openAdapter();
    const mutations = [kv('m:k', 1)];
    const id = adapter.commitWrite(mutations, opOf('k'));
    // A caller that reuses the array must not change which id comes back.
    mutations.length = 0;
    expect(await id).toBe((await adapter.getPendingOps())[0].id);
  });

  it.each<[string, Write]>([
    ['commitWrite', (a) => a.commitWrite([kv('a', 1), kv('b', 2)], opOf('a'))],
    [
      'batchPut',
      (a) =>
        a.batchPut(
          new Map([
            ['a', 1],
            ['b', 2],
          ]),
        ),
    ],
    ['deleteOps', (a) => a.deleteOps([1, 2])],
    ['setMetaIfAbsent', (a) => a.setMetaIfAbsent('meta', 1)],
  ])(
    '%s, its transaction aborted under it: it rejects, and nothing has changed',
    async (_name, write) => {
      const adapter = await openAdapter();
      await adapter.appendOpLog(opOf('one'));
      await adapter.appendOpLog(opOf('two'));
      const transaction = IDBDatabase.prototype.transaction;
      const spy = jest.spyOn(IDBDatabase.prototype, 'transaction').mockImplementationOnce(function (
        this: IDBDatabase,
        ...args
      ) {
        const tx = transaction.apply(this, args);
        // As the browser does when the disk is full, with the requests still open.
        queueMicrotask(() => tx.abort());
        return tx;
      });
      await expect(write(adapter)).rejects.toMatchObject({ name: 'AbortError' });
      expect(spy).toHaveBeenCalledTimes(1);
      spy.mockRestore();
      expect(await content()).toEqual({ ...NOTHING, ops: ['one', 'two'] });
    },
  );
});

describe('setMetaIfAbsent', () => {
  it('stores the value once, over two connections, and tells both which one', async () => {
    const [one, two] = [await openAdapter(), await openAdapter()];
    expect(
      await Promise.all([one.setMetaIfAbsent('k', 'first'), two.setMetaIfAbsent('k', 'second')]),
    ).toEqual(['first', 'first']);
    expect(await two.getMeta('k')).toBe('first');
  });

  it.each([null, undefined])('a row that holds %s counts as none', async (value) => {
    const adapter = await openAdapter();
    await adapter.setMeta('k', value);
    expect(await adapter.setMetaIfAbsent('k', 'new')).toBe('new');
    expect(await adapter.getMeta('k')).toBe('new');
  });

  it.each([0, '', false])('a row that holds %p stays', async (value) => {
    const adapter = await openAdapter();
    await adapter.setMeta('k', value);
    expect(await adapter.setMetaIfAbsent('k', 'new')).toBe(value);
    expect(await adapter.getMeta('k')).toBe(value);
  });

  it('a value that cannot be stored: it rejects', async () => {
    const adapter = await openAdapter();
    await expect(adapter.setMetaIfAbsent('k', notStorable)).rejects.toMatchObject({
      name: 'DataCloneError',
    });
    expect(await content()).toEqual(NOTHING);
  });
});

describe('a store sealed by a passphrase', () => {
  const sealedOver = (inner: IDBAdapter) => EncryptedStorageAdapter.fromPassphrase(inner, 'pass');
  const saltRow = async () => (await openAdapter()).getMeta(SALT);

  it('a write made before initialize() keeps the salt, and what was sealed with it', async () => {
    const before = await sealedOver(await openAdapter());
    await before.put('old', 1);
    const salt = await saltRow();
    expect(salt).toBeDefined();

    const inner = newAdapter();
    const sealed = await sealedOver(inner);
    const written = sealed.put('new', 2);
    await wait(20);
    await sealed.initialize(DB);
    await written;
    expect(await saltRow()).toEqual(salt);
    for (const adapter of [sealed, await sealedOver(await openAdapter())]) {
      expect([await adapter.get('old'), await adapter.get('new')]).toEqual([1, 2]);
    }
  });

  it('a write whose open fails rejects, and no salt is written', async () => {
    jest.spyOn(indexedDB, 'open').mockImplementationOnce(() => {
      throw new Error('the open failed');
    });
    const sealed = await sealedOver(newAdapter());
    const written = expect(sealed.put('k', 1)).rejects.toThrow('the open failed');
    await sealed.initialize(DB);
    await written;
    await expect(sealed.put('k', 1)).rejects.toThrow('the open failed');
    expect(await content()).toEqual(NOTHING);
  });

  it('closed and never opened: close() ends, and a write that waited rejects', async () => {
    const sealed = await sealedOver(newAdapter());
    const written = outcome(sealed.put('k', 1));
    expect(await outcome(sealed.close())).toEqual({ value: undefined });
    expect(await written).toEqual({ error: 'IDBAdapter: the database is closed' });
  });

  it('close() waits for a write that is still making its key', async () => {
    const sealed = await sealedOver(newAdapter());
    void sealed.initialize(DB);
    const written = sealed.put('k', 1);
    await sealed.close();
    await written;
    expect(await (await sealedOver(await openAdapter())).get('k')).toBe(1);
  });

  /** Every order of up to three steps of one adapter and three of the other. */
  const orders = Array.from({ length: 64 }, (_, n) => n.toString(2).padStart(6, '0')).filter(
    (order) => order.replace(/0/g, '').length === 3,
  );
  it.each(orders)(
    'two first uses at once, their storage calls in the order %s: one key',
    async (order) => {
      // The strength of the key is not at issue, and every order derives three.
      const deriveKey = webcrypto.subtle.deriveKey.bind(webcrypto.subtle);
      jest
        .spyOn(globalThis.crypto.subtle, 'deriveKey')
        .mockImplementation(((algorithm: object, ...rest: unknown[]) =>
          (deriveKey as (...args: unknown[]) => unknown)(
            { ...algorithm, iterations: 1 },
            ...rest,
          )) as never);

      /** A first write whose calls for the salt run only when a step lets them. */
      const firstWrite = async (key: string) => {
        const inner = await openAdapter();
        const waiting: Array<() => Promise<unknown>> = [];
        for (const name of ['getMeta', 'setMeta', 'setMetaIfAbsent'] as const) {
          const call = (inner[name] as (...args: unknown[]) => Promise<unknown>).bind(inner);
          jest.spyOn(inner, name).mockImplementation(
            ((...args: unknown[]) =>
              new Promise((resolve, reject) => {
                waiting.push(() => call(...args).then(resolve, reject));
              })) as never,
          );
        }
        let isStored = false;
        const written = (await sealedOver(inner)).put(key, key).then(() => (isStored = true));
        const step = async () => {
          for (let i = 0; waiting.length === 0 && !isStored; i++) {
            if (i > 2_000) throw new Error(`${key} neither asks its storage nor ends`);
            await wait(1);
          }
          await waiting.shift()?.();
        };
        return { step, written };
      };
      const writes = [await firstWrite('one'), await firstWrite('two')];
      for (const who of order) await writes[Number(who)].step();
      await Promise.all(writes.map(({ written }) => written));

      const third = await sealedOver(await openAdapter());
      expect([await third.get('one'), await third.get('two')]).toEqual(['one', 'two']);
    },
  );
});
