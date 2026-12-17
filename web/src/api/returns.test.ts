import { afterEach, expect, it, vi } from 'vitest';
import { createApiClient } from './client';
import { planReturn, applyReturn, getReturn, cancelReturn } from './buses';

afterEach(() => vi.unstubAllGlobals());
const patch = { upstream: 'a', destination: 'b', layout: 'News', source: 'bars', cell: 'right', delay: 2, duration: 100 };
const sample = { width: 640, height: 360, submitted: 5, tick: 10 };
const plan = { change_class: 1, submission_enabled: true, sample, review: 'a'.repeat(64), history_bytes: 1382400, end_tick: 110 };
const status = { operation_id: '0f8fad5b-d9cb-469f-a165-70867728950e', finished: false, applied_tick: null };
const client = () => createApiClient({ baseUrl: 'http://[::1]', token: '' });

it('sends the reviewed selection and retry key, follows only the accepted operation', async () => {
  const seen: Request[] = [];
  vi.stubGlobal('fetch', (req: Request) => {
    seen.push(req);
    if (req.url.endsWith('/plan')) return Promise.resolve(Response.json(plan));
    return Promise.resolve(Response.json({ ...status, finished: req.method === 'DELETE' }, { status: req.method === 'POST' ? 202 : 200 }));
  });
  const api = client();
  const reviewed = await planReturn(api, patch);
  const accepted = await applyReturn(api, patch, reviewed, 'retry');
  expect(await getReturn(api, accepted.operation_id)).toEqual(status);
  expect((await cancelReturn(api, accepted.operation_id)).finished).toBe(true);
  expect(seen.map(r => r.method)).toEqual(['POST', 'POST', 'GET', 'DELETE']);
  expect(seen[1]?.headers.get('If-Match')).toBe(`"${plan.review}"`);
  expect(seen[1]?.headers.get('Idempotency-Key')).toBe('retry');
  expect(await seen[1]?.json()).toEqual(patch);
  expect(seen[3]?.url).toBe(`http://[::1]/api/v1/buses/returns/${status.operation_id}`);
});

it('rejects malformed, disabled or mismatched evidence before acting', async () => {
  const fetcher = vi.fn(() => Promise.resolve(Response.json({ ...plan, end_tick: 109 })));
  vi.stubGlobal('fetch', fetcher);
  const api = client();
  await expect(planReturn(api, patch)).rejects.toThrow();
  await expect(applyReturn(api, patch, { ...plan, submission_enabled: false }, 'retry')).rejects.toThrow();
  await expect(applyReturn(api, patch, { ...plan, review: '*' }, 'retry')).rejects.toThrow();
  expect(fetcher).toHaveBeenCalledTimes(1);
  fetcher.mockImplementation(() => Promise.resolve(Response.json(status)));
  await expect(getReturn(api, '00000000-0000-4000-8000-000000000001')).rejects.toThrow();
  await expect(cancelReturn(api, status.operation_id)).rejects.toThrow();
});
