import { TopGunClient } from '@topgunbuild/client';
import { IDBAdapter } from '@topgunbuild/adapters';

// Use environment variable for server URL
const WS_URL = import.meta.env.VITE_WS_URL || 'ws://localhost:8080';

// The dashboard can share its origin with the application it administers. A database of
// its own keeps it from sending the application's unsent writes as the admin. Named
// before the client is built, which opens the default one otherwise.
const storage = new IDBAdapter();
void storage.initialize('topgun_admin');

export const client = new TopGunClient({
  serverUrl: WS_URL,
  storage,
});

export const setAuthToken = (token: string) => {
  client.setAuthToken(token);
};

// Restore session from localStorage on module load
const savedToken = localStorage.getItem('topgun_admin_token');
if (savedToken) {
  setAuthToken(savedToken);
}
