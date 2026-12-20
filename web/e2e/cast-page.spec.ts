import { test, expect } from '@playwright/test';
import type { Page } from '@playwright/test';

// The operator Cast page with a fake Cast sender SDK (no TV needed): a running
// browser cast re-attaches from storage, the "receiver" posts reports with the
// stats block, and the page shows session card, ladder, tracks and the drawer.
// With CAST_SCREENSHOTS=<dir> it also writes desktop and phone captures.
const NS = 'urn:x-cast:studio.conspect.cast';

async function installFakeCast(page: Page): Promise<void> {
  await page.addInitScript(({ ns }) => {
    const w = window as unknown as Record<string, unknown>;
    const listeners: ((n: string, m: string) => void)[] = [];
    const sent: unknown[] = [];
    const tracks = [
      { trackId: 1, type: 'AUDIO', name: 'English 5.1', language: 'en' },
      { trackId: 2, type: 'AUDIO', name: 'Français', language: 'fr' },
      { trackId: 3, type: 'AUDIO', name: 'Español (AD)', language: 'es' },
      { trackId: 10, type: 'TEXT', name: 'English CC', language: 'en' },
      { trackId: 11, type: 'TEXT', name: 'Français', language: 'fr' },
    ];
    const media = {
      media: { tracks }, playerState: 'PLAYING', idleReason: null, activeTrackIds: [1, 10],
      addUpdateListener() {}, removeUpdateListener() {}, stop() {},
      editTracksInfo(req: { activeTrackIds: number[] }, ok: () => void) { media.activeTrackIds = req.activeTrackIds; (w.__edits as unknown[]).push(req.activeTrackIds); ok(); },
    };
    w.__edits = [];
    w.__sent = sent;
    const session = {
      sessionId: 's1', getCastDevice: () => ({ friendlyName: 'Living Room TV' }), getMediaSession: () => media,
      endSession() {}, getVolume: () => 0.6, isMute: () => false, setVolume: () => Promise.resolve(), setMute: () => Promise.resolve(),
      addEventListener() {}, removeEventListener() {}, loadMedia: () => Promise.resolve(),
      addMessageListener(_n: string, l: (n: string, m: string) => void) { listeners.push(l); },
      removeMessageListener() {},
      sendMessage(_n: string, d: unknown) { sent.push(d); return Promise.resolve(); },
    };
    w.__emit = (m: unknown): void => { listeners.forEach((l) => { l(ns, JSON.stringify(m)); }); };
    const context = { setOptions() {}, requestSession: () => Promise.resolve(), getCurrentSession: () => session, addEventListener() {}, removeEventListener() {} };
    w.cast = { framework: { CastContext: { getInstance: () => context }, CastContextEventType: { SESSION_STATE_CHANGED: 'S' }, SessionEventType: { VOLUME_CHANGED: 'V', MEDIA_SESSION: 'M' }, SessionState: {} } };
    class Req { constructor(public activeTrackIds: number[]) {} }
    w.chrome = { cast: { AutoJoinPolicy: { ORIGIN_SCOPED: 'o' }, media: { DEFAULT_MEDIA_RECEIVER_APP_ID: 'x', EditTracksInfoRequest: Req, TrackType: {} }, ErrorCode: {} } };
    localStorage.setItem('conspect.cast.active', JSON.stringify({ sessionId: 's1', streamId: 'stream-abcdef-123456', key: 'feed:bus:program', name: 'Program' }));
  }, { ns: NS });
}

async function mockApi(page: Page): Promise<void> {
  const now = Date.now();
  const stream = {
    id: 'stream-abcdef-123456', output: 'cast-1', content_type: 'application/vnd.apple.mpegurl', hls_segment_format: 'fmp4', hls_video_segment_format: 'fmp4',
    ready: true, segments: 42, expires_unix_ms: now + 60_000, fetches: { playlists: 12, segments: 40, cast_device: true }, feed: { bus: 'program' },
    transport: { rung: 'moq', since_unix_ms: now - 120_000, stalled: false, first_frame_ms: 820, resets: { soft: 1, hard: 0 }, latency_ms: { median: 410, p95: 620, method: 'frame', samples: 30 },
      fallbacks: [{ rung: 'srt', stage: 'connect', at_unix_ms: now - 125_000, ms: 3000 }] },
    receiver: { build: 'a1b2c3d4', kind: 'web', ua: 'Mozilla/5.0 CrKey/1.56 Chrome/126.0.6478.0', received_unix_ms: now, need: {}, skip: [{ rung: 'srt', seconds: 45 }], caps: { wt: true, mse: true, rtc: true, rtc_opus: true, vdec: 'supported', vdec_hw: true, adec: 'supported', rtc_h264: [] } },
    last_report: { received_unix_ms: now, report: { v: 1, state: 'playing' } },
  };
  await page.route('**/api/v1/**', (route) => route.fulfill({ json: [] }));
  await page.route('**/api/v1/auth/status*', (route) => route.fulfill({ json: { auth_required: false, authenticated: true } }));
  await page.route('**/api/v1/cast/config', (route) => route.fulfill({ json: { namespace: NS, receiver_path: '/cast/receiver/', receiver_app_id: '8E05190C', outputs: [{ id: 'cast-1', active: true, ready: true, streams: 1 }] } }));
  await page.route('**/api/v1/cast/streams', (route) => route.fulfill({ json: [stream] }));
  await page.route('**/api/v1/cast/streams/*', (route) => route.fulfill({ json: stream }));
  await page.route('**/api/v1/discovery**', (route) => route.fulfill({ json: [] }));
  await page.route('**/api/v1/preview/program.jpg', (route) => route.fulfill({ status: 404, body: '' }));
  await page.routeWebSocket('**/api/v1/ws*', (ws) => { ws.onMessage(() => { /* keep open */ }); });
}

