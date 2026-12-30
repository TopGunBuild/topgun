import { EncryptionManager } from '../../../../client/src/crypto/EncryptionManager';
import { IDBAdapter } from '../../IDBAdapter';

const macrotask = () => new Promise<void>((resolve) => setImmediate(resolve));

const STORAGE_CALLS = [
  'get',
  'getMeta',
  'getAllKeys',
  'getAllMetaKeys',
  'getPendingOps',
  'put',
  'remove',
  'setMeta',
  'setMetaIfAbsent',
  'batchPut',
  'appendOpLog',
  'commitWrite',
  'deleteOp',
  'deleteOps',
] as const;

/**
 * Follows every encryption, decryption and call of an `IDBAdapter` from now on, until the
 * mocks are restored. The function it returns resolves once none runs and none has
 * started for a while: however long the machine takes for an encryption, which runs on
 * another thread, what follows from it has happened by then. A number of turns of the
 * event loop says nothing about that.
 */
export function followWork(): () => Promise<void> {
  const running = new Set<Promise<unknown>>();
  let started = 0;
  const follow = (owner: object, name: string) => {
    const target = owner as Record<string, (...args: unknown[]) => Promise<unknown>>;
    const real = target[name];
    jest.spyOn(target, name).mockImplementation(function (this: unknown, ...args) {
      started++;
      const call = real.apply(this, args);
      const ended = call.then(
        () => undefined,
        () => undefined,
      );
      running.add(ended);
      void ended.then(() => running.delete(ended));
      return call;
    });
  };
  follow(EncryptionManager, 'encrypt');
  follow(EncryptionManager, 'decrypt');
  for (const name of STORAGE_CALLS) follow(IDBAdapter.prototype, name);

  return async () => {
    for (let seen = -1; seen !== started || running.size > 0; ) {
      seen = started;
      await Promise.all(running);
      // Between the end of one call and the start of the next there are only microtasks
      // and the hand-over of a frame; a few turns are generous for both.
      for (let i = 0; i < 5; i++) await macrotask();
    }
  };
}
