import { expect, test } from '@playwright/test';

// Exercise the actual bundled worker and OCR data; no vendor/CDN requests or live takes.
test('a sustained banner promotes a source once; observe mode never writes', async ({ page }) => {
  test.setTimeout(60000);
  const writes: unknown[] = [];
  const external: string[] = [];
  await page.route('**/*', route => {
    const url = new URL(route.request().url());
    if (url.hostname !== 'localhost') { external.push(url.hostname); return route.abort(); }
    return route.continue();
  });
  await page.route('**/api/v1/**', route => route.fulfill({ json: [] }));
  await page.route('**/api/v1/auth/status*', route => route.fulfill({ json: { auth_required: false, authenticated: true } }));
  await page.route('**/api/v1/preview/inputs', route => route.fulfill({ json: ['feed-c'] }));
  await page.route('**/api/v1/preview/capabilities', route => route.fulfill({ json: { webrtc: false, fallback: 'jpeg', scopes: { program: { whep: false }, inputs: { whep: false }, outputs: { whep: false } } } }));
  // Deliver a real worker failure on the observer's first read. The replacement
  // must complete its own handshake, then answer real reads with the same data.
  await page.addInitScript(() => {
    const send = Worker.prototype.postMessage;
    let fault = true;
    Worker.prototype.postMessage = function (message, options) {
      if (fault && message?.jpeg instanceof Blob) {
        fault = false;
        this.dispatchEvent(new MessageEvent('message', { data: null }));
        return;
      }
      Reflect.apply(send, this, [message, options]);
    };
  });
  await page.goto('/monitoring');
  const image = await page.evaluate(() => {
    const canvas = document.createElement('canvas');
    canvas.width = 960; canvas.height = 540;
    const ctx = canvas.getContext('2d')!;
    ctx.fillStyle = '#bd1526'; ctx.fillRect(0, 0, 960, 540);
    ctx.fillStyle = 'white'; ctx.font = 'bold 68px sans-serif';
    ctx.fillText('BREAKING NEWS', 90, 470);
    return canvas.toDataURL('image/jpeg').split(',')[1]!;
  });
  const cells = ['feed-a', 'feed-b', 'feed-c'].map((input_id, x) => ({ id: `cell-${x + 1}`, source: { input_id }, rect: { x, y: 0, w: 1, h: 1 } }));
  await page.route('**/api/v1/layouts/NewsOne', route => {
    if (route.request().method() === 'PUT') {
      expect(route.request().headers()['if-match']).toBe('"5"');
      writes.push(route.request().postDataJSON());
    }
    return route.fulfill({ headers: { ETag: '"5"' }, json: { id: 'NewsOne', name: 'News One', body: { cells } } });
  });
  await page.route('**/api/v1/preview/inputs/feed-c.jpg', route => route.fulfill({
    contentType: 'image/jpeg', body: Buffer.from(image, 'base64'), headers: route.request().headers()['x-multiview-observe'] ? { 'x-multiview-frame-ns': String(Date.now() * 1e6) } : {},
  }));
  await page.getByText('Visual routing', { exact: true }).click();
  await page.getByRole('checkbox', { name: 'feed-c' }).check();
  await page.getByRole('button', { name: 'Observe only' }).click();
  await expect(page.getByText(/Last qualifying source/)).toBeVisible({ timeout: 20000 });
  expect(writes).toHaveLength(0);
  await page.getByRole('button', { name: 'Stop rule' }).click();
  page.once('dialog', dialog => dialog.accept());
  const armedAt = Date.now();
  await page.getByRole('button', { name: 'Arm automatic routing' }).click();
  await expect.poll(() => writes.length, { timeout: 20000 }).toBe(1);
  expect(Date.now() - armedAt).toBeGreaterThanOrEqual(3000);
  expect(writes[0]).toMatchObject({ body: { cells: ['feed-c', 'feed-a', 'feed-b'].map((input_id, x) => ({ id: `cell-${x + 1}`, source: { input_id }, rect: { x } })) } });
  await page.getByRole('button', { name: 'Stop rule' }).click();
  expect(external).toEqual([]);
});
