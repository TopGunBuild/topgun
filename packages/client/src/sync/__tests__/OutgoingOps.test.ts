import type { OpLogEntry } from '../../SyncEngine';
import { OutgoingOps } from '../OutgoingOps';

const op = (id: number): OpLogEntry => ({
  id: String(id),
  mapName: 'm',
  opType: 'PUT',
  key: `k${id}`,
  timestamp: { millis: id, counter: 0, nodeId: 'n' },
  synced: false,
});

describe('OutgoingOps', () => {
  // The schedules of backlog.random.test.ts compare the rest with the op log.
  test('ops that needed two frames go at once when one leaves and what is left fits one', () => {
    const outgoing = new OutgoingOps();
    for (let id = 1; id <= 2; id++) {
      outgoing.added(op(id));
      expect(outgoing.next(0, false)?.ops).toHaveLength(1);
      outgoing.sent([String(id)], 0);
    }
    for (let id = 3; id <= 503; id++) outgoing.added(op(id));
    // Both places are taken.
    expect(outgoing.next(1, false)).toBeUndefined();
    outgoing.removed([outgoing.get('3')!]);
    const frame = outgoing.next(2, false);
    expect(frame?.whole).toBe(true);
    expect(frame?.ops).toHaveLength(500);
  });

  test('ops leave the log wherever they stand in it, in any order', () => {
    const outgoing = new OutgoingOps();
    for (let id = 1; id <= 10; id++) outgoing.added(op(id));
    outgoing.loaded([op(11), ...outgoing.log]);
    outgoing.removed(['7', '11', '3', '2', '10'].map((id) => outgoing.get(id)!));
    expect(outgoing.log.map(({ id }) => id)).toEqual(['1', '4', '5', '6', '8', '9']);
    expect(outgoing.get('3')).toBeUndefined();
    expect(outgoing.isPending('m\0k3\0')).toBe(false);
    expect(outgoing.isPending('m\0k4\0')).toBe(true);
    expect(outgoing.next(0, false)?.ops.map(({ id }) => id)).toEqual([
      '1',
      '4',
      '5',
      '6',
      '8',
      '9',
    ]);
  });
});
