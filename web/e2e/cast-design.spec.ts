import { test, expect } from '@playwright/test';
import type { Page, Route } from '@playwright/test';
import { mkdirSync, writeFileSync } from 'node:fs';

// Design-evidence captures of the CURRENT Cast UI, from realistic synthetic API
// data (no real devices). One test per viewport × theme × locale; each walks
// every Cast state, writes <OUT>/<locale>/<theme>/<viewport>/<state>.png and
// soft-asserts there is no horizontal page overflow. Overflow is also written
// to <OUT>/overflow-*.json. Run from web with CAST_DESIGN_OUT set:
// npx playwright test e2e/cast-design.spec.ts --project=chromium
const NS = 'urn:x-cast:studio.conspect.cast';
const OUT = process.env.CAST_DESIGN_OUT ?? 'test-results/cast-design';
const VIEWPORTS = [{ name: 'desktop-1280', width: 1280, height: 900 }, { name: 'mobile-390', width: 390, height: 844 }] as const;
const THEMES = ['light', 'dark'] as const;
const LOCALES = ['en', 'ar'] as const;

type Mode = 'populated' | 'empty' | 'loading' | 'error' | 'chooser' | 'chooser-empty';
interface Scenario { readonly name: string; readonly mode: Mode; readonly url: string; readonly act?: (page: Page) => Promise<void>; readonly ready: (page: Page) => Promise<void> }

const overflow: { combo: string; state: string; scrollWidth: number; clientWidth: number }[] = [];

function sessions(now: number): unknown[] {
  const base = { output: 'cast-1', state: 'ONLINE', media_url: 'https://engine.example/cast/<redacted>/master.m3u8' };
  const report = (r: unknown): unknown => ({ received_unix_ms: now, report: r });
  return [
    { ...base, id: 'cast-session-0001', address: '[2001:db8::21]:8009', name: 'Living Room TV', feed: { bus: 'program' }, maintain: true, player_state: 'playing', started_unix_ns: (now - 600_000) * 1e6, last_report: report({ v: 1, state: 'playing', stats: { width: 1920, height: 1080, latency_s: 0.9 } }) },
    { ...base, id: 'cast-session-0002', address: '[2001:db8::22]:8009', name: 'Lobby Display — Ground Floor East Entrance (Samsung 55")', feed: { source: 'cam-1' }, maintain: true, player_state: 'connecting', retry: { attempt: 3, delay_seconds: 30, next_retry_unix_ms: now + 24_000, reason: 'network' } },
    { ...base, id: 'cast-session-0003', address: '[2001:db8::23]:8009', name: 'Boardroom', feed: { layout: 'wall' }, maintain: true, player_state: 'preempted', retry: { attempt: 1, delay_seconds: 60, next_retry_unix_ms: now + 48_000, reason: 'busy' } },
    { ...base, id: 'cast-session-0004', address: '[2001:db8::24]:8009', name: 'Green Room', feed: { bus: 'preview' }, maintain: false, player_state: 'load-failed', idle_reason: 'ERROR', last_report: report({ v: 1, state: 'error', error: { code: 'LOAD_FAILED', message: 'The display could not decode the stream.' } }) },
    { ...base, id: 'cast-session-0005', address: '[2001:db8::25]:8009', name: 'مكتب الاستقبال', feed: { bus: 'program' }, maintain: false, player_state: 'idle', idle_reason: 'FINISHED' },
    { ...base, id: 'cast-session-0006', address: '[2001:db8::26]:8009', name: 'Kitchen Hub', feed: { bus: 'program' }, maintain: false, player_state: 'paused' },
  ];
}

