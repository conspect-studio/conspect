import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { MultiviewApiClient } from '../api/client';
import { routeMatch } from './route';

const calls: { method: string; args: unknown[] }[] = [];
const layout = { id: 'wall', name: 'Wall', body: { canvas: { width: 1920, height: 1080 }, cells: [
  { id: 'one', rect: { x: 0, y: 0, w: 960, h: 1080 }, source: { input_id: 'cam-a' } },
  { id: 'two', rect: { x: 960, y: 0, w: 960, h: 1080 }, source: { input_id: 'cam-b' } },
] } };
let etag = 'v1';
let current: { id: string; name: string; body: unknown };
let duringRead: (() => void) | undefined;
const client = {
  GET: vi.fn(() => {
    duringRead?.();
    return Promise.resolve({ data: structuredClone(current), error: undefined, response: new Response(null, { headers: { ETag: etag } }) });
  }),
  PUT: vi.fn((...args: unknown[]) => { calls.push({ method: 'PUT', args }); return Promise.resolve({ data: layout, error: undefined, response: new Response(null) }); }),
} as unknown as MultiviewApiClient;

vi.mock('../api/switcher', () => ({ commandSwitcher: vi.fn((...args: unknown[]) => { calls.push({ method: 'switch', args }); return Promise.resolve({ kind: 'accepted', operation_id: 'op' }); }) }));
import { commandSwitcher } from '../api/switcher';

beforeEach(() => {
  duringRead = undefined; calls.length = 0; etag = 'v1'; current = structuredClone(layout);
  vi.mocked(client.GET).mockClear(); vi.mocked(client.PUT).mockClear(); vi.mocked(commandSwitcher).mockClear();
});

describe('routeMatch', () => {
  it('moves source bindings to a 1-based position, preserves geometry, and writes with ETag', async () => {
    await routeMatch(client, { kind: 'layout', id: 'wall', cell: 2 }, 'cam-a', new AbortController().signal);
    expect(calls.map((x) => x.method)).toEqual(['PUT']);
    expect(calls[0]?.args[0]).toBe('/api/v1/layouts/{id}');
    expect(calls[0]?.args[1]).toMatchObject({ headers: { 'If-Match': 'v1' }, body: { body: {
      cells: layout.body.cells.map((cell, i) => ({ ...cell, source: { input_id: i === 0 ? 'cam-b' : 'cam-a' } })),
    } } });
  });

  it('drops only the tail on insert and skips the PUT for a no-op', async () => {
    const signal = new AbortController().signal;
    await routeMatch(client, { kind: 'layout', id: 'wall', cell: 1 }, 'cam-a', signal);
    expect(client.PUT).not.toHaveBeenCalled();
    await routeMatch(client, { kind: 'layout', id: 'wall', cell: 1 }, 'new', signal);
    expect(calls[0]?.args[1]).toMatchObject({ body: { body: { cells: [
      { id: 'one', source: { input_id: 'new' } }, { id: 'two', source: { input_id: 'cam-a' } },
    ] } } });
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
    etag = 'v1'; current.body = { cells: [{ id: 'one', source: { input_id: 'a' }, rect: { x: NaN, y: 0, w: 1, h: 1 } }] };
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
    expect(calls[0]?.args[1]).toMatchObject({ body: { body: { cells: [
      { area: 'a', source: { input_id: 'cam-b' } }, { area: 'b', source: { input_id: 'cam-a' } },
    ] } } });
  });

  it('does not issue a mutation if aborted during fresh read', async () => {
    const controller = new AbortController();
    duringRead = () => { controller.abort(); };
    await expect(routeMatch(client, { kind: 'layout', id: 'wall', cell: 1 }, 'cam-z', controller.signal)).rejects.toThrow(/abort/i);
    expect(client.PUT).toHaveBeenCalledTimes(0);
  });
});
