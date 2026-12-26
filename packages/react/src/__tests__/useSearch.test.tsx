import { renderHook, act } from '@testing-library/react';
import { useSearch } from '../hooks/useSearch';
import { TopGunProvider } from '../TopGunProvider';
import { TopGunClient } from '@topgunbuild/client';
import React from 'react';

// What the hook asks the client for. What it makes of a handle is tested over the real
// client in useLiveSearch.test.tsx.
const mockDispose = jest.fn();
const mockSearchHandle = {
  subscribe: jest.fn(() => () => {}),
  dispose: mockDispose,
  getSnapshot: () => [],
  getSnapshotMeta: () => ({ answered: false, error: null }),
};

// Mock TopGunClient
const mockSearchSubscribe = jest.fn().mockReturnValue(mockSearchHandle);
const mockClient = {
  searchSubscribe: mockSearchSubscribe,
  getConnectionState: () => 'CONNECTED',
  onConnectionStateChange: () => () => {},
} as unknown as TopGunClient;

describe('useSearch', () => {
  beforeEach(() => {
    jest.clearAllMocks();
    jest.useFakeTimers();
  });

  afterEach(() => {
    jest.useRealTimers();
  });

  const wrapper = ({ children }: { children: React.ReactNode }) => (
    <TopGunProvider client={mockClient}>{children}</TopGunProvider>
  );

  it('should initialize with loading state', () => {
    const { result } = renderHook(() => useSearch('articles', 'machine learning'), {
      wrapper,
    });

    expect(result.current.loading).toBe(true);
    expect(result.current.results).toEqual([]);
    expect(result.current.error).toBeNull();
  });

  it('should call searchSubscribe with correct parameters', () => {
    renderHook(
      () => useSearch('articles', 'machine learning', { limit: 20, boost: { title: 2.0 } }),
      {
        wrapper,
      },
    );

    expect(mockSearchSubscribe).toHaveBeenCalledWith('articles', 'machine learning', {
      limit: 20,
      boost: { title: 2.0 },
    });
  });

  it('should handle subscription errors', () => {
    mockSearchSubscribe.mockImplementationOnce(() => {
      throw new Error('Search subscription failed');
    });

    const { result } = renderHook(() => useSearch('articles', 'test'), { wrapper });

    expect(result.current.error).toEqual(new Error('Search subscription failed'));
    expect(result.current.loading).toBe(false);
  });

  it('should dispose handle on unmount', () => {
    const { unmount } = renderHook(() => useSearch('articles', 'test'), { wrapper });

    unmount();

    expect(mockDispose).toHaveBeenCalled();
  });

  it('should handle empty query gracefully', () => {
    const { result } = renderHook(() => useSearch('articles', ''), { wrapper });

    expect(result.current.loading).toBe(false);
    expect(result.current.results).toEqual([]);
    expect(mockSearchSubscribe).not.toHaveBeenCalled();
  });

  it('should handle whitespace-only query gracefully', () => {
    const { result } = renderHook(() => useSearch('articles', '   '), { wrapper });

    expect(result.current.loading).toBe(false);
    expect(result.current.results).toEqual([]);
    expect(mockSearchSubscribe).not.toHaveBeenCalled();
  });

  it('should recreate handle when mapName changes', () => {
    const { rerender } = renderHook(({ mapName }) => useSearch(mapName, 'test'), {
      wrapper,
      initialProps: { mapName: 'articles' },
    });

    expect(mockSearchSubscribe).toHaveBeenCalledTimes(1);
    expect(mockSearchSubscribe).toHaveBeenLastCalledWith('articles', 'test', {});

    // Change mapName - should recreate handle
    rerender({ mapName: 'products' });

    expect(mockDispose).toHaveBeenCalled();
    expect(mockSearchSubscribe).toHaveBeenCalledTimes(2);
    expect(mockSearchSubscribe).toHaveBeenLastCalledWith('products', 'test', {});
  });

  it('should pass search options to searchSubscribe', () => {
    renderHook(
      () =>
        useSearch('products', 'laptop', {
          limit: 50,
          minScore: 0.5,
          boost: { name: 2.0, description: 1.0 },
        }),
      { wrapper },
    );

    expect(mockSearchSubscribe).toHaveBeenCalledWith('products', 'laptop', {
      limit: 50,
      minScore: 0.5,
      boost: { name: 2.0, description: 1.0 },
    });
  });

  it('should not pass debounceMs to searchSubscribe', () => {
    renderHook(
      () =>
        useSearch('products', 'laptop', {
          limit: 10,
          debounceMs: 300,
        }),
      { wrapper },
    );

    // debounceMs should not be passed to searchSubscribe
    expect(mockSearchSubscribe).toHaveBeenCalledWith('products', 'laptop', {
      limit: 10,
    });
  });

  it('should clean up debounce timeout on unmount', () => {
    const { rerender, unmount } = renderHook(
      ({ query }) => useSearch('articles', query, { debounceMs: 300 }),
      { wrapper, initialProps: { query: 'initial' } },
    );

    // Initial search fires immediately
    expect(mockSearchSubscribe).toHaveBeenCalledTimes(1);

    // Start typing - triggers debounce
    rerender({ query: 'new query' });

    // Unmount before debounce fires
    unmount();

    // This should not cause any errors
    act(() => {
      jest.advanceTimersByTime(300);
    });

    expect(mockSearchSubscribe).toHaveBeenCalledTimes(1);
  });
});
