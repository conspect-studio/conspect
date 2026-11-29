import { test, expect } from '@playwright/test';

// Panel capture: one screenshot per primary operator surface, for the UX panel
// to score. Only the API is mocked (empty lists, auth off). Each test asserts
// the page shell renders, so a surface that fails to load fails here.
const surfaces = [
  '/', '/dashboard', '/layouts', '/sources', '/outputs', '/iptv', '/overlays', '/audio',
  '/devices', '/cast', '/routing', '/switcher', '/monitoring', '/tally', '/salvos',
  '/media-players', '/graphics', '/probes', '/alarms', '/system', '/logs', '/audit',
  '/help', '/settings',
];

for (const path of surfaces) {
  test(`surface ${path} renders`, async ({ page }) => {
    await page.setViewportSize({ width: 1600, height: 900 });
    await page.route('**/api/v1/**', (route) => route.fulfill({ json: [] }));
    await page.route('**/api/v1/auth/status*', (route) => route.fulfill({ json: { auth_required: false, authenticated: true } }));
    // Audio's page waits on this document; an empty list fails its type guard,
    // so serve the real "not configured" state an empty install returns.
    // IPTV's page waits on this document; serve the real not-configured state
    // (no config, entries or feeds, and no playlist path) an empty install returns.
    await page.route('**/api/v1/iptv', (route) => route.fulfill({ json: { config: {}, entries: [], feeds: [], playlist_path: '', guide_path: '' } }));
    // Routing's readback validates the live patch; serve the real empty patch
    // (no mixer inputs, no outputs) an install with nothing routed returns.
    await page.route('**/api/v1/patch', (route) => route.fulfill({ json: { mixer: [], outputs: [] } }));
    // Cast reads its config through a typed guard; serve the server's fixed
    // namespace and receiver path (crates/multiview-control cast_streams.rs) with no outputs.
    await page.route('**/api/v1/cast/config', (route) => route.fulfill({ json: { namespace: 'urn:x-cast:studio.conspect.cast', receiver_path: '/cast/receiver/', outputs: [] } }));
    // Graphics lists its channels as a plain array; an install with none returns [].
    await page.route('**/api/v1/graphics/channels', (route) => route.fulfill({ json: [] }));
    await page.route('**/api/v1/audio-routing', (route) => route.fulfill({ json: { configured: false, routing: null, selectable_tracks: [] } }));
    await page.routeWebSocket('**/api/v1/ws*', (ws) => { ws.onMessage(() => { /* keep the mock engine open */ }); });
    await page.goto(path);
    await page.goto(path);
    await expect(page.locator('main, [role="main"], #root > *').first()).toBeVisible({ timeout: 15000 });
    // A page that never leaves its loading state is not scoreable. Fail here,
    // so a stalled surface is caught by the test, not by eye.
    await page.waitForTimeout(1500);
    // Fail on a loading state or a could-not-load message: both mean the page
    // did not render its data, which the panel must not score.
    const stalled = await page.getByText(/^Loading\b|^Could not load\b|unexpected .* document/).count();
    expect(stalled, `${path} did not render its data`).toBe(0);
    if (process.env.SURFACE_SCREENSHOTS) {
      const name = path === '/' ? 'desk' : path.replace(/^\//, '').replace(/\//g, '-');
      await page.screenshot({ path: `${process.env.SURFACE_SCREENSHOTS}/${name}.png`, fullPage: true });
    }
  });
}
