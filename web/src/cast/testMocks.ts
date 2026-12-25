// Test-only mocks of the Cast Web Sender SDK surface this app calls. Install
// with `installMockCastSdk()` in a test's `beforeEach`/`beforeAll`, and remove
// with `window.cast = window.chrome = undefined` style cleanup — tests do
// their own teardown so this stays a pure factory.
import { vi } from 'vitest';
import type { Mock } from 'vitest';
import type { CastContext, CastDevice, CastError, CastSession, CastSessionStateEventData, CastVolumeEventData, ChromeCastMedia, ChromeCastMediaNamespace, ChromeCastNamespace, ChromeCastTrack, ChromeCastMediaInfoData } from './castTypes';

// `castTypes.ts` declares the SDK's media constructors as `declare class`
// (type-only — there is no runtime SDK to load in tests). These are minimal
// REAL runtime stand-ins so `new chromeCast.media.MediaInfo(...)` etc. work
// exactly like the production code path, just without the real SDK.
class MockMediaInfo {
  contentId: string;
  contentUrl?: string;
  contentType: string;
  streamType = '';
  customData?: Record<string, unknown>;
  hlsSegmentFormat?: string;
  hlsVideoSegmentFormat?: string;
  metadata?: { metadataType: number; title?: string };
  tracks?: readonly ChromeCastTrack[] | null;
  constructor(contentId: string, contentType: string) {
    this.contentId = contentId;
    this.contentType = contentType;
  }
}

class MockGenericMediaMetadata {
  metadataType = 0;
  title?: string;
}

class MockLoadRequest {
  media: MockMediaInfo;
  constructor(media: MockMediaInfo) {
    this.media = media;
  }
}

class MockEditTracksInfoRequest {
  activeTrackIds: readonly number[];
  constructor(activeTrackIds: readonly number[]) {
    this.activeTrackIds = activeTrackIds;
  }
}

export interface MockCastSdk {
  readonly context: CastContext;
  readonly session: CastSession;
  readonly mediaSession: ChromeCastMedia;
  /**
   * Simulate SESSION_STATE_CHANGED → SESSION_ENDED exactly as CAF builds it:
   * `errorCode` is `null` on a clean end, a code string on a failure.
   */
  emitSessionEnded: (errorCode?: string) => void;
  /**
   * Simulate a media status update as CAF delivers it: the properties change,
   * then the listener is called with `isAlive` (false for every IDLE state).
   */
  emitMediaUpdate: (status: { playerState: string; idleReason?: string }) => void;
  /** Deliver a custom-namespace message exactly as CAF does: `(namespace, jsonString)`. */
  emitMessage: (namespace: string, message: unknown) => void;
  /** Simulate a receiver volume change (properties change, then VOLUME_CHANGED). */
  emitVolume: (level: number, muted?: boolean) => void;
  /** Simulate CAF creating a new media session (the receiver loaded the item again): MEDIA_SESSION fires. */
  emitMediaSession: () => void;
  /**
   * Simulate the receiver publishing `media.tracks` + `activeTrackIds` in
   * MEDIA_STATUS (CAF: properties change, then the update listener fires).
   */
  emitTracks: (tracks: readonly ChromeCastTrack[], activeTrackIds: readonly number[]) => void;
  /** Active custom-namespace listeners (leak checks). */
  readonly messageListenerCount: () => number;
  /** Whether a SESSION_STATE_CHANGED handler is registered (leak checks). */
  readonly hasSessionStateHandler: () => boolean;
  readonly requestSession: Mock<() => Promise<void>>;
  readonly setVolume: Mock<(level: number) => Promise<void>>;
  readonly setMute: Mock<(muted: boolean) => Promise<void>>;
  readonly sendMessage: Mock<(namespace: string, data: unknown) => Promise<void>>;
  readonly loadMedia: Mock<(request: unknown) => Promise<void>>;
  readonly endSession: Mock<(stopCasting: boolean) => void>;
  readonly editTracksInfo: Mock<(request: { activeTrackIds: readonly number[] }, successCallback?: () => void, errorCallback?: (error: CastError) => void) => void>;
  /** Make the next `editTracksInfo` call reject with this CAF error (code string or object). */
  readonly failNextEditTracksInfo: (error: CastError | string) => void;
}

/**
 * Install a mock `window.cast` / `window.chrome.cast` and trigger
 * `__onGCastApiAvailable(true)` so `loadCastSdk()` resolves immediately
 * without injecting a real `<script>` tag.
 */
