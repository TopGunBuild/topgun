import { readFileSync } from 'fs';
import { join } from 'path';
import * as ts from 'typescript';

/**
 * The dashboard is served under `/admin/`, so it can share its origin, and with it every
 * IndexedDB database, with the application it administers. On the application's database it
 * would send the application's unsent writes under the admin's token.
 */
it('names a database of its own before the client opens the default one', () => {
  const source = readFileSync(join(__dirname, '../lib/client.ts'), 'utf8');
  // `import.meta` exists only in a module, which this runner does not load.
  const { outputText } = ts.transpileModule(source.replace('import.meta.env', '({})'), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 },
  });
  const opened: string[] = [];
  class IDBAdapter {
    initialize = async (name: string) => void opened.push(name);
  }
  class TopGunClient {
    constructor({ storage }: { storage: IDBAdapter }) {
      void storage.initialize('topgun_offline_db');
    }
  }
  new Function('require', 'exports', 'localStorage', outputText)(
    () => ({ IDBAdapter, TopGunClient }),
    {},
    { getItem: () => null },
  );
  expect(opened).toEqual(['topgun_admin', 'topgun_offline_db']);
});
