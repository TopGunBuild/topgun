import type { ClockSource, HLC } from '@topgunbuild/core';
import { SyncEngine } from '../../SyncEngine';
import { TopGunClient } from '../../TopGunClient';

/**
 * Gives one participant its own wall clock, `offsetMs` away from the
 * process's, without touching the global `Date.now()`: several clients in one
 * process can then run with different clocks, as devices do.
 *
 * The engine's HLC is the only per-client wall clock with data semantics: it
 * mints LWW stamps and OR tags and decides client-side expiry. Timers,
 * heartbeats and token-expiry checks read `Date.now()` and stay unskewed.
 *
 * Call it before the participant's first map or write: a clock that has
 * already minted or received a stamp keeps it as its floor, so a negative
 * offset applied later would not show until the real clock passed it.
 */
export function setClockOffset(target: SyncEngine | TopGunClient, offsetMs: number): void {
  const engine: SyncEngine =
    target instanceof TopGunClient
      ? (target as unknown as { syncEngine: SyncEngine }).syncEngine
      : target;
  if (!(engine instanceof SyncEngine)) {
    throw new Error('setClockOffset: the target holds no SyncEngine');
  }
  const hlc: HLC = engine.getHLC();
  // HLC keeps its clock source and its floor private; the cast reaches them,
  // and the checks below fail loudly once the HLC's internals change.
  const internals = hlc as unknown as { clockSource: ClockSource; lastMillis: number };
  if (internals.lastMillis !== 0) {
    throw new Error('setClockOffset: the clock has already been used; apply the offset first');
  }

  const source: ClockSource = { now: () => Date.now() + offsetMs };
  internals.clockSource = source;

  if (hlc.getClockSource() !== source) {
    throw new Error('setClockOffset: the HLC no longer reads its clock source from `clockSource`');
  }
  const skew = hlc.getClockSource().now() - Date.now();
  if (Math.abs(skew - offsetMs) > 1000) {
    throw new Error(`setClockOffset: the clock reads ${skew} ms off, not ${offsetMs} ms`);
  }
}