export function installMockCastSdk(options: { deviceName?: string } = {}): MockCastSdk {
  const deviceName = options.deviceName ?? 'Living Room TV';
  let mediaUpdateListener: ((isAlive?: boolean) => void) | null = null;
  let nextEditTracksInfoError: CastError | string | null = null;
  const toCastError = (error: CastError | string): CastError => (typeof error === 'string' ? { code: error } : error);
  const editTracksInfo = vi.fn(
    (request: { activeTrackIds: readonly number[] }, successCallback?: () => void, errorCallback?: (error: CastError) => void) => {
      const error = nextEditTracksInfoError;
      nextEditTracksInfoError = null;
      if (error !== null) {
        errorCallback?.(toCastError(error));
        return;
      }
      mutableMedia.activeTrackIds = request.activeTrackIds;
      successCallback?.();
    },
  );
  // The real `chrome.cast.media.Media` exposes its state as properties; the
  // tracks list lives on the nested `media` (`MediaInfo`), not on `Media`
  // itself — only `activeTrackIds` is on the outer `Media`.
  const nestedMediaInfo: ChromeCastMediaInfoData = {
    contentId: '',
    contentType: '',
    streamType: '',
    tracks: null,
  };
  const mediaSession: ChromeCastMedia & { playerState?: string; idleReason?: string | null } = {
    media: nestedMediaInfo,
    playerState: 'PLAYING',
    idleReason: null,
    activeTrackIds: null,
    addUpdateListener: (listener: (isAlive?: boolean) => void) => {
      mediaUpdateListener = listener;
    },
    removeUpdateListener: () => {
      mediaUpdateListener = null;
    },
    stop: vi.fn((_request, successCallback: () => void) => {
      successCallback();
    }),
    editTracksInfo,
  };
  const mutableMedia = mediaSession as { activeTrackIds?: readonly number[] | null };

  const device: CastDevice = { friendlyName: deviceName };

  const loadMedia = vi.fn(() => Promise.resolve());
  // Real CAF: endSession(true) stops the receiver, then the context fires
  // SESSION_ENDED with errorCode null.
  const endSession = vi.fn((stopCasting: boolean) => {
    // eslint-disable-next-line @typescript-eslint/no-meaningless-void-operator -- real CAF endSession(stopCasting) signature
    void stopCasting;
    hasSession = false;
    sessionStateHandler?.({ sessionState: 'SESSION_ENDED', errorCode: null });
  });

  let volume = 0.5;
  let muted = false;
  const messageListeners = new Map<string, Set<(namespace: string, message: string) => void>>();
  const volumeHandlers = new Set<(event: CastVolumeEventData) => void>();
  const mediaSessionHandlers = new Set<(event: CastVolumeEventData) => void>();
  const notifyVolume = (): void => {
    volumeHandlers.forEach((handler) => { handler({ volume, isMute: muted }); });
  };
  const setVolume = vi.fn((level: number) => {
    volume = level;
    notifyVolume();
    return Promise.resolve();
  });
  const setMute = vi.fn((isMute: boolean) => {
    muted = isMute;
    notifyVolume();
    return Promise.resolve();
  });
  const sendMessage = vi.fn((namespace: string, data: unknown) => {
    // eslint-disable-next-line @typescript-eslint/no-meaningless-void-operator -- real CAF sendMessage(namespace, data) signature
    void namespace;
    // eslint-disable-next-line @typescript-eslint/no-meaningless-void-operator -- real CAF sendMessage(namespace, data) signature
    void data;
    return Promise.resolve();
  });

  const session: CastSession = {
    sessionId: 'mock-session-1',
    getCastDevice: () => device,
    loadMedia,
    // Real CAF: null on a session our picker just opened, until a LOAD.
    getMediaSession: () => (pickedEmpty && loadMedia.mock.calls.length === 0 ? null : mediaSession),
    endSession,
    getVolume: () => volume,
    isMute: () => muted,
    setVolume,
    setMute,
    // Real CAF: session.addEventListener(cast.framework.SessionEventType.*, handler).
    addEventListener: (eventType: string, handler: (event: CastVolumeEventData) => void) => {
      (eventType === 'mediasession' ? mediaSessionHandlers : volumeHandlers).add(handler);
    },
    removeEventListener: (eventType: string, handler: (event: CastVolumeEventData) => void) => {
      (eventType === 'mediasession' ? mediaSessionHandlers : volumeHandlers).delete(handler);
    },
    addMessageListener: (namespace, listener) => {
      const set = messageListeners.get(namespace) ?? new Set();
      set.add(listener);
      messageListeners.set(namespace, set);
    },
    removeMessageListener: (namespace, listener) => {
      messageListeners.get(namespace)?.delete(listener);
    },
    sendMessage,
  };

  let sessionStateHandler: ((event: CastSessionStateEventData) => void) | null = null;

  const requestSession = vi.fn(() => {
    hasSession = true;
    pickedEmpty = true;
    return Promise.resolve();
  });

  let hasSession = false;
  let pickedEmpty = false;

  const context: CastContext = {
    setOptions: vi.fn(),
    requestSession,
    getCurrentSession: () => (hasSession ? session : null),
    addEventListener: (_eventType: string, handler: (event: CastSessionStateEventData) => void) => {
      sessionStateHandler = handler;
    },
    removeEventListener: () => {
      sessionStateHandler = null;
    },
  };

  const media: ChromeCastMediaNamespace = {
    MediaInfo: MockMediaInfo,
    GenericMediaMetadata: MockGenericMediaMetadata,
    LoadRequest: MockLoadRequest,
    EditTracksInfoRequest: MockEditTracksInfoRequest,
    StreamType: { LIVE: 'LIVE', BUFFERED: 'BUFFERED', OTHER: 'OTHER' },
    HlsSegmentFormat: { TS: 'TS', FMP4: 'FMP4' },
    HlsVideoSegmentFormat: { MPEG2_TS: 'MPEG2_TS', FMP4: 'FMP4' },
    MetadataType: { GENERIC: 0 },
    PlayerState: { IDLE: 'IDLE', PLAYING: 'PLAYING', PAUSED: 'PAUSED', BUFFERING: 'BUFFERING' },
    TrackType: { AUDIO: 'AUDIO', TEXT: 'TEXT', VIDEO: 'VIDEO' },
    DEFAULT_MEDIA_RECEIVER_APP_ID: 'CC1AD845',
  };

  const chromeCast: ChromeCastNamespace = {
    AutoJoinPolicy: { ORIGIN_SCOPED: 'origin_scoped', TAB_AND_ORIGIN_SCOPED: 'tab_and_origin_scoped', PAGE_SCOPED: 'page_scoped' },
    media,
    ErrorCode: {},
  };

  window.chrome = { cast: chromeCast };
  window.cast = {
    framework: {
      CastContext: { getInstance: () => context },
      CastContextEventType: { SESSION_STATE_CHANGED: 'sessionstatechanged' },
      SessionEventType: { VOLUME_CHANGED: 'volumechanged', MEDIA_SESSION: 'mediasession' },
      SessionState: {
        NO_SESSION: 'NO_SESSION',
        SESSION_STARTING: 'SESSION_STARTING',
        SESSION_STARTED: 'SESSION_STARTED',
        SESSION_START_FAILED: 'SESSION_START_FAILED',
        SESSION_ENDING: 'SESSION_ENDING',
        SESSION_ENDED: 'SESSION_ENDED',
        SESSION_RESUMED: 'SESSION_RESUMED',
      },
    },
  };
  // Fire the availability callback the loader awaits, exactly as the real
  // gstatic script does once loaded — but synchronously since no script tag
  // was actually injected in tests (the loader short-circuits via the
  // pre-existing `window.cast`).
  window.__onGCastApiAvailable?.(true);

  return {
    context,
    session,
    mediaSession,
    emitSessionEnded: (errorCode?: string): void => {
      sessionStateHandler?.({
        sessionState: 'SESSION_ENDED',
        errorCode: errorCode ?? null,
      });
    },
    emitMediaUpdate: (status): void => {
      const mutable = mediaSession as { playerState?: string; idleReason?: string | null };
      mutable.playerState = status.playerState;
      mutable.idleReason = status.idleReason ?? null;
      mediaUpdateListener?.(status.playerState !== 'IDLE');
    },
    emitMessage: (namespace: string, message: unknown): void => {
      // CAF hands the listener the raw JSON text.
      const text = typeof message === 'string' ? message : JSON.stringify(message);
      messageListeners.get(namespace)?.forEach((listener) => { listener(namespace, text); });
    },
    emitMediaSession: (): void => {
      mediaSessionHandlers.forEach((handler) => { handler({ volume, isMute: muted }); });
    },
    emitVolume: (level: number, isMute = false): void => {
      volume = level;
      muted = isMute;
      notifyVolume();
    },
    emitTracks: (tracks, activeTrackIds): void => {
      nestedMediaInfo.tracks = tracks;
      mutableMedia.activeTrackIds = activeTrackIds;
      mediaUpdateListener?.(true);
    },
    messageListenerCount: (): number =>
      [...messageListeners.values()].reduce((n, set) => n + set.size, 0),
    hasSessionStateHandler: (): boolean => sessionStateHandler !== null,
    requestSession,
    loadMedia,
    endSession,
    setVolume,
    setMute,
    editTracksInfo,
    failNextEditTracksInfo: (error: CastError | string): void => {
      nextEditTracksInfoError = error;
    },
    sendMessage,
  };
}
