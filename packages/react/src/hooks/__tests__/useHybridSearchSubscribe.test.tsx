import { renderHook } from '@testing-library/react';
import { useHybridSearchSubscribe } from '../useHybridSearchSubscribe';
import { TopGunProvider } from '../../TopGunProvider';
import { TopGunClient } from '@topgunbuild/client';
import React from 'react';

// What the hook asks the client for. What it makes of a handle is tested over the real
// client in useLiveSearch.test.tsx.
const mockDispose = jest.fn();
const mockHybridSearchSubscribe = jest.fn().mockReturnValue({
  subscribe: () => () => {},
  dispose: mockDispose,
  getSnapshot: () => [],
  getSnapshotMeta: () => ({ answered: true, error: null }),
});
const mockClient = {
  hybridSearchSubscribe: mockHybridSearchSubscribe,
  getConnectionState: () => 'CONNECTED',
  onConnectionStateChange: () => () => {},
} as unknown as TopGunClient;

describe('useHybridSearchSubscribe', () => {
  beforeEach(() => {
    jest.clearAllMocks();
  });

  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <TopGunProvider client={mockClient}>{children}</TopGunProvider>
  );

  // ============================================
  // AC #11 — empty/whitespace queryText and enabled:false skip subscription
  // ============================================

  it('AC #11a: returns { results:[], loading:false, error:null } and does NOT subscribe when queryText is empty', () => {
    const { result } = renderHook(() => useHybridSearchSubscribe('docs', ''), { wrapper });

    expect(result.current.results).toEqual([]);
    expect(result.current.loading).toBe(false);
    expect(result.current.error).toBeNull();
    expect(mockHybridSearchSubscribe).not.toHaveBeenCalled();
  });

  it('AC #11b: returns { results:[], loading:false, error:null } and does NOT subscribe when queryText is whitespace-only', () => {
    const { result } = renderHook(() => useHybridSearchSubscribe('docs', '   '), { wrapper });

    expect(result.current.results).toEqual([]);
    expect(result.current.loading).toBe(false);
    expect(result.current.error).toBeNull();
    expect(mockHybridSearchSubscribe).not.toHaveBeenCalled();
  });

  it('AC #11c: returns { results:[], loading:false, error:null } and does NOT subscribe when enabled is false', () => {
    const { result } = renderHook(
      () => useHybridSearchSubscribe('docs', 'query', { enabled: false }),
      { wrapper },
    );

    expect(result.current.results).toEqual([]);
    expect(result.current.loading).toBe(false);
    expect(result.current.error).toBeNull();
    expect(mockHybridSearchSubscribe).not.toHaveBeenCalled();
  });

  // ============================================
  // AC #12 — new Float32Array with identical content does NOT cause re-subscription
  // ============================================

  it('AC #12: new Float32Array reference with identical content does NOT re-subscribe (element-wise dep key)', () => {
    const { rerender } = renderHook(
      ({ vector }: { vector: Float32Array | number[] }) =>
        useHybridSearchSubscribe('docs', 'query', {
          methods: ['semantic'],
          queryVector: vector,
        }),
      {
        wrapper,
        initialProps: { vector: new Float32Array([0.1, 0.2]) },
      },
    );

    expect(mockHybridSearchSubscribe).toHaveBeenCalledTimes(1);

    // Re-render with a NEW reference but same values
    rerender({ vector: new Float32Array([0.1, 0.2]) });

    // Element-wise key is identical → no re-subscription
    expect(mockHybridSearchSubscribe).toHaveBeenCalledTimes(1);
  });

  it('re-subscribes when Float32Array content changes', () => {
    const { rerender } = renderHook(
      ({ vector }: { vector: Float32Array }) =>
        useHybridSearchSubscribe('docs', 'query', { queryVector: vector }),
      {
        wrapper,
        initialProps: { vector: new Float32Array([0.1, 0.2]) },
      },
    );

    expect(mockHybridSearchSubscribe).toHaveBeenCalledTimes(1);

    rerender({ vector: new Float32Array([0.3, 0.4]) });
    expect(mockHybridSearchSubscribe).toHaveBeenCalledTimes(2);
    expect(mockDispose).toHaveBeenCalledTimes(1);
  });

  // ============================================
  // AC #13 — unmounting disposes the handle
  // ============================================

  it('AC #13: unmounting the component disposes the handle', () => {
    const { unmount } = renderHook(() => useHybridSearchSubscribe('docs', 'query'), {
      wrapper,
    });

    unmount();

    expect(mockDispose).toHaveBeenCalled();
  });
});
