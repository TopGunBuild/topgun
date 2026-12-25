/**
 * LockManager - Handles distributed lock operations for SyncEngine
 *
 * Responsibilities:
 * - Asking for a lock and releasing it, each with one settled answer
 * - One lease per lock name: how long the client may believe it holds the lock
 * - Ending leases and requests when the connection is lost
 */

import type { LockRelease, LockRequest } from '@topgunbuild/core';
import { MAX_TIMER_MS } from '../SyncEngine';
import { logger } from '../utils/logger';
import type { ILockManager, LockLease, LockManagerConfig } from './types';

/**
 * How long past the end of the lease a request waits for its answer. This covers
 * realistic network round-trip and server processing latency.
 */
const ACQUIRE_RESPONSE_GRACE_MS = 5000;

/**
 * Fixed client-side timeout for lock release acknowledgment.
 * Releases are lighter-weight than acquisitions (no TTL timer setup server-side),
 * so a shorter fixed bound is appropriate. ACK disambiguation is handled via
 * debug-level logs rather than by adjusting this value.
 */
const RELEASE_RESPONSE_TIMEOUT_MS = 5000;

interface PendingLockRequest {
  /** End of the lease a grant for this request opens; 0 for a release. */
  until: number;
  /** Takes the lease of a grant, or whether the server confirmed a release. */
  settle: (answer: LockLease | boolean) => void;
  timer: ReturnType<typeof setTimeout>;
}

/**
 * LockManager implements ILockManager (TG-LOCK-001).
 */
export class LockManager implements ILockManager {
  private readonly config: LockManagerConfig;

  // Pending lock requests (single source of truth)
  private readonly pendingLockRequests: Map<string, PendingLockRequest> = new Map();

  /**
   * The newest lease of each name, kept after its end: the server answers a repeated
   * request with the same token and does not extend the lease, so only the token
   * shows that a grant is not a new lease.
   */
  private readonly leases: Map<string, LockLease> = new Map();

  constructor(config: LockManagerConfig) {
    this.config = config;
  }

  // ============================================
  // Public API
  // ============================================

  /**
   * Request a distributed lock. See {@link ILockManager.requestLock}.
   */
  public requestLock(name: string, requestId: string, ttl: number): Promise<LockLease> {
    // The server reads whole milliseconds only and does not answer anything else.
    const leaseMs = Math.ceil(ttl);
    if (!Number.isSafeInteger(leaseMs) || leaseMs <= 0) {
      const reason = 'Lock ttl must be a number of milliseconds above 0';
      logger.warn({ name, ttl }, reason);
      return Promise.reject(new Error(reason));
    }
    if (!this.config.isAuthenticated()) {
      return Promise.reject(new Error('Not connected or authenticated'));
    }

    return new Promise((resolve, reject) => {
      const timer = setTimeout(
        () => {
          this.pendingLockRequests.delete(requestId);
          reject(new Error('Lock request timed out waiting for server response'));
        },
        Math.min(leaseMs + ACQUIRE_RESPONSE_GRACE_MS, MAX_TIMER_MS),
      );

      this.pendingLockRequests.set(requestId, {
        // From the moment of sending: the server starts the lease later, so this end
        // can be early but never late.
        until: Date.now() + leaseMs,
        timer,
        settle: (answer) =>
          typeof answer === 'boolean' ? reject(new Error('Lock not granted')) : resolve(answer),
      });

      try {
        const sent = this.config.sendMessage({
          type: 'LOCK_REQUEST',
          payload: { requestId, name, ttl: leaseMs },
        } satisfies LockRequest);
        if (!sent) this.settle(requestId, false);
      } catch {
        this.settle(requestId, false);
      }
    });
  }

