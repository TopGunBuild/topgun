import { HLC } from '../HLC';
import { LWWMap } from '../LWWMap';

describe('LWWMap (Last-Write-Wins CRDT)', () => {
  let hlc: HLC;
  let map: LWWMap<string, string>;

  beforeEach(() => {
    hlc = new HLC('test-node');
    map = new LWWMap(hlc);
  });

  test('should set and get values', () => {
    map.set('key1', 'value1');
    expect(map.get('key1')).toBe('value1');
  });

  test('should handle removal', () => {
    map.set('key1', 'value1');
    map.remove('key1');
    expect(map.get('key1')).toBeUndefined();
    // Record should still exist as tombstone
    const record = map.getRecord('key1');
    expect(record).toBeDefined();
    expect(record?.value).toBeNull();
  });

  test('should resolve conflicts by timestamp (Last Write Wins)', () => {
    const hlc1 = new HLC('node1');
    const hlc2 = new HLC('node2');

    const map1 = new LWWMap<string, string>(hlc1);

    // Advance HLC clocks so they're in a defined state (timestamps not used directly below,
    // but advancing ensures the HLC state is initialized before we create manual records).
    hlc1.now();
    hlc2.now();

    // Record 1: Earlier
    const record1 = {
      value: 'val1',
      timestamp: { millis: 100, counter: 0, nodeId: 'A' },
    };

    // Record 2: Later
    const record2 = {
      value: 'val2',
      timestamp: { millis: 200, counter: 0, nodeId: 'B' },
    };

    // Apply Record 1
    map1.merge('key', record1);
    expect(map1.get('key')).toBe('val1');

    // Apply Record 2 (Newer)
    map1.merge('key', record2);
    expect(map1.get('key')).toBe('val2'); // Should switch to val2

    // Apply Record 1 again (Older)
    map1.merge('key', record1);
    expect(map1.get('key')).toBe('val2'); // Should STAY val2 (LWW)
  });

  test('should resolve ties using nodeId (convergence)', () => {
    const map1 = new LWWMap<string, string>(hlc);

    // Same time, different nodes
    // Node 'B' > Node 'A' lexicographically
    const recordA = {
      value: 'valA',
      timestamp: { millis: 100, counter: 0, nodeId: 'A' },
    };
    const recordB = {
      value: 'valB',
      timestamp: { millis: 100, counter: 0, nodeId: 'B' },
    };

    map1.merge('key', recordA);
    map1.merge('key', recordB);

    expect(map1.get('key')).toBe('valB'); // B wins

    // Try reverse order
    const map2 = new LWWMap<string, string>(hlc);
    map2.merge('key', recordB);
    map2.merge('key', recordA);

    expect(map2.get('key')).toBe('valB'); // B still wins
  });

  test('should prune tombstones correctly', () => {
    // 1. Set item
    map.set('key1', 'value1');

    // 2. Remove item (create tombstone)
    const tombstoneRecord = map.remove('key1');
    expect(map.get('key1')).toBeUndefined();
    expect(map.getRecord('key1')).toBeDefined();
    expect(map.getRecord('key1')?.value).toBeNull();

    // 3. Create a timestamp strictly older than the tombstone
    // tombstone.timestamp is "now".
    const olderTimestamp = {
      millis: tombstoneRecord.timestamp.millis - 1000,
      counter: 0,
      nodeId: 'test-node',
    };

    // 4. Prune with older timestamp -> Should NOT remove
    const prunedKeys1 = map.prune(olderTimestamp);
    expect(prunedKeys1).toEqual([]);
    expect(map.getRecord('key1')).toBeDefined(); // Still there

    // 5. Create a timestamp strictly newer than the tombstone
    const newerTimestamp = {
      millis: tombstoneRecord.timestamp.millis + 1000,
      counter: 0,
      nodeId: 'test-node',
    };

    // 6. Prune with newer timestamp -> Should remove
    const prunedKeys2 = map.prune(newerTimestamp);
    expect(prunedKeys2).toEqual(['key1']);
    expect(map.getRecord('key1')).toBeUndefined(); // GONE

    // Merkle Tree should be updated (removed from tree)
    // We can check via internal merkleTree state if accessible, or assume it's consistent if subsequent ops work.
    // Let's just check if we can add it back.
    map.set('key1', 'newValue');
    expect(map.get('key1')).toBe('newValue');
  });

  test('should respect TTL options', () => {
    const now = Date.now();
    jest.spyOn(Date, 'now').mockImplementation(() => now);

    // 1. Set with TTL (100ms)
    map.set('tempKey', 'tempVal', 100);
    expect(map.get('tempKey')).toBe('tempVal');

    // 2. Advance time by 50ms (Not expired)
    jest.spyOn(Date, 'now').mockImplementation(() => now + 50);
    expect(map.get('tempKey')).toBe('tempVal');

    // 3. Advance time by 150ms (Expired)
    jest.spyOn(Date, 'now').mockImplementation(() => now + 150);
    expect(map.get('tempKey')).toBeUndefined();

    // Restore
    jest.restoreAllMocks();
  });
});

