import { afterEach, expect, it, vi } from 'vitest';
import { awaitIceGathering, ICE_GATHER_TIMEOUT_MS } from './awaitIceGathering';

class Peer extends EventTarget {
  iceGatheringState: RTCIceGatheringState = 'gathering';
  complete(): void {
    this.iceGatheringState = 'complete';
    this.dispatchEvent(new Event('icegatheringstatechange'));
  }
}
afterEach(() => vi.useRealTimers());
it('waits for a cold relay allocation longer than two seconds', async () => {
  vi.useFakeTimers();
  const peer = new Peer();
  const done = vi.fn();
  const result = awaitIceGathering(peer).then(done);
  await vi.advanceTimersByTimeAsync(3000);
  expect(done).not.toHaveBeenCalled();
  peer.complete();
  await result;
  expect(done).toHaveBeenCalledOnce();
  expect(vi.getTimerCount()).toBe(0);
});
it('rejects incomplete gathering at the deadline', async () => {
  vi.useFakeTimers();
  const result = expect(awaitIceGathering(new Peer())).rejects.toThrow('ICE gathering timed out');
  await vi.advanceTimersByTimeAsync(ICE_GATHER_TIMEOUT_MS);
  await result;
  expect(vi.getTimerCount()).toBe(0);
});
it('aborts promptly and clears the deadline', async () => {
  vi.useFakeTimers();
  const controller = new AbortController();
  const result = expect(awaitIceGathering(new Peer(), controller.signal)).rejects.toMatchObject({ name: 'AbortError' });
  controller.abort();
  await result;
  expect(vi.getTimerCount()).toBe(0);
});
it('rejects an already aborted request even if complete', async () => {
  const peer = new Peer();
  peer.complete();
  await expect(awaitIceGathering(peer, AbortSignal.abort())).rejects.toMatchObject({ name: 'AbortError' });
});
