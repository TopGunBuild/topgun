#!/usr/bin/env node
/* eslint-disable no-console -- a command-line check reports to the console */
/**
 * Loads every published library from its built files, as an ES module and as
 * CommonJS, and runs a live query on a local client in both. The unit tests run
 * on the sources, where ts-jest settles how a CommonJS dependency is imported;
 * in the built ES module that is up to Node or the application's bundler.
 * Then bundles a client the way a browser application does, runs it, and fails
 * if the bundle is over budget or holds zod, which a client never calls.
 *
 * Needs `pnpm -r build`.
 */
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import { gzipSync } from 'node:zlib';

process.env.LOG_LEVEL ??= 'error';
const require = createRequire(import.meta.url);
const PACKAGES = ['core', 'client', 'adapters', 'react', 'adapter-better-auth', 'schema'];
// The size when this was set (78,191) plus 3%. Raise it only for a feature that is worth its bytes.
const BUNDLE_BUDGET_GZIP = 80_500;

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
  if (notes.get('a')?.n !== 1) throw new Error('a value just set was not read back');
  const deadline = Date.now() + 5_000;
  while (rows.length < 2 && Date.now() < deadline) await new Promise((r) => setTimeout(r, 10));
  stop();
  client.close();
  const keys = rows.map((r) => r._key).join();
  if (keys !== 'a,b') throw new Error(`a live query showed [${keys}], expected [a,b]`);
}

async function bundledClient() {
  // The esbuild that built the packages, so the check needs no dependency of its own.
  const esbuild = createRequire(require.resolve('tsup'))('esbuild');
  const { outputFiles, metafile } = await esbuild.build({
    stdin: {
      contents: `export { TopGunClient } from './client/dist/index.mjs';
                 export { IDBAdapter } from './adapters/dist/index.mjs';`,
      resolveDir: fileURLToPath(new URL('../packages', import.meta.url)),
    },
    bundle: true,
    minify: true,
    format: 'esm',
    platform: 'browser',
    target: 'es2020',
    define: { 'process.env.NODE_ENV': '"production"' },
    metafile: true,
    // Its warnings are about files outside node_modules, where an application has them.
    logLevel: 'error',
    write: false,
  });
  const code = Buffer.from(outputFiles[0].contents);
  const gzip = gzipSync(code, { level: 9 }).length;
  console.log(
    `     bundled client: ${code.length} bytes, ${gzip} gzip (budget ${BUNDLE_BUDGET_GZIP})`,
  );

  const problems = [];
  const zod = Object.entries(Object.values(metafile.outputs)[0].inputs)
    .filter(([file]) => file.includes('node_modules/zod/'))
    .reduce((sum, [, { bytesInOutput }]) => sum + bytesInOutput, 0);
  if (zod > 0) problems.push(`it holds ${zod} bytes of zod`);
  if (gzip > BUNDLE_BUDGET_GZIP)
    problems.push(`it is ${gzip - BUNDLE_BUDGET_GZIP} bytes over budget`);
  // The bundle has the browser's logger, which the client picks by this global.
  globalThis.window ??= globalThis;
  await liveQuery(await import(`data:text/javascript;base64,${code.toString('base64')}`)).catch(
    (err) => problems.push(`it does not run: ${err?.stack ?? err}`),
  );
  if (problems.length > 0) throw new Error(problems.join('; '));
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
try {
  await bundledClient();
  console.log('ok   bundled client');
} catch (err) {
  failed++;
  console.error(`FAIL bundled client: ${err?.message ?? err}`);
}
process.exit(failed === 0 ? 0 : 1);
