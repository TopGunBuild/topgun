import type { JournalEvent, JournalEventType } from '@topgunbuild/core';
import type { SyncEngine } from './SyncEngine';
import { SyncState } from './SyncState';
import { logger } from './utils/logger';

/**
 * Serialized journal event from network (bigint as string).
 */
export interface JournalEventData {
  sequence: string;
  type: JournalEventType;
  mapName: string;
  key: string;
  value?: unknown;
  previousValue?: unknown;
  timestamp: {
    millis: number;
    counter: number;
    nodeId: string;
  };
  nodeId: string;
  metadata?: Record<string, unknown>;
}

/**
 * Options for journal subscription.
 */
export interface JournalSubscribeOptions {
  /** Start from specific sequence */
  fromSequence?: bigint;
  /** Filter by map name */
  mapName?: string;
  /** Filter by event types */
  types?: JournalEventType[];
}

/**
 * Client-side Event Journal Reader.
 * Communicates with server to read and subscribe to journal events.
 */
export class EventJournalReader {
  private readonly syncEngine: SyncEngine;
  /** The open subscriptions. They outlive a connection. */
  private readonly subscriptions = new Map<
    string,
    {
      listener: (event: JournalEvent) => void;
      options: JournalSubscribeOptions;
    }
  >();
  private subscriptionCounter: number = 0;

  constructor(syncEngine: SyncEngine) {
    this.syncEngine = syncEngine;
    // Once and for good: taken off and put on again within an event, it would get that event twice.
    syncEngine.on('message', (message) => this.handleEvent(message));
    // Each connection passes SYNCING when the server has admitted it; the subscriptions ended with
    // the connection before. Should it pass again, a second send of the same id does no harm.
    // Who reads on CONNECTED, which follows, is then subscribed.
    syncEngine.onConnectionStateChange(({ to }) => {
      if (to !== SyncState.SYNCING) return;
      for (const id of this.subscriptions.keys()) this.sendSubscribe(id);
    });
  }

  /**
   * Read events from sequence with optional limit.
   *
   * @param sequence Starting sequence (inclusive)
   * @param limit Maximum events to return (default: 100)
   * @returns Promise resolving to array of events
   */
  async readFrom(sequence: bigint, limit: number = 100): Promise<JournalEvent[]> {
    return this.read(sequence, limit);
  }

  /**
   * Read events for a specific map.
   *
   * @param mapName Map name to filter
   * @param sequence Starting sequence (default: 0n)
   * @param limit Maximum events to return (default: 100)
   */
  async readMapEvents(
    mapName: string,
    sequence: bigint = 0n,
    limit: number = 100,
  ): Promise<JournalEvent[]> {
    return this.read(sequence, limit, mapName);
  }

  private read(sequence: bigint, limit: number, mapName?: string): Promise<JournalEvent[]> {
    const requestId = this.generateRequestId();

    return new Promise((resolve, reject) => {
      // eslint-disable-next-line @typescript-eslint/no-explicit-any -- message is a deserialized msgpack object from SyncEngine broadcast; type is narrowed by checking message.type before accessing payload fields
      const handleResponse = (message: any) => {
        if (message.type === 'JOURNAL_READ_RESPONSE' && message.requestId === requestId) {
          clearTimeout(timeout);
          this.syncEngine.off('message', handleResponse);

          const events = message.events.map((e: JournalEventData) => this.parseEvent(e));
          resolve(events);
        }
      };
      const timeout = setTimeout(() => {
        this.syncEngine.off('message', handleResponse);
        reject(new Error('Journal read timeout'));
      }, 10000);

      this.syncEngine.on('message', handleResponse);

      this.syncEngine.send({
        type: 'JOURNAL_READ',
        requestId,
        fromSequence: sequence.toString(),
        limit,
        mapName,
      });
    });
  }

  /**
   * Subscribe to new journal events, each at most once, until the returned function is called.
   * It works before the client is connected and comes back after a reconnect; events of the time
   * without a connection do not come.
   *
   * @param listener Callback for each event
   * @param options Subscription options
   * @returns Unsubscribe function
   */
  subscribe(
    listener: (event: JournalEvent) => void,
    options: JournalSubscribeOptions = {},
  ): () => void {
    const subscriptionId = this.generateRequestId();
    this.subscriptions.set(subscriptionId, { listener, options });
    this.sendSubscribe(subscriptionId);

    return () => {
      if (!this.subscriptions.delete(subscriptionId)) return;
      this.sendIfAdmitted({ type: 'JOURNAL_UNSUBSCRIBE', subscriptionId });
    };
  }

  private sendSubscribe(requestId: string): void {
    const { fromSequence, mapName, types } = this.subscriptions.get(requestId)!.options;
    this.sendIfAdmitted({
      type: 'JOURNAL_SUBSCRIBE',
      requestId,
      fromSequence: fromSequence?.toString(),
      mapName,
      types,
    });
  }

  /** Before the server has admitted the connection it takes no request; SYNCING sends them all. */
  private sendIfAdmitted(message: object): void {
    const state = this.syncEngine.getConnectionState();
    if (state === SyncState.SYNCING || state === SyncState.CONNECTED) this.syncEngine.send(message);
  }

  /** The server sends an event once per connection, whatever the number of its subscriptions. */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- a decoded message; narrowed by its type
  private handleEvent(message: any): void {
    if (message.type !== 'JOURNAL_EVENT') return;
    // Over a copy: a listener may subscribe, and would else get this event again and again.
    for (const [id, { listener, options }] of [...this.subscriptions]) {
      if (!this.subscriptions.has(id)) continue;
      // Its own for each listener: one that changes it changes nothing for the next.
      const event = this.parseEvent(message.event);
      if (options.mapName && event.mapName !== options.mapName) continue;
      if (options.types && !options.types.includes(event.type)) continue;
      try {
        listener(event);
      } catch (e) {
        logger.error({ err: e }, 'Journal listener error');
      }
    }
  }

  /**
   * Get the latest sequence number from server.
   */
  async getLatestSequence(): Promise<bigint> {
    // Read one event from the end to get latest sequence
    const events = await this.readFrom(0n, 1);
    if (events.length === 0) return 0n;
    return events[events.length - 1].sequence;
  }

  /**
   * Parse network event data to JournalEvent.
   */
  private parseEvent(raw: JournalEventData): JournalEvent {
    return {
      sequence: BigInt(raw.sequence),
      type: raw.type,
      mapName: raw.mapName,
      key: raw.key,
      value: raw.value,
      previousValue: raw.previousValue,
      timestamp: raw.timestamp,
      nodeId: raw.nodeId,
      metadata: raw.metadata,
    };
  }

  /**
   * Generate unique request ID.
   */
  private generateRequestId(): string {
    return `journal_${Date.now()}_${++this.subscriptionCounter}`;
  }
}
