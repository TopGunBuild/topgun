import { TopGunClient } from '@topgunbuild/client';
import { IDBAdapter } from '@topgunbuild/adapters';
import { loadTopGunUrl } from './envLoader';

/**
 * Creates a TopGunClient wired with an IndexedDB adapter and the env-configured
 * WebSocket URL. Each app passes its own dbName so IndexedDB state cannot bleed
 * between the todo and chat apps when both run simultaneously against the same
 * browser origin.
 *
 * The client is constructed synchronously; the IDBAdapter opens its database in the
 * background, so no await is needed here.
 */
export function createTopGunClient(dbName: string): TopGunClient {
  const adapter = new IDBAdapter();

  // The first initialize() decides the name of the database, so it stands before the
  // client is built: the client opens its storage in its constructor, under a default
  // name. Not awaited: a database that does not open is reported by the client.
  adapter.initialize(dbName).catch((err: unknown) => {
    console.error(`[TopGun] Failed to open IndexedDB "${dbName}":`, err);
  });

  const client = new TopGunClient({
    serverUrl: loadTopGunUrl(),
    storage: adapter,
  });

  return client;
}
