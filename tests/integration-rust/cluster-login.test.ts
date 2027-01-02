/**
 * A cluster client against one real node: a login on an open connection ends it, and the client
 * has to connect again. It needs no formed cluster, so it does not stand with the tests that do.
 */
import { TopGunClient } from '@topgunbuild/client';
import { ClusterClient } from '../../packages/client/src/cluster';
import {
  createTestToken,
  MemoryStorageAdapter,
  spawnRustServer,
  waitForSync,
  waitUntil,
} from './helpers';

describe('Integration: a login on an open connection, one node', () => {
  test('a write made as the next user is acknowledged', async () => {
    const node = await spawnRustServer();
    const connection = new ClusterClient({ seedNodes: [`ws://localhost:${node.port}/ws`] });
    const client = new TopGunClient({ connection, storage: new MemoryStorageAdapter() });
    const write = async (by: string) => {
      client.getMap('logins').set(by, { by });
      // The op counts only once its commit resolved.
      await waitForSync(50);
      await waitUntil(
        () => client.getConnectionState() === 'CONNECTED' && client.getPendingOpsCount() === 0,
        10_000,
      );
    };
    try {
      client.setAuthToken(createTestToken('ann', ['ADMIN']));
      await write('ann');
      client.setAuthToken(createTestToken('bob', ['ADMIN']));
      await write('bob');
      expect(connection.getConnectedNodes()).toHaveLength(1);
    } finally {
      await client.close();
      await node.cleanup();
    }
  }, 60_000);
});
