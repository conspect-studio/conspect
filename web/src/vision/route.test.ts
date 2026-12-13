import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { MultiviewApiClient } from '../api/client';
import { routeMatch } from './route';

const calls: Array<{ method: string; args: unknown[] }> = [];
const layout = { id: 'wall', name: 'Wall', body: { canvas: { width: 1920, height: 1080 }, cells: [
  { id: 'one', rect: { x: 0, y: 0, w: 960, h: 1080 }, source: { input_id: 'cam-a' } },
  { id: 'two', rect: { x: 960, y: 0, w: 960, h: 1080 }, source: { input_id: 'cam-b' } },
] } };
let etag = 'v1';
let current: any;
const client = {
  GET: vi.fn(async () => ({ data: { ...current, body: structuredClone(current.body) }, error: undefined, response: new Response(null, { headers: { ETag: etag } }) })),
  PUT: vi.fn(async (...args: unknown[]) => { calls.push({ method: 'PUT', args }); return { data: layout, error: undefined, response: new Response(null) }; }),
  POST: vi.fn(async (...args: unknown[]) => { calls.push({ method: 'POST', args }); return { data: { operation_id: 'op', kind: 'apply-layout' }, error: undefined, response: new Response(null) }; }),
} as unknown as MultiviewApiClient;

vi.mock('../api/switcher', () => ({ commandSwitcher: vi.fn(async (...args: unknown[]) => { calls.push({ method: 'switch', args }); return { kind: 'accepted', operation_id: 'op' }; }) }));
import { commandSwitcher } from '../api/switcher';

beforeEach(() => {
  calls.length = 0; etag = 'v1'; current = structuredClone(layout);
  vi.mocked(client.GET).mockClear(); vi.mocked(client.PUT).mockClear(); vi.mocked(commandSwitcher).mockClear();
});

describe('routeMatch', () => {
  it('moves source bindings to a 1-based position, preserves geometry, and writes with ETag', async () => {
    await routeMatch(client, { kind: 'layout', id: 'wall', cell: 2 }, 'cam-a', new AbortController().signal);
    expect(calls.map((x) => x.method)).toEqual(['PUT']);
    const [path, options] = calls[0]!.args as [string, any];
    expect(path).toBe('/api/v1/layouts/{id}');
    expect(options.headers['If-Match']).toBe('v1');
    expect(options.body.body.cells.map((c: any) => c.source.input_id)).toEqual(['cam-b', 'cam-a']);
    expect(options.body.body.cells.map((c: any) => c.rect)).toEqual(layout.body.cells.map((c) => c.rect));
  });

  it('selects preview/program using authorised switcher action and M/E identity', async () => {
    await expect(routeMatch(client, { kind: 'preview', id: 'me2' }, 'cam-a', new AbortController().signal)).rejects.toThrow(/me1/);
    expect(commandSwitcher).not.toHaveBeenCalled();
    await routeMatch(client, { kind: 'preview', id: 'me1' }, 'cam-a', new AbortController().signal);
    expect(commandSwitcher).toHaveBeenCalledWith('select_preview', expect.objectContaining({ me: 'me1', program: 'main', source: 'cam-a' }), expect.objectContaining({ idempotencyKey: expect.any(String), signal: expect.any(AbortSignal) }));
    await routeMatch(client, { kind: 'program', id: 'me1' }, 'cam-a', new AbortController().signal);
    expect(commandSwitcher).toHaveBeenCalledWith('select_program', expect.objectContaining({ me: 'me1', program: 'main', source: 'cam-a' }), expect.objectContaining({ signal: expect.any(AbortSignal) }));
  });

  it('refuses a missing ETag, unsafe bodies, and invalid target cells', async () => {
    vi.mocked(client.PUT).mockClear();
    etag = '';
    await expect(routeMatch(client, { kind: 'layout', id: 'wall', cell: 1 }, 'cam-z', new AbortController().signal)).rejects.toThrow(/ETag/i);
    etag = 'v1'; current.body.cells[0].rect.x = NaN;
    await expect(routeMatch(client, { kind: 'layout', id: 'wall', cell: 1 }, 'cam-z', new AbortController().signal)).rejects.toThrow();
    current = structuredClone(layout);
    await expect(routeMatch(client, { kind: 'layout', id: 'wall', cell: 0 }, 'cam-z', new AbortController().signal)).rejects.toThrow();
    expect(client.PUT).toHaveBeenCalledTimes(0);
  });

  it('accepts routed grid cells with area placement and source input_id', async () => {
    current = { ...structuredClone(layout), body: { canvas: { width: 1920, height: 1080 }, layout: { kind: 'grid' }, cells: [
      { id: 'a', area: 'a', source: { input_id: 'cam-a' } },
      { id: 'b', area: 'b', source: { input_id: 'cam-b' } },
    ] } };
    await routeMatch(client, { kind: 'layout', id: 'wall', cell: 2 }, 'cam-a', new AbortController().signal);
    const options = calls[0]!.args[1] as any;
    expect(options.body.body.cells.map((c: any) => c.source.input_id)).toEqual(['cam-b', 'cam-a']);
    expect(options.body.body.cells.map((c: any) => c.area)).toEqual(['a', 'b']);
  });

  it('does not issue a mutation if aborted during fresh read', async () => {
    const controller = new AbortController();
    vi.mocked(client.GET).mockImplementationOnce(async () => {
      controller.abort();
      return { data: current, error: undefined, response: new Response(null, { headers: { ETag: etag } }) } as any;
    });
    await expect(routeMatch(client, { kind: 'layout', id: 'wall', cell: 1 }, 'cam-z', controller.signal)).rejects.toThrow(/abort/i);
    expect(client.PUT).toHaveBeenCalledTimes(0);
  });
});
