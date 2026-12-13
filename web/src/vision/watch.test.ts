import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { watch } from './watch';
import type { Rule } from './watch';

const fakes = vi.hoisted(() => ({
  get: vi.fn(), route: vi.fn(), read: vi.fn(), close: vi.fn(),
}));
vi.mock('../api/client', () => ({ createApiClient: () => ({ GET: fakes.get }) }));
vi.mock('./route', () => ({ routeMatch: fakes.route }));
vi.mock('./ocr', () => ({ createReader: () => ({ read: fakes.read, close: fakes.close }) }));
const rule: Rule = { sources: ['a', 'b'], phrase: 'breaking news', seconds: 3, top: 70, height: 30, destination: { kind: 'preview', id: 'me1' }, live: true };
let time = 0;
let controller: AbortController;
beforeEach(() => {
  controller = new AbortController();
  time = 0;
  vi.spyOn(performance, 'now').mockImplementation(() => time);
  vi.stubGlobal('URL', { createObjectURL: () => 'blob:test', revokeObjectURL: vi.fn() });
  fakes.get.mockImplementation(() => {
    if (time > 12000) throw new Error('Simulation exceeded expected duration');
    time += 500;
    return { data: new Blob(), response: new Response(null, { headers: { 'x-multiview-frame-ns': String(time * 1e6) } }) };
  });
  fakes.read.mockReturnValue('BREAKING NEWS');
});
afterEach(() => { vi.restoreAllMocks(); vi.unstubAllGlobals(); vi.resetAllMocks(); });

it('qualifies independently, in input order, and does not retrigger while visible', async () => {
  const run = watch(rule, controller.signal, () => { if (time >= 10000) controller.abort(); });
  await run;
  expect(fakes.route).toHaveBeenCalledTimes(2);
  expect(fakes.route.mock.calls[0]?.[2]).toBe('a');
  expect(fakes.route.mock.calls[1]?.[2]).toBe('b');
  expect(fakes.close).toHaveBeenCalledOnce();
});

it('never routes an OCR result after stop, even on the qualifying sample', async () => {
  fakes.read.mockImplementation(() => {
    if (time >= 3500) controller.abort();
    return 'Breaking News';
  });
  await expect(watch(rule, controller.signal, vi.fn())).rejects.toMatchObject({ name: 'AbortError' });
  expect(fakes.route).not.toHaveBeenCalled();
  expect(fakes.close).toHaveBeenCalledOnce();
});

it('stops after the first write refusal without a replay or second input take', async () => {
  fakes.route.mockRejectedValue(new Error('conflict'));
  await expect(watch(rule, controller.signal, vi.fn())).rejects.toThrow('conflict');
  expect(fakes.route).toHaveBeenCalledOnce();
  expect(fakes.close).toHaveBeenCalledOnce();
});

it('interrupts all evidence and restarts a wedged worker at most once', async () => {
  fakes.read.mockResolvedValueOnce('Breaking News').mockRejectedValue(new Error('worker timeout'));
  await expect(watch(rule, controller.signal, vi.fn())).rejects.toThrow('worker timeout');
  expect(fakes.route).not.toHaveBeenCalled();
  expect(fakes.close).toHaveBeenCalledTimes(2);
});

it('discards repeated picture timestamps before OCR even when requests succeed', async () => {
  fakes.get.mockImplementation(() => {
    time += 500;
    return { data: new Blob(), response: new Response(null, { headers: { 'x-multiview-frame-ns': '1000' } }) };
  });
  await watch(rule, controller.signal, () => { if (time >= 6000) controller.abort(); });
  expect(fakes.read).toHaveBeenCalledTimes(2);
  expect(fakes.route).not.toHaveBeenCalled();
});
