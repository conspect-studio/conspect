import { act } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { renderWithProviders } from '../test/render';
import { WhepPlayer } from './WhepPlayer';
import { ICE_GATHER_TIMEOUT_MS } from './awaitIceGathering';

class Peer extends EventTarget {
  iceGatheringState: RTCIceGatheringState = 'gathering';
  localDescription = { type: 'offer', sdp: 'complete-with-relay' };
  addTransceiver(): void { /* test double */ }
  createOffer(): Promise<RTCSessionDescriptionInit> { return Promise.resolve({ type: 'offer', sdp: 'initial' }); }
  setLocalDescription(): Promise<void> { return Promise.resolve(); }
  setRemoteDescription(): Promise<void> { return Promise.resolve(); }
  getStats(): Promise<RTCStatsReport> { return Promise.resolve(new Map() as unknown as RTCStatsReport); }
  close(): void { /* test double */ }
}
beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal('MediaStream', class { addTrack(): void { /* test double */ } });
});
afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals(); });
it('passes injected relay policy and does not POST until cold gathering completes', async () => {
  const peer = new Peer();
  const pcFactory = vi.fn(() => peer as unknown as RTCPeerConnection);
  const fetchImpl = vi.fn<typeof fetch>().mockResolvedValue(new Response('v=0', { status: 201, headers: { Location: '/api/v1/preview/program/sessions/one' } }));
  const rtcConfig: RTCConfiguration = { iceServers: [], iceTransportPolicy: 'relay' };
  renderWithProviders(<WhepPlayer endpoint="/api/v1/preview/program/whep" label="Program" pcFactory={pcFactory} rtcConfig={rtcConfig} fetchImpl={fetchImpl} />);
  await act(() => vi.advanceTimersByTimeAsync(3000));
  expect(pcFactory).toHaveBeenCalledWith(rtcConfig);
  expect(fetchImpl).not.toHaveBeenCalled();
  await act(async () => {
    peer.iceGatheringState = 'complete';
    peer.dispatchEvent(new Event('icegatheringstatechange'));
    await Promise.resolve();
  });
  expect(fetchImpl).toHaveBeenCalledOnce();
  expect(fetchImpl.mock.calls[0]?.[1]?.body).toBe('complete-with-relay');
});
it('fails clearly without sending an incomplete offer', async () => {
  const fetchImpl = vi.fn<typeof fetch>();
  const onFatal = vi.fn();
  const { getByTestId } = renderWithProviders(<WhepPlayer endpoint="/api/v1/preview/program/whep" label="Program" pcFactory={() => new Peer() as unknown as RTCPeerConnection} fetchImpl={fetchImpl} onFatal={onFatal} />);
  await act(() => vi.advanceTimersByTimeAsync(ICE_GATHER_TIMEOUT_MS + 1));
  expect(fetchImpl).not.toHaveBeenCalled();
  expect(onFatal).toHaveBeenCalledOnce();
  expect(getByTestId('whep-player')).toHaveAttribute('data-status', 'failed');
});