async function emitNerd(page: Page): Promise<void> {
  await page.evaluate(() => {
    (window as unknown as { __emit: (m: unknown) => void }).__emit({
      v: 1, state: 'playing', stats: { width: 1920, height: 1080, latency_s: 0.41 },
      nerd: { v: 1, rung: 'moq', rung_mode: 'auto', rtt_ms: 24, latency_ms: { median: 410, p95: 620 }, buffer_s: { video: 1.2, audio: 1.3 }, bitrate_bps: { video: 4_200_000, audio: 192_000, net: 4_600_000 },
        res: { w: 1920, h: 1080, fps: 29.97 }, frames: { decoded: 5400, dropped: 6, stalls: 0 }, avsync_ms: 12, codec: { video: 'avc1.640028', audio: 'mp4a.40.2' },
        levels_db: [{ id: 1, peak: -4, rms: -18 }, { id: 2, peak: -30, rms: -42 }, { id: 3, peak: -60, rms: -60 }],
        steps: [{ at_ms: Date.now() - 125_000, from: 'srt', to: 'moq', reason: 'connect' }], env: { chrome: '126.0.6478.0', wt: true, mse: true, rtc: true, build: 'a1b2c3d4' } },
    });
  });
}

test('cast page: session card, ladder lock, tracks, stats drawer', async ({ page }) => {
  await installFakeCast(page);
  await mockApi(page);
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto('/cast');
  // The page opens on "Your displays"; the browser sender is one click away.
  await page.getByRole('button', { name: /Cast from this browser/ }).click();
  await expect(page.getByTestId('transport-ladder')).toBeVisible({ timeout: 15000 });
  await emitNerd(page);
  await expect(page.getByTestId('live-badge')).toBeVisible();
  await expect(page.getByRole('radio', { name: /MoQ/ })).toBeVisible();
  await page.getByRole('radio', { name: /MoQ/ }).click();
  expect(await page.evaluate(() => (window as unknown as { __sent: unknown[] }).__sent)).toContainEqual({ v: 1, cmd: 'rung', mode: 'lock', rung: 'moq' });
  await page.getByRole('radio', { name: /Français/ }).first().click();
  expect(await page.evaluate(() => (window as unknown as { __edits: unknown[] }).__edits)).toContainEqual([2, 10]);
  await page.keyboard.press('s');
  if (process.env.CAST_SCREENSHOTS) await page.screenshot({ path: `${process.env.CAST_SCREENSHOTS}/cast-desktop.png`, fullPage: true });
  await page.keyboard.press('i');
  await expect(page.getByTestId('stats-drawer')).toBeVisible();
  await expect(page.getByTestId('stats-drawer').getByText('1920×1080 @ 29.97 fps')).toBeVisible();
  if (process.env.CAST_SCREENSHOTS) await page.screenshot({ path: `${process.env.CAST_SCREENSHOTS}/cast-stats.png` });
  await page.keyboard.press('Escape');
  await page.setViewportSize({ width: 390, height: 844 });
  await page.getByRole('radiogroup', { name: 'Audio' }).scrollIntoViewIfNeeded();
  if (process.env.CAST_SCREENSHOTS) await page.screenshot({ path: `${process.env.CAST_SCREENSHOTS}/cast-phone.png`, fullPage: false });
  await page.goto('/outputs');
  await expect(page.getByTestId('cast-launcher-live').first()).toBeVisible();
  if (process.env.CAST_SCREENSHOTS) await page.screenshot({ path: `${process.env.CAST_SCREENSHOTS}/outputs-cast.png` });
});