  /**
   * Release a distributed lock.
   *
   * Returns `true` only when the server responds with `LOCK_RELEASED { success: true }`.
   * Returns `false` for all other outcomes (no ACK, offline, send failure, server rejection).
   * Each failure path but a lost connection emits a `logger.debug` call with a distinct
   * `reason` code for diagnostics:
   *   - `timeout`      — no ACK arrived within RELEASE_RESPONSE_TIMEOUT_MS
   *   - `offline`      — client was not online when release was attempted
   *   - `send_failed`  — sendMessage returned false without throwing
   *   - `send_threw`   — sendMessage threw an exception
   *   - `server_rejected` — server responded success: false (emitted from handleLockReleased)
   *
   * @param name - Lock name
   * @param requestId - Unique request ID
   * @param fencingToken - Fencing token from lock grant
   * @returns Promise that resolves with true only on server success: true ACK
   */
  public releaseLock(name: string, requestId: string, fencingToken: number): Promise<boolean> {
    // The lease keeps its place here, so that a grant of the same token that is under
    // way is not taken for a new lock.
    const lease = this.leases.get(name);
    if (lease?.fencingToken === fencingToken) lease.until = 0;

    if (!this.config.isOnline()) {
      logger.debug({ name, requestId, reason: 'offline' }, 'LockManager: release not sent');
      return Promise.resolve(false);
    }

    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        logger.debug({ name, requestId, reason: 'timeout' }, 'LockManager: release ACK timeout');
        this.settle(requestId, false);
      }, RELEASE_RESPONSE_TIMEOUT_MS);

      this.pendingLockRequests.set(requestId, {
        until: 0,
        timer,
        settle: (answer) => resolve(answer === true),
      });

      try {
        const sent = this.config.sendMessage({
          type: 'LOCK_RELEASE',
          payload: { requestId, name, fencingToken },
        } satisfies LockRelease);
        if (!sent) {
          logger.debug(
            { name, requestId, reason: 'send_failed' },
            'LockManager: release send failed',
          );
          this.settle(requestId, false);
        }
      } catch (e) {
        logger.debug(
          { name, requestId, reason: 'send_threw', error: (e as Error).message },
          'LockManager: release send threw',
        );
        this.settle(requestId, false);
      }
    });
  }

  /**
   * Handle lock granted message from server.
   */
  public handleLockGranted(requestId: string, name: string, fencingToken: number): void {
    let lease = this.leases.get(name);
    if (lease?.fencingToken !== fencingToken) {
      // The server grants a new token only once it has freed the one before.
      if (lease) lease.until = 0;
      // A grant nobody waits for any more is kept too, as over: a later request would
      // otherwise date the same server lease from its own, later sending.
      lease = { fencingToken, until: this.pendingLockRequests.get(requestId)?.until ?? 0 };
      this.leases.set(name, lease);
    }
    this.settle(requestId, lease);
  }

  /**
   * Handle lock released message from server: the answer to a release, and the
   * refusal of an acquire.
   *
   * Empty requestId (fire-and-forget ACK) is a safe no-op — no pending-map lookup
   * is performed to avoid corruption.
   */
  public handleLockReleased(requestId: string, name: string, success: boolean): void {
    if (requestId === '') {
      logger.debug(
        { name, success },
        'LockManager: LOCK_RELEASED with empty requestId (fire-and-forget ACK)',
      );
      return;
    }
    if (!success) {
      logger.debug(
        { name, requestId, reason: 'server_rejected' },
        'LockManager: request rejected by server',
      );
    }
    this.settle(requestId, success);
  }

  /**
   * The server frees the locks of a connection with it, and counts the grants of a
   * name from 1 again after a restart, so no token of before means anything now.
   */
  public onConnectionLost(): void {
    for (const lease of this.leases.values()) lease.until = 0;
    this.leases.clear();
    for (const requestId of [...this.pendingLockRequests.keys()]) this.settle(requestId, false);
  }

  private settle(requestId: string, answer: LockLease | boolean): void {
    const pending = this.pendingLockRequests.get(requestId);
    if (!pending) return;
    this.pendingLockRequests.delete(requestId);
    clearTimeout(pending.timer);
    pending.settle(answer);
  }
}
