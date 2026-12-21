import { act, renderHook, waitFor } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { useIceConfiguration } from './useIceConfiguration';

const hostOnly = { iceServers: [], expires_at: new Date(Date.now() + 300_000).toISOString() };
it('waits for configuration and aborts a closed preview without publishing a late result', async () => {
  let resolve: ((value: unknown) => void) | undefined;
  let signal: AbortSignal | undefined;
  const load = vi.fn((_endpoint: string, abort: AbortSignal) => {
    signal = abort;
    return new Promise<unknown>((done) => { resolve = done; });
  });
  const { result, unmount } = renderHook(() => useIceConfiguration('/program', load));
  expect(result.current.status).toBe('loading');
  unmount();
  expect(signal?.aborted).toBe(true);
  await act(async () => { resolve?.(hostOnly); await Promise.resolve(); });
  expect(result.current.status).toBe('loading');
});
it('does not silently turn issuer failure into host-only', async () => {
  const load = vi.fn().mockRejectedValue(new Error('issuer unavailable'));
  const { result } = renderHook(() => useIceConfiguration('/program', load));
  await waitFor(() => { expect(result.current).toEqual({ status: 'failed' }); });
});
it('fetches fresh credentials on every new attempt', async () => {
  const load = vi.fn().mockResolvedValue(hostOnly);
  const first = renderHook(() => useIceConfiguration('/program', load));
  await waitFor(() => { expect(first.result.current.status).toBe('ready'); });
  first.unmount();
  const second = renderHook(() => useIceConfiguration('/program', load));
  await waitFor(() => { expect(second.result.current.status).toBe('ready'); });
  expect(load).toHaveBeenCalledTimes(2);
});
it('aborts a source change and ignores its late credentials', async () => {
  let oldResolve: ((value: unknown) => void) | undefined;
  let oldSignal: AbortSignal | undefined;
  const load = vi.fn((endpoint: string, signal: AbortSignal) => {
    if (endpoint === '/old') {
      oldSignal = signal;
      return new Promise<unknown>((resolve) => { oldResolve = resolve; });
    }
    return Promise.resolve(hostOnly);
  });
  const hook = renderHook(({ endpoint }) => useIceConfiguration(endpoint, load), { initialProps: { endpoint: '/old' } });
  hook.rerender({ endpoint: '/new' });
  expect(oldSignal?.aborted).toBe(true);
  await waitFor(() => { expect(hook.result.current.status).toBe('ready'); });
  await act(async () => { oldResolve?.({ invalid: true }); await Promise.resolve(); });
  expect(hook.result.current.status).toBe('ready');
});