const DISCOVERED = [
  { key: 'cast:living', name: 'Living-Room-TV._googlecast._tcp.local', host: 'living.local', driver_kind: 'cast', service_type: '_googlecast._tcp', port: 8009, primary_address: '[2001:db8::21]:8009', endpoints: [], last_seen_unix_ns: 1, txt: { fn: 'Living\\032Room\\032TV', md: 'Chromecast Ultra' } },
  { key: 'cast:atrium', name: 'Atrium', host: 'atrium.local', driver_kind: 'cast', service_type: '_googlecast._tcp', port: 8009, primary_address: '[2001:db8::31]:8009', endpoints: [], last_seen_unix_ns: 1, txt: { fn: 'Atrium Wall (Sony BRAVIA 85" in the north atrium)', md: 'Google TV Streamer' } },
  { key: 'cast:gym', name: 'Gym', host: 'gym.local', driver_kind: 'cast', service_type: '_googlecast._tcp', port: 8009, primary_address: '[2001:db8::32]:8009', endpoints: [], last_seen_unix_ns: 1, txt: { fn: 'Gym Hub', md: 'Nest Hub Max' } },
  { key: 'cast:ar', name: 'Majlis', host: 'majlis.local', driver_kind: 'cast', service_type: '_googlecast._tcp', port: 8009, primary_address: '[2001:db8::33]:8009', endpoints: [], last_seen_unix_ns: 1, txt: { fn: 'شاشة المجلس', md: 'Chromecast' } },
  { key: 'dev:ndi', name: 'NDI cam', host: 'ndi.local', driver_kind: 'ndi', service_type: '_ndi._tcp', port: 5960, primary_address: '[2001:db8::40]:5960', endpoints: [], last_seen_unix_ns: 1, txt: {} },
];

async function mockApi(page: Page, mode: Mode): Promise<void> {
  const now = Date.now();
  const json = (route: Route, body: unknown, status = 200): Promise<void> => route.fulfill({ status, json: body });
  await page.route('**/api/v1/**', (route) => json(route, []));
  await page.route('**/api/v1/auth/status*', (route) => json(route, { auth_required: false, authenticated: true }));
  await page.route('**/api/v1/switcher/**', (route) => json(route, { program_source: 'cam-1', preview_source: 'cam-2', tick: 1, in_flight: false }));
  await page.route('**/api/v1/layouts', (route) => json(route, [{ id: 'wall', name: 'Studio wall' }, { id: 'quad', name: 'Quad split' }]));
  await page.route('**/api/v1/sources', (route) => json(route, [{ id: 'cam-1', name: 'Camera 1', body: { kind: 'srt' } }, { id: 'cam-2', name: 'Camera 2', body: { kind: 'srt' } }]));
  await page.route('**/api/v1/cast/sessions', async (route) => {
    if (route.request().method() !== 'GET') return json(route, {}, 500);
    if (mode === 'loading') { await new Promise((r) => setTimeout(r, 20_000)); return route.abort().catch(() => undefined); } // stays pending while captured
    if (mode === 'error') return json(route, { type: 'about:blank', title: 'Engine unreachable', status: 503, detail: 'The engine did not answer in time.' }, 503);
    return json(route, mode === 'empty' || mode === 'chooser-empty' ? [] : sessions(now));
  });
  await page.route('**/api/v1/discovery/devices', (route) => json(route, mode === 'chooser-empty' ? [] : DISCOVERED));
  await page.route('**/api/v1/discovery/devices/scan', (route) => json(route, { operation_id: 'op-1', budget_ms: 500, note: 'scan started', service_types: ['_googlecast._tcp'] }, 202));
  await page.route('**/api/v1/preview/**', (route) => route.fulfill({ status: 404, body: '' }));
  await page.route('**/api/v1/cast/config', (route) => json(route, { namespace: NS, receiver_path: '/cast/receiver/', receiver_app_id: '8E05190C', outputs: [{ id: 'cast-1', active: true, ready: true, streams: 1 }] }));
  const stream = {
    id: 'stream-abcdef-123456', output: 'cast-1', content_type: 'application/vnd.apple.mpegurl', hls_segment_format: 'fmp4', hls_video_segment_format: 'fmp4',
    ready: true, segments: 42, expires_unix_ms: now + 60_000, fetches: { playlists: 12, segments: 40, cast_device: true }, feed: { bus: 'program' },
    transport: { rung: 'moq', since_unix_ms: now - 120_000, stalled: false, first_frame_ms: 820, resets: { soft: 1, hard: 0 }, latency_ms: { median: 410, p95: 620, method: 'frame', samples: 30 }, fallbacks: [{ rung: 'srt', stage: 'connect', at_unix_ms: now - 125_000, ms: 3000 }] },
    receiver: { build: 'a1b2c3d4', kind: 'web', ua: 'Mozilla/5.0 CrKey/1.56 Chrome/126.0.6478.0', received_unix_ms: now, need: {}, skip: [{ rung: 'srt', seconds: 45 }], caps: { wt: true, mse: true, rtc: true, rtc_opus: true, vdec: 'supported', vdec_hw: true, adec: 'supported', rtc_h264: [] } },
    last_report: { received_unix_ms: now, report: { v: 1, state: 'playing' } },
  };
  await page.route('**/api/v1/cast/streams', (route) => json(route, [stream]));
  await page.route('**/api/v1/cast/streams/*', (route) => json(route, stream));
  await page.routeWebSocket('**/api/v1/ws*', (ws) => { ws.onMessage(() => { /* keep open */ }); });
}

