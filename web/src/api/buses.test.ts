import { afterEach, expect, it, vi } from 'vitest';
import { getBuses, type BusEntry } from './buses';
import { createApiClient } from './client';

afterEach(() => vi.unstubAllGlobals());

it('preserves shared feed counters, omitting invalid telemetry without losing patch addresses', async () => {
  const work = { tick: 35, width: 1920, height: 1080, published: 30, fitted: 0, reused: 1, shared_cells: 29, box_blits: 0, forwarded: 29, baked: 0 } satisfies NonNullable<BusEntry['work']>;
  const buses = [work, { ...work, fitted: -1 }, null].map((sample, i) => ({
    address: { node: 'local', plane: 'video', producer: { kind: 'output', id: `out-${String(i)}` } },
    label: `out-${String(i)}`, consumers: [], selectable: false, work: sample,
  }));
  vi.stubGlobal('fetch', () => Promise.resolve(Response.json({ buses })));
  const result = await getBuses(createApiClient({ baseUrl: 'http://[::1]', token: '' }));
  expect(result.map((bus) => bus.work)).toEqual([work, undefined, undefined]);
});
