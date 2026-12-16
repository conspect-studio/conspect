import { afterEach, expect, it, vi } from 'vitest';
import { getBuses, type BusEntry } from './buses';
import { createApiClient } from './client';

afterEach(() => vi.unstubAllGlobals());

it('only accepts valid submission evidence on formatted output video', async () => {
  const sample = { tick: 0, width: 1080, height: 1920, submitted: 1 };
  const buses = [sample, { ...sample, submitted: 0 }, { ...sample, width: -1 }, sample].map((formatted, i) => ({
    address: { node: 'local', plane: 'video', producer: { kind: 'output', id: `out-${String(i)}` }, tap: { stage: i === 3 ? 'encoded' : 'formatted' } },
    label: `out-${String(i)}`, consumers: [], selectable: false, formatted,
  }));
  vi.stubGlobal('fetch', () => Promise.resolve(Response.json({ buses })));
  const result = await getBuses(createApiClient({ baseUrl: 'http://[::1]', token: '' }));
  expect(result.map((bus) => bus.formatted)).toEqual([sample, undefined, undefined, undefined]);
});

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