/** A fake Cast sender SDK with a running browser session (no TV). */
async function installFakeCast(page: Page): Promise<void> {
  await page.addInitScript(({ ns }) => {
    const w = window as unknown as Record<string, unknown>;
    const listeners: ((n: string, m: string) => void)[] = [];
    const tracks = [
      { trackId: 1, type: 'AUDIO', name: 'English 5.1', language: 'en' }, { trackId: 2, type: 'AUDIO', name: 'Français', language: 'fr' },
      { trackId: 10, type: 'TEXT', name: 'English CC', language: 'en' }, { trackId: 11, type: 'TEXT', name: 'Français', language: 'fr' },
    ];
    const media = { media: { tracks }, playerState: 'PLAYING', idleReason: null, activeTrackIds: [1, 10], addUpdateListener() {}, removeUpdateListener() {}, stop() {}, editTracksInfo(_r: unknown, ok: () => void) { ok(); } };
    const session = {
      sessionId: 's1', getCastDevice: () => ({ friendlyName: 'Living Room TV' }), getMediaSession: () => media, endSession() {}, getVolume: () => 0.6, isMute: () => false,
      setVolume: () => Promise.resolve(), setMute: () => Promise.resolve(), addEventListener() {}, removeEventListener() {}, loadMedia: () => Promise.resolve(),
      addMessageListener(_n: string, l: (n: string, m: string) => void) { listeners.push(l); }, removeMessageListener() {}, sendMessage() { return Promise.resolve(); },
    };
    w.__emit = (m: unknown): void => { listeners.forEach((l) => { l(ns, JSON.stringify(m)); }); };
    const context = { setOptions() {}, requestSession: () => Promise.resolve(), getCurrentSession: () => session, addEventListener() {}, removeEventListener() {} };
    w.cast = { framework: { CastContext: { getInstance: () => context }, CastContextEventType: { SESSION_STATE_CHANGED: 'S' }, SessionEventType: { VOLUME_CHANGED: 'V', MEDIA_SESSION: 'M' }, SessionState: {} } };
    class Req { constructor(public activeTrackIds: number[]) {} }
    w.chrome = { cast: { AutoJoinPolicy: { ORIGIN_SCOPED: 'o' }, media: { DEFAULT_MEDIA_RECEIVER_APP_ID: 'x', EditTracksInfoRequest: Req, TrackType: {} }, ErrorCode: {} } };
    localStorage.setItem('conspect.cast.active', JSON.stringify({ sessionId: 's1', streamId: 'stream-abcdef-123456', key: 'feed:bus:program', name: 'Program' }));
  }, { ns: NS });
}

