// The browser-cast state machine against a mocked CAF sender (REAL CAF call
// shapes, see testMocks.ts) and a fake cast-stream API. No network.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { i18n } from '@lingui/core';

import { messages } from '../locales/en/messages';
import { CastController, PICKER_BY_MS, POLL_MS, TV_UNREACHABLE_MS } from './castController';
import type { CastTarget } from './castController';
import { CAST_NAMESPACE } from './castReport';
import { resetCastSdkLoaderForTests } from './sdkLoader';
import { fakeApi, installMemoryStorage, refusal, streamDoc, TOKEN_PATH } from './testApi';
import type { FakeApi } from './testApi';
import { installMockCastSdk } from './testMocks';
import type { MockCastSdk } from './testMocks';

i18n.load('en', messages);
i18n.activate('en');

const PROGRAM: CastTarget = { key: 'feed:bus:program', name: 'Program', feed: { bus: 'program' } };
const APP_ID = '8E05190C';

interface LoadArg {
  media: {
    contentId: string;
    contentUrl?: string;
    contentType: string;
    streamType: string;
    hlsSegmentFormat?: string;
    hlsVideoSegmentFormat?: string;
    customData?: Record<string, unknown>;
    metadata?: { title?: string };
  };
}

function loadArg(sdk: MockCastSdk, call = 0): LoadArg {
  return sdk.loadMedia.mock.calls[call]?.[0] as LoadArg;
}

async function flush(): Promise<void> {
  await vi.advanceTimersByTimeAsync(0);
}

