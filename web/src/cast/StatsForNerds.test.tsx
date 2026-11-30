// The stats drawer and the transport ladder over a real controller + mock SDK.
import { act, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';

import { TestProviders } from '../test/render';
import { ActiveCastCard } from './ActiveCastCard';
import { CastController } from './castController';
import { CastProvider } from './CastProvider';
import { CAST_NAMESPACE } from './castReport';
import { resetCastSdkLoaderForTests } from './sdkLoader';
import { fakeApi, installMemoryStorage } from './testApi';
import { installMockCastSdk } from './testMocks';
import type { MockCastSdk } from './testMocks';

describe('Stats for nerds', () => {
  let sdk: MockCastSdk;
  let controller: CastController;

  beforeEach(async () => {
    installMemoryStorage();
    resetCastSdkLoaderForTests();
    sdk = installMockCastSdk({ deviceName: 'Lobby TV' });
    controller = new CastController(fakeApi());
    controller.activate();
    controller.configure({ appId: '8E05190C', namespace: CAST_NAMESPACE });
    await controller.start({ key: 'feed:bus:program', name: 'Program', feed: { bus: 'program' } });
  });

  afterEach(() => {
    delete window.cast;
    delete window.chrome;
    delete window.__onGCastApiAvailable;
  });

  function renderCard(): void {
    render(
      <TestProviders>
        <CastProvider controller={controller}>
          <ActiveCastCard options={[]} shortcuts />
        </CastProvider>
      </TestProviders>,
    );
  }

  it('asks the receiver for stats only while open, and shows what it reports', async () => {
    const user = userEvent.setup();
    renderCard();
    await user.click(await screen.findByRole('button', { name: /Stats for nerds/ }));
    expect(sdk.sendMessage).toHaveBeenCalledWith(CAST_NAMESPACE, { v: 1, cmd: 'stats', on: true });
    const drawer = await screen.findByTestId('stats-drawer');
    expect(within(drawer).getByText(/has not sent its detailed stats yet|Waiting for the engine/)).toBeInTheDocument();
    act(() => {
      sdk.emitMessage(CAST_NAMESPACE, { v: 1, state: 'playing', nerd: { v: 1, rung: 'webrtc', rung_mode: 'auto', rtt_ms: 18, res: { w: 1280, h: 720, fps: 30 }, codec: { video: 'avc1.64001f' }, env: { chrome: '126.0.1', wt: false, build: 'abc12345' } } });
    });
    expect(await within(drawer).findByText('1280×720 @ 30 fps')).toBeInTheDocument();
    expect(within(drawer).getByText('avc1.64001f')).toBeInTheDocument();
    expect(within(drawer).getByText('abc12345')).toBeInTheDocument();
    await user.keyboard('{Escape}');
    expect(sdk.sendMessage).toHaveBeenCalledWith(CAST_NAMESPACE, { v: 1, cmd: 'stats', on: false });
  });

  it('shows the ladder and sends a rung lock only when the receiver echoes a mode', async () => {
    const user = userEvent.setup();
    renderCard();
    expect(await screen.findByText(/Manual rung lock needs the latest TV receiver/)).toBeInTheDocument();
    act(() => {
      sdk.emitMessage(CAST_NAMESPACE, { v: 1, state: 'playing', nerd: { v: 1, rung: 'hls', rung_mode: 'auto' } });
    });
    const ladder = await screen.findByTestId('transport-ladder');
    expect(within(ladder).getByRole('listitem', { current: true })).toHaveTextContent('HLS');
    await user.click(within(ladder).getByRole('radio', { name: 'Lock MoQ' }));
    expect(sdk.sendMessage).toHaveBeenCalledWith(CAST_NAMESPACE, { v: 1, cmd: 'rung', mode: 'lock', rung: 'moq' });
    await user.click(within(ladder).getByRole('radio', { name: 'Auto' }));
    expect(sdk.sendMessage).toHaveBeenCalledWith(CAST_NAMESPACE, { v: 1, cmd: 'rung', mode: 'auto' });
  });

  it('keyboard: A cycles audio, S cycles subtitles through Off, never while typing', async () => {
    const user = userEvent.setup();
    renderCard();
    act(() => {
      sdk.emitTracks(
        [
          { trackId: 1, type: 'AUDIO', name: 'English', language: 'en' },
          { trackId: 2, type: 'AUDIO', name: 'Français', language: 'fr' },
          { trackId: 10, type: 'TEXT', name: 'English CC', language: 'en' },
        ],
        [1],
      );
    });
    await screen.findByRole('radiogroup', { name: 'Audio' });
    await user.keyboard('a');
    expect(sdk.editTracksInfo).toHaveBeenLastCalledWith(expect.objectContaining({ activeTrackIds: [2] }), expect.anything(), expect.anything());
    await user.keyboard('s');
    expect(sdk.editTracksInfo).toHaveBeenLastCalledWith(expect.objectContaining({ activeTrackIds: expect.arrayContaining([10]) as unknown }), expect.anything(), expect.anything());
    const calls = sdk.editTracksInfo.mock.calls.length;
    const input = document.createElement('input');
    document.body.append(input);
    input.focus();
    await user.keyboard('a');
    expect(sdk.editTracksInfo.mock.calls.length).toBe(calls);
    input.remove();
  });
});