const SCENARIOS: readonly Scenario[] = [
  { name: '01-populated', mode: 'populated', url: '/cast', ready: async (p) => { await expect(p.getByRole('list', { name: /displays|الشاشات/i }).first()).toBeVisible(); await expect(p.getByRole('timer').first()).toBeVisible(); } },
  { name: '02-empty', mode: 'empty', url: '/cast', ready: async (p) => { await expect(p.getByRole('heading', { level: 2 }).first()).toBeVisible(); await p.waitForSelector('main button'); } },
  { name: '03-loading', mode: 'loading', url: '/cast', ready: async (p) => { await expect(p.getByRole('status').first()).toBeVisible(); } },
  { name: '04-error', mode: 'error', url: '/cast', ready: async (p) => { await expect(p.getByRole('alert').first()).toBeVisible({ timeout: 15000 }); } },
  { name: '05-chooser', mode: 'chooser', url: '/cast?feed=bus%3Aprogram', ready: async (p) => { await expect(p.getByRole('checkbox').first()).toBeVisible({ timeout: 15000 }); await p.waitForTimeout(900); } },
  { name: '06-chooser-selected-add-address', mode: 'chooser', url: '/cast?feed=bus%3Aprogram', ready: async (p) => { await expect(p.getByRole('checkbox').first()).toBeVisible({ timeout: 15000 }); await p.waitForTimeout(900); await p.getByRole('checkbox').nth(1).check(); await p.getByRole('checkbox').nth(2).check(); await p.locator('main button[aria-expanded]').first().click(); await p.locator('#cast-address').fill('[2001:db8::99]:8009'); } },
  { name: '07-chooser-empty', mode: 'chooser-empty', url: '/cast?feed=bus%3Aprogram', ready: async (p) => { await p.waitForTimeout(1200); await expect(p.locator('main')).toBeVisible(); } },
  { name: '08-confirm-stop-playing', mode: 'populated', url: '/cast', act: async (p) => { await p.getByRole('listitem').nth(0).locator('button').last().click(); }, ready: async (p) => { await expect(p.getByRole('dialog')).toBeVisible(); } },
  { name: '09-confirm-cancel-retries', mode: 'populated', url: '/cast', act: async (p) => { await p.getByRole('listitem').nth(1).locator('button').last().click(); }, ready: async (p) => { await expect(p.getByRole('dialog')).toBeVisible(); } },
  { name: '10-confirm-remove-stopped', mode: 'populated', url: '/cast', act: async (p) => { await p.getByRole('listitem').nth(4).locator('button').last().click(); }, ready: async (p) => { await expect(p.getByRole('dialog')).toBeVisible(); } },
  { name: '11-settings', mode: 'populated', url: '/cast', act: async (p) => { await p.getByRole('listitem').nth(0).locator('button').first().click(); }, ready: async (p) => { await expect(p.getByRole('dialog')).toBeVisible(); } },
  { name: '12-settings-details-open', mode: 'populated', url: '/cast', act: async (p) => { await p.getByRole('listitem').nth(1).locator('button').first().click(); await expect(p.getByRole('dialog').locator('details[open]')).toBeVisible(); }, ready: async (p) => { await expect(p.getByRole('dialog')).toBeVisible(); } },
  { name: '13-browser-sender', mode: 'populated', url: '/cast', act: async (p) => { await p.getByRole('button', { name: /Cast from this browser|البث من هذا المتصفح/ }).click(); await expect(p.getByTestId('transport-ladder')).toBeVisible({ timeout: 15000 }); await p.evaluate(() => { (window as unknown as { __emit: (m: unknown) => void }).__emit({ v: 1, state: 'playing', stats: { width: 1920, height: 1080, latency_s: 0.41 } }); }); }, ready: async (p) => { await expect(p.getByTestId('live-badge')).toBeVisible(); } },
];

if (process.env.CAST_DESIGN_OUT) for (const vp of VIEWPORTS) for (const theme of THEMES) for (const locale of LOCALES) {
  test(`cast design captures ${locale}/${theme}/${vp.name}`, async ({ page }) => {
    test.setTimeout(240_000);
    const combo = `${locale}/${theme}/${vp.name}`;
    const dir = `${OUT}/${locale}/${theme}/${vp.name}`;
    mkdirSync(dir, { recursive: true });
    await page.setViewportSize({ width: vp.width, height: vp.height });
    await page.addInitScript(({ th, loc }) => { localStorage.setItem('multiview.theme', th); localStorage.setItem('multiview.locale', loc); }, { th: theme, loc: locale });
    for (const sc of SCENARIOS) {
      await page.unrouteAll({ behavior: 'ignoreErrors' }).catch(() => undefined);
      await mockApi(page, sc.mode);
      if (sc.name === '13-browser-sender') await installFakeCast(page);
      await page.goto(sc.url);
      if (sc.mode !== 'loading') await page.waitForLoadState('networkidle', { timeout: 10_000 }).catch(() => undefined);
      if (sc.act) await sc.act(page);
      await sc.ready(page);
      await page.waitForTimeout(250);
      const m = await page.evaluate(() => ({ s: document.documentElement.scrollWidth, c: document.documentElement.clientWidth, dir: document.documentElement.dir, dark: document.documentElement.classList.contains('dark') }));
      if (locale === 'ar') expect(m.dir).toBe('rtl');
      expect(m.dark).toBe(theme === 'dark');
      overflow.push({ combo, state: sc.name, scrollWidth: m.s, clientWidth: m.c });
      expect.soft(m.s, `${combo} ${sc.name}: horizontal overflow`).toBeLessThanOrEqual(m.c);
      await page.screenshot({ path: `${dir}/${sc.name}.png`, fullPage: !sc.name.includes('confirm') && !sc.name.includes('settings') });
    }
    writeFileSync(`${OUT}/overflow-${locale}-${theme}-${vp.name}.json`, JSON.stringify(overflow.filter((o) => o.combo === combo), null, 2));
  });
}
