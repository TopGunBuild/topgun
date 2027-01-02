import { createRequire } from 'node:module';
import { defineConfig } from 'tsup';

// The esbuild that tsup builds with, so the package needs no dependency of its own.
const require = createRequire(import.meta.url);
const esbuild = createRequire(require.resolve('tsup'))('esbuild');

// Only what the entry point reaches is published: some modules, and the tests of
// them, are kept in the repository without being part of the package.
const ENTRIES = ['src/index.ts', 'src/cluster/index.ts'];
const { metafile } = await esbuild.build({
  entryPoints: ENTRIES,
  bundle: true,
  packages: 'external',
  metafile: true,
  write: false,
  outdir: 'dist',
});

export default defineConfig({
  // The ES module keeps one file per source module. A bundler drops unused code
  // file by file (`sideEffects: false`), and the message schemas are calls at
  // the top level of a module, which it cannot drop from a file it needs: in a
  // single file they bring all of zod into every application.
  entry: Object.keys(metafile.inputs),
  format: ['cjs', 'esm'],
  esbuildOptions(options, { format }) {
    // `require` loads everything anyway, and without shared chunks every entry
    // would carry its own copy of what it imports.
    if (format === 'cjs') options.entryPoints = ENTRIES;
  },
  dts: { entry: ENTRIES },
  clean: true,
  sourcemap: true,
});