describe('CastController', () => {
  let sdk: MockCastSdk;
  let api: FakeApi;
  let controller: CastController;

  function make(appId: string | null = APP_ID, theApi: FakeApi = api): CastController {
    controller = new CastController(theApi, () => Date.now());
    controller.activate();
    controller.configure({ appId, namespace: CAST_NAMESPACE });
    return controller;
  }

  beforeEach(() => {
    vi.useFakeTimers();
    installMemoryStorage();
    resetCastSdkLoaderForTests();
    sdk = installMockCastSdk();
    api = fakeApi();
  });

  afterEach(() => {
    controller.dispose();
    vi.useRealTimers();
    delete window.cast;
    delete window.chrome;
    delete window.__onGCastApiAvailable;
  });

  it('creates the stream, opens the picker, then LOADs the absolute token URL on the Conspect receiver', async () => {
    make();
    const states: string[] = [];
    controller.subscribe(() => {
      const status = controller.getSnapshot().status;
      if (states.at(-1) !== status) states.push(status);
    });
    await controller.start(PROGRAM);

    expect(sdk.context.setOptions).toHaveBeenCalledWith({ receiverApplicationId: APP_ID, autoJoinPolicy: 'origin_scoped' });
    expect(api.create).toHaveBeenCalledWith({ feed: { bus: 'program' } });
    expect(api.create.mock.invocationCallOrder[0]).toBeLessThan(sdk.requestSession.mock.invocationCallOrder[0] ?? 0);
    expect(states).toEqual(['preparing', 'connecting', 'loading', 'buffering']);
    const media = loadArg(sdk).media;
    const url = `${window.location.origin}${TOKEN_PATH}`;
    expect(media.contentId).toBe(url);
    expect(media.contentUrl).toBe(url);
    expect(media.contentType).toBe('application/vnd.apple.mpegurl');
    expect(media.streamType).toBe('LIVE');
    expect(media.hlsSegmentFormat).toBe('fmp4');
    expect(media.hlsVideoSegmentFormat).toBe('fmp4');
    expect(media.customData).toEqual({ title: 'Program' });
    expect(media.metadata?.title).toBe('Program');
    const snap = controller.getSnapshot();
    expect(snap.receiver).toBe('conspect');
    expect(snap.deviceName).toBe('Living Room TV');
    expect(snap.streamId).toBe('cs-1');
    expect(sdk.sendMessage).toHaveBeenCalledWith(CAST_NAMESPACE, { type: 'ping' });
  });

  it('opens the picker before the stream is ready, and LOADs only once both are done', async () => {
    let ready = false;
    api = fakeApi(streamDoc({ ready: false, segments: 1 }), () => streamDoc({ ready, segments: ready ? 6 : 2 }));
    make();
    const started = controller.start(PROGRAM);
    await flush();
    expect(sdk.requestSession).toHaveBeenCalledTimes(1);
    expect(sdk.loadMedia).not.toHaveBeenCalled();
    expect(controller.getSnapshot().status).toBe('connecting');
    ready = true;
    await vi.advanceTimersByTimeAsync(600);
    await started;
    expect(sdk.loadMedia).toHaveBeenCalledTimes(1);
  });

  it('sets androidReceiverCompatible only when the config enables android_tv', async () => {
    make();
    await controller.start(PROGRAM);
    expect(sdk.context.setOptions).toHaveBeenCalledWith({ receiverApplicationId: APP_ID, autoJoinPolicy: 'origin_scoped' });
    expect(sdk.context.setOptions).not.toHaveBeenCalledWith(expect.objectContaining({ androidReceiverCompatible: expect.anything() }));
    controller.configure({ appId: APP_ID, namespace: CAST_NAMESPACE, androidTv: true });
    await flush();
    expect(sdk.context.setOptions).toHaveBeenLastCalledWith({
      receiverApplicationId: APP_ID,
      autoJoinPolicy: 'origin_scoped',
      androidReceiverCompatible: true,
    });
  });

  it('refuses to cast, with an error, when the config has no receiver app id (no Default Media Receiver fallback)', async () => {
    make(null);
    await controller.start(PROGRAM);
    expect(controller.getSnapshot()).toMatchObject({ status: 'error', targetKey: PROGRAM.key });
    expect(controller.getSnapshot().errorText).toMatch(/receiver app id/);
    expect(sdk.loadMedia).not.toHaveBeenCalled();
    expect(api.create).not.toHaveBeenCalled();
    expect(sdk.context.setOptions).not.toHaveBeenCalledWith(expect.objectContaining({ receiverApplicationId: 'CC1AD845' }));
  });

  it('leaves without STOP or DELETE only after the engine confirms handoff', async () => {
    make();
    await controller.start(PROGRAM);
    const join = vi.fn().mockRejectedValueOnce(new Error('unreachable')).mockResolvedValueOnce({ stream_id: 'cs-1' });
    await expect(controller.handoff(join, '')).rejects.toThrow('unreachable');
    expect(controller.getSnapshot().streamId).toBe('cs-1');
    expect(sdk.endSession).not.toHaveBeenCalled();
    await controller.handoff(join, '');
    expect(join).toHaveBeenCalledWith(expect.objectContaining({ handoff_stream: 'cs-1', receiver_session: 'mock-session-1', address: '' }));
    expect(sdk.endSession).toHaveBeenCalledWith(false);
    expect(controller.getSnapshot().status).toBe('idle');
    expect(api.remove).not.toHaveBeenCalled();
  });

  it('deletes the stream when the picker is cancelled and returns to idle', async () => {
    // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- CAF rejects with the bare code string
    sdk.requestSession.mockImplementationOnce(() => Promise.reject('cancel'));
    make();
    await controller.start(PROGRAM);
    expect(api.remove).toHaveBeenCalledWith('cs-1');
    expect(controller.getSnapshot()).toMatchObject({ status: 'idle', errorText: null });
    expect(sdk.loadMedia).not.toHaveBeenCalled();
  });

  it.each([
    ['cast-capacity', 409, 'Every cast output is in use'],
    ['cast-unavailable', 409, 'no usable cast output'],
    ['cast-no-encoder', 409, 'No free encoder'],
    ['switcher-required', 409, 'need a switcher'],
  ])('shows the %s refusal and never opens the picker', async (reason, status, sentence) => {
    api.create.mockRejectedValueOnce(refusal(status, reason, 'server detail'));
    make();
    await controller.start(PROGRAM);
    expect(sdk.requestSession).not.toHaveBeenCalled();
    const snap = controller.getSnapshot();
    expect(snap.status).toBe('error');
    expect(snap.errorText).toContain(sentence);
    expect(snap.errorDetail).toBe('server detail');
  });

  describe('a stream that is slow to be created (the feed starts slowly)', () => {
    let answer: (stream: ReturnType<typeof streamDoc>) => void;
    let refuse: (error: Error) => void;
    beforeEach(() => {
      api.create.mockImplementationOnce(() => new Promise((resolve, reject) => {
        answer = resolve;
        refuse = reject;
      }));
      make();
    });

    it('opens the picker while the click still counts, and LOADs when the stream comes', async () => {
      const started = controller.start(PROGRAM);
      await vi.advanceTimersByTimeAsync(PICKER_BY_MS - 100);
      expect(sdk.requestSession).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(200);
      expect(sdk.requestSession).toHaveBeenCalledTimes(1);
      await vi.advanceTimersByTimeAsync(7_000);
      expect(sdk.loadMedia).not.toHaveBeenCalled();
      answer(streamDoc());
      await started;
      expect(sdk.requestSession).toHaveBeenCalledTimes(1);
      expect(sdk.loadMedia).toHaveBeenCalledTimes(1);
      expect(controller.getSnapshot()).toMatchObject({ status: 'buffering', streamId: 'cs-1' });
    });

    it('a refusal after the picker opened ends the session and shows the reason', async () => {
      const started = controller.start(PROGRAM);
      await vi.advanceTimersByTimeAsync(PICKER_BY_MS + 100);
      refuse(refusal(409, 'refused-feed-not-fresh'));
      await started;
      await flush();
      expect(sdk.endSession).toHaveBeenCalledWith(true);
      expect(sdk.loadMedia).not.toHaveBeenCalled();
      expect(controller.getSnapshot().status).toBe('error');
      expect(controller.getSnapshot().errorText).toContain('no picture yet');
    });

    it('a stop, then a new start, keeps the new session when the old stream comes', async () => {
      const first = controller.start(PROGRAM);
      await vi.advanceTimersByTimeAsync(PICKER_BY_MS + 100);
      await controller.stop();
      expect(sdk.endSession).toHaveBeenCalledTimes(1); // by Stop: nothing was loaded on it
      sdk.endSession.mockClear();
      await controller.start(PROGRAM);
      expect(sdk.loadMedia).toHaveBeenCalledTimes(1);
      answer(streamDoc({ id: 'cs-old' }));
      await first;
      await flush();
      expect(sdk.endSession).not.toHaveBeenCalled();
      expect(api.remove).toHaveBeenCalledWith('cs-old');
      expect(controller.getSnapshot().streamId).toBe('cs-1');
    });

    /** Start, let the early picker open a session, then answer with a stream that is not ready yet. */
    async function pickedFirst(ready: boolean): Promise<void> {
      void controller.start(PROGRAM);
      await vi.advanceTimersByTimeAsync(PICKER_BY_MS + 100);
      expect(sdk.requestSession).toHaveBeenCalledTimes(1);
      const stream = streamDoc({ ready, segments: 0 });
      api.create.mockImplementation(() => Promise.resolve(stream));
      api.get.mockImplementation(() => Promise.resolve(stream));
      answer(stream);
      await flush();
    }

    it('ends the session it opened early when the stream never becomes ready', async () => {
      await pickedFirst(false);
      await vi.advanceTimersByTimeAsync(17_000);
      expect(controller.getSnapshot().status).toBe('error');
      expect(sdk.endSession).toHaveBeenCalledTimes(1);
      expect(sdk.endSession).toHaveBeenCalledWith(true);
      expect(api.remove).toHaveBeenCalledWith('cs-1');
    });

    it('ends the session it opened early when LOAD fails', async () => {
      // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- CAF rejects with the bare code string
      sdk.loadMedia.mockImplementationOnce(() => Promise.reject('load_media_failed'));
      await pickedFirst(true);
      await vi.advanceTimersByTimeAsync(1_000);
      expect(sdk.loadMedia).toHaveBeenCalledTimes(1);
      expect(controller.getSnapshot().status).toBe('error');
      expect(sdk.endSession).toHaveBeenCalledTimes(1);
      expect(api.remove).toHaveBeenCalledWith('cs-1');
    });

    it('ends the session it opened early when Stop comes during the ready wait', async () => {
      await pickedFirst(false);
      // The DELETE is still unanswered when the start notices the Stop.
      api.remove.mockImplementationOnce(() => new Promise((resolve) => { setTimeout(resolve, 2_000); }));
      void controller.stop();
      await vi.advanceTimersByTimeAsync(5_000);
      expect(controller.getSnapshot().status).toBe('idle');
      expect(sdk.endSession).toHaveBeenCalledTimes(1);
      expect(api.remove).toHaveBeenCalledWith('cs-1');
      expect(sdk.loadMedia).not.toHaveBeenCalled();
    });

    /** Start, Stop while the operator still chooses; returns what lets the picker open its session. */
    async function stoppedWhileChoosing(): Promise<() => void> {
      const open = sdk.requestSession.getMockImplementation();
      let choose = (): void => undefined;
      sdk.requestSession.mockImplementationOnce(() => new Promise((resolve) => {
        choose = (): void => { void open?.(); resolve(); };
      }));
      void controller.start(PROGRAM);
      await vi.advanceTimersByTimeAsync(PICKER_BY_MS + 100);
      expect(sdk.requestSession).toHaveBeenCalledTimes(1);
      await controller.stop();
      expect(sdk.endSession).not.toHaveBeenCalled();
      return () => { choose(); };
    }

    it('ends at once a session chosen after Stop', async () => {
      const choose = await stoppedWhileChoosing();
      choose();
      await flush();
      expect(sdk.endSession).toHaveBeenCalledTimes(1);
      answer(streamDoc());
      await flush();
      expect(sdk.endSession).toHaveBeenCalledTimes(1);
      expect(api.remove).toHaveBeenCalledWith('cs-1');
    });

    it('leaves a session chosen after Stop to a newer start, which ends it when it fails', async () => {
      const choose = await stoppedWhileChoosing();
      const stream = streamDoc({ id: 'cs-new', ready: false, segments: 0 });
      let answerNew = (): void => undefined;
      api.create.mockImplementationOnce(() => new Promise((resolve) => { answerNew = (): void => { resolve(stream); }; }));
      api.get.mockImplementation(() => Promise.resolve(stream));
      void controller.start(PROGRAM);
      await flush();
      choose();
      await flush();
      answerNew();
      await vi.advanceTimersByTimeAsync(1_000);
      expect(sdk.endSession).not.toHaveBeenCalled();
      await vi.advanceTimersByTimeAsync(17_000);
      expect(controller.getSnapshot().status).toBe('error');
      expect(sdk.endSession).toHaveBeenCalledTimes(1);
    });

    it('ends a session chosen after a second start failed', async () => {
      const choose = await stoppedWhileChoosing();
      api.create.mockRejectedValueOnce(refusal(409, 'cast-capacity'));
      await controller.start(PROGRAM);
      expect(controller.getSnapshot().status).toBe('error');
      choose();
      await flush();
      expect(sdk.endSession).toHaveBeenCalledTimes(1);
    });

    it('a picker that resolves late never ends the cast that plays by then', async () => {
      const choose = await stoppedWhileChoosing();
      await controller.start(PROGRAM);
      expect(controller.getSnapshot()).toMatchObject({ status: 'buffering', streamId: 'cs-1' });
      choose();
      await flush();
      api.create.mockRejectedValueOnce(refusal(409, 'cast-capacity'));
      await controller.start({ ...PROGRAM, key: 'feed:other' });
      await flush();
      expect(sdk.endSession).not.toHaveBeenCalled();
      expect(controller.getSnapshot()).toMatchObject({ status: 'buffering', streamId: 'cs-1' });
    });

    it('leaves a session alone that was only found', async () => {
      await sdk.context.requestSession();
      sdk.requestSession.mockClear();
      const started = controller.start(PROGRAM);
      await vi.advanceTimersByTimeAsync(PICKER_BY_MS + 100);
      expect(sdk.requestSession).not.toHaveBeenCalled();
      // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- CAF rejects with the bare code string
      sdk.loadMedia.mockImplementationOnce(() => Promise.reject('load_media_failed'));
      answer(streamDoc());
      await started;
      expect(controller.getSnapshot().status).toBe('error');
      expect(sdk.endSession).not.toHaveBeenCalled();
      expect(api.remove).toHaveBeenCalledWith('cs-1');
    });

    it('a cancelled picker returns to idle and deletes the stream when it comes', async () => {
      // eslint-disable-next-line @typescript-eslint/prefer-promise-reject-errors -- CAF rejects with the bare code string
      sdk.requestSession.mockImplementationOnce(() => Promise.reject('cancel'));
      const started = controller.start(PROGRAM);
      await vi.advanceTimersByTimeAsync(PICKER_BY_MS + 100);
      await started;
      expect(controller.getSnapshot()).toMatchObject({ status: 'idle', errorText: null });
      expect(api.remove).not.toHaveBeenCalled();
      answer(streamDoc());
      await flush();
      expect(api.remove).toHaveBeenCalledWith('cs-1');
    });
  });

  it('gives up after 15 s when the stream never becomes ready', async () => {
    api = fakeApi(streamDoc({ ready: false, segments: 0 }));
    make();
    const started = controller.start(PROGRAM);
    await vi.advanceTimersByTimeAsync(16_000);
    await started;
    const snap = controller.getSnapshot();
    expect(snap.status).toBe('error');
    expect(snap.errorText).toContain('15 seconds');
    expect(api.remove).toHaveBeenCalledWith('cs-1');
    expect(sdk.endSession).toHaveBeenCalledWith(true);
    expect(sdk.loadMedia).not.toHaveBeenCalled();
  });

  it('follows the receiver report: buffering, playing with resolution/latency, error with codes', async () => {
    make();
    await controller.start(PROGRAM);
    sdk.emitMessage(CAST_NAMESPACE, { v: 1, state: 'buffering', error: null, stats: null });
    expect(controller.getSnapshot().status).toBe('buffering');
    sdk.emitMessage(CAST_NAMESPACE, { v: 1, state: 'playing', error: null, stats: { width: 1920, height: 1080, latency_s: 7.2 } });
    expect(controller.getSnapshot()).toMatchObject({ status: 'playing', report: { width: 1920, height: 1080, latencyS: 7.2 } });
    sdk.emitMessage(CAST_NAMESPACE, {
      v: 1,
      state: 'error',
      error: { code: 905, detailed: 905, reason: 'INVALID_REQUEST', shaka_code: null, message: 'This TV cannot decode H.264 High 5.1.' },
      stats: null,
    });
    const snap = controller.getSnapshot();
    expect(snap.status).toBe('error');
    expect(snap.errorText).toBe('This TV cannot decode H.264 High 5.1.');
    expect(snap.errorDetail).toBe('code 905 · INVALID_REQUEST');
  });

  it('ignores a malformed custom message', async () => {
    make();
    await controller.start(PROGRAM);
    sdk.emitMessage(CAST_NAMESPACE, '{not json');
    sdk.emitMessage(CAST_NAMESPACE, { state: 'exploded' });
    expect(controller.getSnapshot().status).toBe('buffering');
  });

  it('says the TV has not reached this server after 10 s of LOAD with no playlist fetch', async () => {
    make();
    await controller.start(PROGRAM);
    await vi.advanceTimersByTimeAsync(TV_UNREACHABLE_MS - 2_500);
    expect(controller.getSnapshot().tvUnreachable).toBe(false);
    await vi.advanceTimersByTimeAsync(4_000);
    expect(controller.getSnapshot().tvUnreachable).toBe(true);
  });

  it('does not raise the hint once the TV fetched a playlist', async () => {
    api = fakeApi(streamDoc(), () => streamDoc({ fetches: { playlists: 3, segments: 9, cast_device: true } }));
    make();
    await controller.start(PROGRAM);
    await vi.advanceTimersByTimeAsync(14_000);
    expect(controller.getSnapshot().tvUnreachable).toBe(false);
  });

  it('stop ends the Cast session, deletes the stream and detaches every listener', async () => {
    make();
    await controller.start(PROGRAM);
    expect(sdk.messageListenerCount()).toBe(1);
    await controller.stop();
    expect(sdk.endSession).toHaveBeenCalledWith(true);
    expect(api.remove).toHaveBeenCalledWith('cs-1');
    expect(controller.getSnapshot().status).toBe('idle');
    expect(sdk.messageListenerCount()).toBe(0);
    expect(sdk.hasSessionStateHandler()).toBe(false);
  });

  it('re-sends an unanswered Stop DELETE with keepalive on pagehide', async () => {
    make();
    await controller.start(PROGRAM);
    api.remove.mockImplementationOnce(() => new Promise<void>(() => undefined));
    void controller.stop();
    await flush();
    window.dispatchEvent(new Event('pagehide'));
    expect(api.remove).toHaveBeenLastCalledWith('cs-1', { keepalive: true });
  });

  it('a closed tab (pagehide without Stop) deletes nothing', async () => {
    make();
    await controller.start(PROGRAM);
    window.dispatchEvent(new Event('pagehide'));
    expect(api.remove).not.toHaveBeenCalled();
  });

  it('a TV-side end (SESSION_ENDED, errorCode null) deletes the stream and goes idle', async () => {
    make();
    await controller.start(PROGRAM);
    sdk.emitSessionEnded();
    expect(controller.getSnapshot().status).toBe('idle');
    expect(api.remove).toHaveBeenCalledWith('cs-1');
  });

  it('sets the receiver volume and mute and follows VOLUME_CHANGED', async () => {
    make();
    await controller.start(PROGRAM);
    expect(controller.getSnapshot().volume).toBe(0.5);
    await controller.setVolume(0.3);
    expect(sdk.setVolume).toHaveBeenCalledWith(0.3);
    await controller.setMuted(true);
    expect(sdk.setMute).toHaveBeenCalledWith(true);
    sdk.emitVolume(0.8, false);
    expect(controller.getSnapshot()).toMatchObject({ volume: 0.8, muted: false });
  });

  describe('dispose during every async step leaves idle with no leaked listener and no LOAD', () => {
    it('while the stream is being created', async () => {
      let resolve: (value: ReturnType<typeof streamDoc>) => void = () => undefined;
      api.create.mockImplementationOnce(() => new Promise((r) => { resolve = r; }));
      make();
      const started = controller.start(PROGRAM);
      await flush();
      controller.dispose();
      resolve(streamDoc());
      await started;
      expect(controller.getSnapshot().status).toBe('idle');
      expect(sdk.requestSession).not.toHaveBeenCalled();
      expect(api.remove).toHaveBeenCalledWith('cs-1');
    });

    it('while the picker is open', async () => {
      let pick: () => void = () => undefined;
      sdk.requestSession.mockImplementationOnce(() => new Promise<void>((r) => { pick = r; }));
      make();
      const started = controller.start(PROGRAM);
      await flush();
      controller.dispose();
      pick();
      await started;
      expect(controller.getSnapshot().status).toBe('idle');
      expect(sdk.loadMedia).not.toHaveBeenCalled();
      expect(api.remove).toHaveBeenCalledWith('cs-1');
    });

    it('while waiting for ready', async () => {
      api = fakeApi(streamDoc({ ready: false }));
      make();
      const started = controller.start(PROGRAM);
      await flush();
      controller.dispose();
      await vi.advanceTimersByTimeAsync(1_000);
      await started;
      expect(sdk.loadMedia).not.toHaveBeenCalled();
      expect(controller.getSnapshot().status).toBe('idle');
    });

    it('while the LOAD is in flight', async () => {
      let loaded: () => void = () => undefined;
      sdk.loadMedia.mockImplementationOnce(() => new Promise<void>((r) => { loaded = r; }));
      make();
      const started = controller.start(PROGRAM);
      await flush();
      controller.dispose();
      loaded();
      await started;
      expect(controller.getSnapshot().status).toBe('idle');
      expect(sdk.messageListenerCount()).toBe(0);
      expect(sdk.hasSessionStateHandler()).toBe(false);
    });

    it('while playing: the cast keeps playing (no endSession, no DELETE), listeners gone, re-armable', async () => {
      make();
      await controller.start(PROGRAM);
      controller.dispose();
      expect(sdk.endSession).not.toHaveBeenCalled();
      expect(api.remove).not.toHaveBeenCalled();
      expect(sdk.messageListenerCount()).toBe(0);
      controller.activate();
      await flush();
      // StrictMode re-mount: the same controller re-attaches to the cast.
      expect(controller.getSnapshot()).toMatchObject({ status: 'buffering', streamId: 'cs-1' });
      expect(sdk.messageListenerCount()).toBe(1);
    });
  });

  it('re-attaches after a reload to the tab session and its listed stream', async () => {
    make();
    await controller.start(PROGRAM);
    controller.dispose();
    // A new page: a new controller, the SDK auto-joined the session.
    sdk.context.getCurrentSession = (): typeof sdk.session => sdk.session;
    resetCastSdkLoaderForTests();
    make();
    await flush();
    expect(api.list).toHaveBeenCalled();
    expect(controller.getSnapshot()).toMatchObject({ status: 'buffering', streamId: 'cs-1', targetName: 'Program' });
    sdk.emitMessage(CAST_NAMESPACE, { state: 'playing', stats: null });
    expect(controller.getSnapshot().status).toBe('playing');
  });

  it('does not re-attach when the stream is no longer listed', async () => {
    make();
    await controller.start(PROGRAM);
    controller.dispose();
    sdk.context.getCurrentSession = (): typeof sdk.session => sdk.session;
    const empty = fakeApi();
    empty.list.mockResolvedValue([]);
    make(APP_ID, empty);
    await flush();
    expect(controller.getSnapshot().status).toBe('idle');
  });

  describe('tracks (decision 7)', () => {
    it('derives audio/text tracks and the active ids from MEDIA_STATUS', async () => {
      make();
      await controller.start(PROGRAM);
      sdk.emitTracks(
        [
          { trackId: 1, type: 'AUDIO', name: 'English', language: 'en' },
          { trackId: 2, type: 'AUDIO', name: 'French', language: 'fr' },
          { trackId: 10, type: 'TEXT', name: 'English CC', language: 'en' },
        ],
        [1, 10],
      );
      const snap = controller.getSnapshot();
      expect(snap.audioTracks).toEqual([
        { id: 1, name: 'English', language: 'en' },
        { id: 2, name: 'French', language: 'fr' },
      ]);
      expect(snap.textTracks).toEqual([{ id: 10, name: 'English CC', language: 'en' }]);
      expect(snap.activeAudioId).toBe(1);
      expect(snap.activeTextId).toBe(10);
    });

    it('follows a new media session (the receiver moved to another rung): tracks and selection keep working', async () => {
      make();
      await controller.start(PROGRAM);
      sdk.emitTracks([{ trackId: 1, type: 'AUDIO', name: 'English', language: 'en' }], [1]);
      const before = sdk.editTracksInfo.mock.calls.length;
      sdk.emitMediaSession();
      sdk.emitTracks(
        [
          { trackId: 1, type: 'AUDIO', name: 'English', language: 'en' },
          { trackId: 2, type: 'AUDIO', name: 'French', language: 'fr' },
        ],
        [1],
      );
      expect(controller.getSnapshot().audioTracks).toHaveLength(2);
      await controller.selectAudio(2);
      expect(sdk.editTracksInfo.mock.calls.length).toBe(before + 1);
    });

    it('selectAudio sends editTracksInfo with the chosen audio id and the current text id', async () => {
      make();
      await controller.start(PROGRAM);
      sdk.emitTracks(
        [
          { trackId: 1, type: 'AUDIO', name: 'English', language: 'en' },
          { trackId: 2, type: 'AUDIO', name: 'French', language: 'fr' },
          { trackId: 10, type: 'TEXT', name: 'English CC', language: 'en' },
        ],
        [1, 10],
      );
      await controller.selectAudio(2);
      expect(sdk.editTracksInfo).toHaveBeenCalledWith(
        expect.objectContaining({ activeTrackIds: [2, 10] }),
        expect.anything(),
        expect.anything(),
      );
      expect(controller.getSnapshot().activeAudioId).toBe(2);
      expect(controller.getSnapshot().trackError).toBeNull();
    });

    it('selectText(null) switches subtitles off, keeping the current audio id', async () => {
      make();
      await controller.start(PROGRAM);
      sdk.emitTracks(
        [
          { trackId: 1, type: 'AUDIO', name: 'English', language: 'en' },
          { trackId: 10, type: 'TEXT', name: 'English CC', language: 'en' },
        ],
        [1, 10],
      );
      await controller.selectText(null);
      expect(sdk.editTracksInfo).toHaveBeenCalledWith(
        expect.objectContaining({ activeTrackIds: [1] }),
        expect.anything(),
        expect.anything(),
      );
      expect(controller.getSnapshot().activeTextId).toBeNull();
    });

    it('a failed editTracksInfo surfaces a sentence on trackError without throwing', async () => {
      make();
      await controller.start(PROGRAM);
      sdk.emitTracks(
        [
          { trackId: 1, type: 'AUDIO', name: 'English', language: 'en' },
          { trackId: 2, type: 'AUDIO', name: 'French', language: 'fr' },
        ],
        [1],
      );
      sdk.failNextEditTracksInfo('media_error');
      await expect(controller.selectAudio(2)).resolves.toBeUndefined();
      expect(controller.getSnapshot().trackError).not.toBeNull();
      // The selection did not change: the failed edit left it alone.
      expect(controller.getSnapshot().activeAudioId).toBe(1);
    });

    it('remembers the chosen audio/text language+name and sends it as LOAD customData on the next cast', async () => {
      make();
      await controller.start(PROGRAM);
      sdk.emitTracks(
        [
          { trackId: 1, type: 'AUDIO', name: 'English', language: 'en' },
          { trackId: 2, type: 'AUDIO', name: 'French', language: 'fr' },
          { trackId: 10, type: 'TEXT', name: 'English CC', language: 'en' },
        ],
        [1],
      );
      await controller.selectAudio(2);
      await controller.selectText(10);
      await controller.stop();
      // A fresh cast on the same tab (preferences are localStorage-backed, not session state).
      await controller.start(PROGRAM);
      const media = loadArg(sdk, 1).media;
      expect(media.customData).toMatchObject({
        audioLanguage: 'fr',
        audioName: 'French',
        textLanguage: 'en',
        textName: 'English CC',
      });
    });
  });

  describe('video switch (decision 2)', () => {
    it('creates the new output stream, LOADs it on the same session, then deletes the old stream, keeping preferences', async () => {
      api = fakeApi(streamDoc({ id: 'cs-1', output: 'cast-1' }), () => streamDoc({ id: 'cs-1', output: 'cast-1' }));
      make();
      await controller.start(PROGRAM);
      sdk.emitTracks([{ trackId: 1, type: 'AUDIO', name: 'English', language: 'en' }], [1]);
      await controller.selectAudio(1);

      const order: string[] = [];
      api.create.mockImplementation(() => {
        order.push('create');
        return Promise.resolve(streamDoc({ id: 'cs-2', output: 'cast-2' }));
      });
      api.remove.mockImplementation((id: string) => {
        order.push(`remove:${id}`);
        return Promise.resolve();
      });
      const originalLoad = sdk.loadMedia.getMockImplementation();
      sdk.loadMedia.mockImplementation((...args: unknown[]) => {
        order.push('load');
        return originalLoad?.(...(args as [unknown])) ?? Promise.resolve();
      });

      await controller.switchOutput('cast-2', 'Output 2');

      expect(order).toEqual(['create', 'load', 'remove:cs-1']);
      expect(api.create).toHaveBeenCalledWith({ output: 'cast-2' });
      expect(controller.getSnapshot().output).toBe('cast-2');
      expect(controller.getSnapshot().streamId).toBe('cs-2');
      const media = loadArg(sdk, 1).media;
      expect(media.customData).toMatchObject({ audioLanguage: 'en', audioName: 'English' });
    });

    it('a refused switch shows the refusal sentence and keeps the previous cast running', async () => {
      make();
      await controller.start(PROGRAM);
      api.create.mockRejectedValueOnce(refusal(409, 'cast-capacity', 'busy'));
      await controller.switchOutput('cast-2', 'Output 2');
      const snap = controller.getSnapshot();
      expect(snap.errorText).toContain('Every cast output is in use');
      // Still showing the original cast.
      expect(snap.output).toBe('cast-1');
      expect(snap.streamId).toBe('cs-1');
      expect(sdk.loadMedia).toHaveBeenCalledTimes(1);
    });

    it('a rejected LOAD keeps watching the old stream and leaves track selection working on it (MEDIA-2)', async () => {
      api = fakeApi(streamDoc({ id: 'cs-1', output: 'cast-1' }), () => streamDoc({ id: 'cs-1', output: 'cast-1' }));
      make();
      await controller.start(PROGRAM);

      api.create.mockImplementationOnce(() => Promise.resolve(streamDoc({ id: 'cs-2', output: 'cast-2' })));
      sdk.loadMedia.mockRejectedValueOnce(new Error('LOAD refused by receiver'));

      await controller.switchOutput('cast-2', 'Output 2');

      // The old stream is still the active one; the replacement was deleted,
      // the old one was never removed.
      const snap = controller.getSnapshot();
      expect(snap.output).toBe('cast-1');
      expect(snap.streamId).toBe('cs-1');
      expect(api.remove).toHaveBeenCalledWith('cs-2');
      expect(api.remove).not.toHaveBeenCalledWith('cs-1');

      // The poll still targets the OLD stream (cs-1), not the deleted cs-2.
      api.get.mockClear();
      await vi.advanceTimersByTimeAsync(POLL_MS);
      expect(api.get).toHaveBeenCalledWith('cs-1');
      expect(api.get).not.toHaveBeenCalledWith('cs-2');

      // Track selection still works: editTracksInfo fires on the OLD media
      // session (the only one the SDK mock tracks), not a dangling replacement.
      sdk.emitTracks([{ trackId: 1, type: 'AUDIO', name: 'English', language: 'en' }], [1]);
      await controller.selectAudio(1);
      expect(sdk.editTracksInfo).toHaveBeenCalledWith(
        expect.objectContaining({ activeTrackIds: [1] }),
        expect.anything(),
        expect.anything(),
      );
      expect(controller.getSnapshot().trackError).toBeNull();
    });
  });
});
