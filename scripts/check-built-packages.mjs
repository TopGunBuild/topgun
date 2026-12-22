#!/usr/bin/env node
/* eslint-disable no-console -- a command-line check reports to the console */
/**
 * Loads every published library from its built files, as an ES module and as
 * CommonJS, and runs a live query on a local client in both. The unit tests run
 * on the sources, where ts-jest settles how a CommonJS dependency is imported;
 * in the built ES module that is up to Node or the application's bundler.
 *
 * Needs `pnpm -r build`.
 */
import { createRequire } from 'node:module';

process.env.LOG_LEVEL ??= 'error';
const require = createRequire(import.meta.url);
const PACKAGES = ['core', 'client', 'adapters', 'react', 'adapter-better-auth', 'schema'];

const storage = () => {
  const never = () => undefined;
  const none = async () => [];
  return {
    initialize: async () => {},
    close: async () => {},
    get: async () => never(),
    getMeta: async () => never(),
    put: async () => {},
    remove: async () => {},
    setMeta: async () => {},
    batchPut: async () => {},
    getAllKeys: none,
    getPendingOps: none,
    appendOpLog: async () => 1,
    commitWrite: async () => 1,
    deleteOp: async () => {},
    markOpsSynced: async () => {},
  };
};

async function liveQuery({ TopGunClient }) {
  const client = new TopGunClient({ storage: storage() });
  let rows = [];
  const stop = client.query('notes', { sort: { n: 'asc' } }).subscribe((r) => (rows = r));
  const notes = client.getMap('notes');
  notes.set('b', { n: 2 });
  notes.set('a', { n: 1 });
  const deadline = Date.now() + 5_000;
  while (rows.length < 2 && Date.now() < deadline) await new Promise((r) => setTimeout(r, 10));
  stop();
  client.close();
  const keys = rows.map((r) => r._key).join();
  if (keys !== 'a,b') throw new Error(`a live query showed [${keys}], expected [a,b]`);
}

let failed = 0;
for (const [format, load] of [
  ['esm', (p) => import(new URL(`../packages/${p}/dist/index.mjs`, import.meta.url))],
  ['cjs', async (p) => require(`../packages/${p}/dist/index.js`)],
]) {
  for (const name of PACKAGES) {
    try {
      const loaded = await load(name);
      if (name === 'client') await liveQuery(loaded);
      console.log(`ok   ${format} ${name}`);
    } catch (err) {
      failed++;
      console.error(`FAIL ${format} ${name}: ${err?.stack ?? err}`);
    }
  }
}
process.exit(failed === 0 ? 0 : 1);
