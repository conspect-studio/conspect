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
    await page.routeWebSocket('**/api/v1/ws*', (ws) => { ws.onMessage(() => { /* keep the mock engine open */ }); });
    await page.goto(path);
    await expect(page.locator('main, [role="main"], #root > *').first()).toBeVisible({ timeout: 15000 });
    if (process.env.SURFACE_SCREENSHOTS) {
      const name = path === '/' ? 'desk' : path.replace(/^\//, '').replace(/\//g, '-');
      await page.screenshot({ path: `${process.env.SURFACE_SCREENSHOTS}/${name}.png`, fullPage: true });
    }
  });
}