describe('LWWMap.adopt', () => {
  const key = 'doc';
  const value = { title: 'hello', n: 1 };
  // The device's clock runs ahead of the server: its own stamp is higher than
  // the server's for the same write, so merge would keep the local record.
  const clientStamp = { millis: 2000, counter: 0, nodeId: 'client' };
  const serverStamp = { millis: 1000, counter: 0, nodeId: 'server' };

  function clientMap() {
    const map = new LWWMap<string, unknown>(new HLC('client'));
    map.merge(key, { value, timestamp: clientStamp });
    return map;
  }

  function serverRoot(record: { value: unknown; timestamp: typeof serverStamp }) {
    const server = new LWWMap<string, unknown>(new HLC('server'));
    server.merge(key, record);
    return server.getMerkleTree().getRootHash();
  }

  test('re-stamp with an equal value does not notify and moves the root to the server', () => {
    const client = clientMap();
    const before = client.getMerkleTree().getRootHash();
    const listener = jest.fn();
    client.subscribe(listener);

    // A structurally equal copy, as a value that went through msgpack.
    client.adopt(key, { value: { n: 1, title: 'hello' }, timestamp: serverStamp });

    expect(listener).not.toHaveBeenCalled();
    expect(client.getRecord(key)?.timestamp).toEqual(serverStamp);
    expect(client.getMerkleTree().getRootHash()).not.toBe(before);
    expect(client.getMerkleTree().getRootHash()).toBe(
      serverRoot({ value, timestamp: serverStamp }),
    );
  });

  test('a value change notifies once, even with an older stamp', () => {
    const client = clientMap();
    const listener = jest.fn();
    client.subscribe(listener);

    const serverValue = { title: 'server', n: 2 };
    client.adopt(key, { value: serverValue, timestamp: serverStamp });

    expect(listener).toHaveBeenCalledTimes(1);
    expect(client.get(key)).toEqual(serverValue);
    expect(client.getRecord(key)?.timestamp).toEqual(serverStamp);
  });

  test('a new key notifies once', () => {
    const client = new LWWMap<string, unknown>(new HLC('client'));
    const listener = jest.fn();
    client.subscribe(listener);

    client.adopt(key, { value, timestamp: serverStamp });

    expect(listener).toHaveBeenCalledTimes(1);
    expect(client.get(key)).toEqual(value);
  });

  test('a tombstone replaces a live record and notifies once', () => {
    const client = clientMap();
    const listener = jest.fn();
    client.subscribe(listener);

    client.adopt(key, { value: null, timestamp: serverStamp });

    expect(listener).toHaveBeenCalledTimes(1);
    expect(client.get(key)).toBeUndefined();
    expect(client.getRecord(key)).toEqual({ value: null, timestamp: serverStamp });
    expect(client.getMerkleTree().getRootHash()).toBe(
      serverRoot({ value: null, timestamp: serverStamp }),
    );
  });

  test('a tombstone over a tombstone re-stamps without notifying', () => {
    const client = new LWWMap<string, unknown>(new HLC('client'));
    client.merge(key, { value: null, timestamp: clientStamp });
    const listener = jest.fn();
    client.subscribe(listener);

    client.adopt(key, { value: null, timestamp: serverStamp });

    expect(listener).not.toHaveBeenCalled();
    expect(client.getRecord(key)?.timestamp).toEqual(serverStamp);
  });

  test('advances the clock past the record', () => {
    const client = new LWWMap<string, unknown>(new HLC('client'));
    const ahead = { millis: Date.now() + 60_000, counter: 7, nodeId: 'server' };

    client.adopt(key, { value, timestamp: ahead });

    const next = client.set('other', 1).timestamp;
    expect(HLC.compare(next, ahead)).toBeGreaterThan(0);
  });
});
