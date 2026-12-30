/**
 * Defines the possible states for the SyncEngine connection state machine.
 */
export enum SyncState {
  /** Before any connection attempt. A client without a server stays here. */
  INITIAL = 'INITIAL',
  /** WebSocket connection is being established */
  CONNECTING = 'CONNECTING',
  /** Connected, waiting for authentication response */
  AUTHENTICATING = 'AUTHENTICATING',
  /** Authenticated, performing initial data sync */
  SYNCING = 'SYNCING',
  /** Fully connected and synchronized */
  CONNECTED = 'CONNECTED',
  /** Intentionally or unexpectedly disconnected */
  DISCONNECTED = 'DISCONNECTED',
  /** Waiting before retry (exponential backoff) */
  BACKOFF = 'BACKOFF',
  /** Fatal error requiring manual intervention or reset */
  ERROR = 'ERROR',
}

/**
 * Defines valid state transitions for the SyncEngine FSM.
 * Each key is a current state, and the value is an array of valid target states.
 *
 * AUTHENTICATING, SYNCING and CONNECTED → CONNECTING: new credentials replace the
 * connection. Nobody went offline, so no DISCONNECTED is between the two.
 */
export const VALID_TRANSITIONS: Record<SyncState, SyncState[]> = {
  // To DISCONNECTED: a client without a server, which never connects, is closed.
  [SyncState.INITIAL]: [SyncState.CONNECTING, SyncState.DISCONNECTED],
  [SyncState.CONNECTING]: [
    SyncState.AUTHENTICATING,
    SyncState.BACKOFF,
    SyncState.ERROR,
    SyncState.DISCONNECTED,
  ],
  [SyncState.AUTHENTICATING]: [
    SyncState.CONNECTING,
    SyncState.SYNCING,
    SyncState.BACKOFF,
    SyncState.ERROR,
    SyncState.DISCONNECTED,
  ],
  [SyncState.SYNCING]: [
    SyncState.CONNECTING,
    SyncState.CONNECTED,
    SyncState.BACKOFF,
    SyncState.ERROR,
    SyncState.DISCONNECTED,
  ],
  [SyncState.CONNECTED]: [
    SyncState.SYNCING,
    SyncState.CONNECTING,
    SyncState.DISCONNECTED,
    SyncState.BACKOFF,
  ],
  // DISCONNECTED/BACKOFF → ERROR: the reconnect loop runs while DISCONNECTED, so a
  // terminal give-up (a finite reconnect cap is exhausted) must be able to surface
  // ERROR from there. Without this the "gave up" signal would be silently dropped.
  [SyncState.DISCONNECTED]: [
    SyncState.CONNECTING,
    SyncState.BACKOFF,
    SyncState.INITIAL,
    SyncState.ERROR,
  ],
  [SyncState.BACKOFF]: [
    SyncState.CONNECTING,
    SyncState.DISCONNECTED,
    SyncState.INITIAL,
    SyncState.ERROR,
  ],
  [SyncState.ERROR]: [SyncState.INITIAL],
};

/**
 * Helper function to check if a transition is valid
 */
export function isValidTransition(from: SyncState, to: SyncState): boolean {
  return VALID_TRANSITIONS[from]?.includes(to) ?? false;
}
