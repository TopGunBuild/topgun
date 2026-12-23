import { defineConfig } from 'tsup';

export default defineConfig({
  // The ES module keeps one file per source module. A bundler drops unused code
  // file by file (`sideEffects: false`), and the message schemas are calls at
  // the top level of a module, which it cannot drop from a file it needs: in a
  // single file they bring all of zod into every application.
  entry: ['src/**/*.ts', '!src/**/__*__/**'],
  format: ['cjs', 'esm'],
  esbuildOptions(options, { format }) {
    // `require` loads everything anyway, and without shared chunks every entry
    // would carry its own copy of what it imports.
    if (format === 'cjs') options.entryPoints = ['src/index.ts'];
  },
  dts: { entry: 'src/index.ts' },
  clean: true,
  sourcemap: true,
});
