import { act, waitFor } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { renderWithProviders } from '../test/render';
import { ConfiguredWhepPlayer } from './ConfiguredWhepPlayer';

vi.mock('./WhepPlayer', () => ({ WhepPlayer: ({ rtcConfig }: { rtcConfig: RTCConfiguration }) => <div data-testid="resolved-player" data-policy={rtcConfig.iceTransportPolicy} /> }));
const hostOnly = { iceServers: [], expires_at: new Date(Date.now() + 300_000).toISOString() };
it('does not mount a player before authenticated config resolves', async () => {
  let resolve: ((value: unknown) => void) | undefined;
  const load = vi.fn(() => new Promise<unknown>((done) => { resolve = done; }));
  const view = renderWithProviders(<ConfiguredWhepPlayer endpoint="/program" label="Program" loadIceConfiguration={load} />);
  expect(view.queryByTestId('resolved-player')).toBeNull();
  await act(async () => { resolve?.(hostOnly); await Promise.resolve(); });
  expect(view.getByTestId('resolved-player')).toHaveAttribute('data-policy', 'all');
});
it('keeps issuer failure visible and never mounts a host-only player', async () => {
  const load = vi.fn().mockRejectedValue(new Error('secret response must not be shown'));
  const view = renderWithProviders(<ConfiguredWhepPlayer endpoint="/program" label="Program" loadIceConfiguration={load} />);
  await waitFor(() => { expect(view.getByRole('alert')).toHaveTextContent('configuration failed'); });
  expect(view.queryByTestId('resolved-player')).toBeNull();
  expect(view.container.textContent).not.toContain('secret response');
});
it('releases an unacquired focus on close but leaves acquired teardown to the player', async () => {
  const released = vi.fn();
  const pending = renderWithProviders(<ConfiguredWhepPlayer endpoint="/program" label="Program" loadIceConfiguration={() => new Promise(() => undefined)} onSessionReleased={released} />);
  pending.unmount();
  expect(released).toHaveBeenCalledOnce();
  released.mockClear();
  const load = vi.fn().mockResolvedValue(hostOnly);
  const ready = renderWithProviders(<ConfiguredWhepPlayer endpoint="/program" label="Program" loadIceConfiguration={load} onSessionReleased={released} />);
  await waitFor(() => { expect(ready.getByTestId('resolved-player')).toBeInTheDocument(); });
  ready.unmount();
  expect(released).not.toHaveBeenCalled();
});
