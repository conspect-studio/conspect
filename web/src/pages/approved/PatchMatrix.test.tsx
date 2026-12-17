// PatchMatrix (ADR-0110 §8/§12.9, #308): readback-driven glyph/state per cell,
// multi-select arming a set, Plan (SetPlan) → Take all → patch.take outcome,
// take-lock confirm, read-only, stale/disconnected, salvo store/recall, and
// the data-driven Subtitle tab empty state.
import { afterEach, describe, expect, it, vi } from 'vitest';
import { act, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { http, HttpResponse } from 'msw';
import { focusManager } from '@tanstack/react-query';
import { createStrictServer } from '../../test/strictServer';
import type { Envelope } from '../../realtime/envelope';

type Listener = (envelope: Envelope) => void;
let listeners = new Set<Listener>();
let statusListeners = new Set<(status: string) => void>();
vi.mock('../../realtime/shared', () => ({
  subscribeRealtime: (
    _topic: string,
    listener: Listener,
    onStatus?: (status: string) => void,
  ): (() => void) => {
    listeners.add(listener);
    if (onStatus !== undefined) {
      statusListeners.add(onStatus);
      onStatus('open');
    }
    return () => {
      listeners.delete(listener);
      if (onStatus !== undefined) statusListeners.delete(onStatus);
    };
  },
}));

import { i18n } from '@lingui/core';
import { t } from '@lingui/core/macro';
import type { Messages } from '@lingui/core';
import { messages as enMessages } from '../../locales/en/messages';
import { renderWithProviders } from '../../test/render';
import { PatchMatrix } from './PatchMatrix';

function emitStatus(status: string): void {
  act(() => {
    for (const listener of statusListeners) listener(status);
  });
}
function emitEnvelope(envelope: Envelope): void {
  act(() => {
    for (const listener of listeners) listener(envelope);
  });
}

const patchBody = {
  mixer: [],
  outputs: [
    {
      output: 'hls-1',
      format: { width: 1920, height: 1080 },
      video: [{ slot: 0, live: true, source: { layout: 'news-one' }, path: 'P1', pending: null, degraded: false }],
      audio: [{ slot: 0, source: 'follow' }],
    },
    {
      output: 'srt-1',
      format: { width: 1920, height: 1080 },
      video: [{ slot: 0, live: true, source: { source: 'cnn-usa' }, path: 'P2', pending: null, degraded: false }],
      audio: [{ slot: 0, source: 'follow' }],
    },
  ],
};

/**
 * The default readback carries engine-tick evidence (an advancing mixer tick
 * with an empty input bank, so no extra columns): §8 `live` needs a tick
 * advancing, and a readback with none is `no-tick`/unknown (E3-06).
 */
let engineTick = 0;
function liveBody<T extends { mixer: unknown[] }>(body: T): T {
  engineTick += 30;
  return { ...body, mixer: [{ me: 'me1', inputs: [], inputs_version: 1, tick: engineTick }] };
}

/** The stored salvos both `GET /salvos` and `GET /salvos/:id` serve (ETag = `"v<version>"`). */
let salvoDocs: { doc: Record<string, unknown>; version: number }[] = [];
function setSalvos(docs: Record<string, unknown>[]): void {
  salvoDocs = docs.map((doc) => ({ doc, version: 1 }));
}
setSalvos([{ id: 'abc-salvo', display_name: 'ABC switch' }]);

function isEmptyPlan(body: unknown): boolean {
  return typeof body === 'object' && body !== null && 'crosspoints' in body
    && Array.isArray(body.crosspoints) && body.crosspoints.length === 0;
}

let takeRequests: unknown[] = [];
let planRequests: unknown[] = [];
let salvoPut: unknown = null;
let planResponse: Record<string, unknown> = { can_take: true, class: 'class2', crosspoints: [] };

let availableBuses: readonly unknown[] = [];
const server = createStrictServer(
  http.get('*/api/v1/patch', () => HttpResponse.json(liveBody(patchBody))),
  http.get('*/api/v1/buses', () => HttpResponse.json({ buses: availableBuses })),
  http.get('*/api/v1/sources', () =>
    HttpResponse.json([
      { id: 'cnn-usa', name: 'CNN USA', body: { kind: 'srt', url: 'srt://[::1]:1' } },
      { id: 'abc-news', name: 'ABC News', body: { kind: 'srt', url: 'srt://[::1]:2' } },
    ]),
  ),
  http.get('*/api/v1/layouts', () =>
    HttpResponse.json([{ id: 'news-one', name: 'NewsOne', body: { canvas: { width: 1920, height: 1080 }, cells: [] } }]),
  ),
  http.get('*/api/v1/media/players', () => HttpResponse.json([])),
  http.get('*/api/v1/salvos', () => HttpResponse.json(salvoDocs.map((s) => s.doc))),
  http.get('*/api/v1/salvos/:id', ({ params }) => {
    const found = salvoDocs.find((s) => s.doc.id === params.id);
    if (found === undefined) return HttpResponse.json({ title: 'not found', status: 404 }, { status: 404 });
    return HttpResponse.json(found.doc, { headers: { ETag: `"v${String(found.version)}"` } });
  }),
  http.post('*/api/v1/patch/plan', async ({ request }) => {
    const body: unknown = await request.json();
    // The server's role → count order: an empty list is the page's Write
    // probe and answers 422 (count) for a Write principal, planning nothing.
    if (isEmptyPlan(body)) return HttpResponse.json({ title: 'validation', status: 422 }, { status: 422 });
    planRequests.push(body);
    return HttpResponse.json(planResponse, JSON.stringify(body).includes('"cell":') ? { headers: { 'X-Cell-Plan': 'a'.repeat(64) } } : {});
  }),
  http.post('*/api/v1/patch/take', async ({ request }) => {
    takeRequests.push(await request.json());
    return HttpResponse.json({ operation_id: 'set-op-1', status: 'accepted' }, { status: 202 });
  }),
  http.post('*/api/v1/salvos/:id/plan', () => HttpResponse.json({ can_take: true, class: 'class2', crosspoints: [] })),
  http.post('*/api/v1/salvos/:id/take', () => HttpResponse.json({ operation_id: 'salvo-op-1', status: 'accepted' }, { status: 202 })),
  http.put('*/api/v1/salvos/:id', async ({ request }) => {
    const body: unknown = await request.json();
    salvoPut = body;
    return HttpResponse.json(body as Record<string, unknown>, { status: 201 });
  }),
);

afterEach(() => {
  server.resetHandlers();
  listeners = new Set();
  statusListeners = new Set();
  takeRequests = [];
  planRequests = [];
  salvoPut = null;
  availableBuses = [];
  planResponse = { can_take: true, class: 'class2', crosspoints: [] };
  setSalvos([{ id: 'abc-salvo', display_name: 'ABC switch' }]);
});

function renderMatrix() {
  return renderWithProviders(<PatchMatrix />);
}

describe('PatchMatrix readback', () => {
  it('shows submitted dimensions at the formatted tap and links to encoded video', async () => {
    const output = { node: 'local', plane: 'video', producer: { kind: 'output', id: 'wall-out' } };
    const formatted = { ...output, tap: { stage: 'formatted' } };
    const encoded = { ...output, tap: { stage: 'encoded' } };
    availableBuses = [
      { address: output, label: 'Wall selection', consumers: [formatted], selectable: false },
      { address: formatted, label: 'Wall encoder input', consumers: [encoded], selectable: false,
        formatted: { tick: 42, width: 720, height: 1280, submitted: 32 } },
      { address: encoded, label: 'Wall packets', consumers: [], selectable: false },
    ];
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByText('Inspect bus connections'));
    await user.click(await screen.findByRole('button', { name: /Wall encoder input/ }));
    expect(screen.getByText('720 × 1280')).toBeInTheDocument();
    expect(screen.getByText('Last submitted tick').nextElementSibling).toHaveTextContent('42');
    expect(screen.getByText('Frames submitted').nextElementSibling).toHaveTextContent('32');
    expect(screen.getByRole('button', { name: /Wall selection/ })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: /Wall packets/ }));
    expect(screen.queryByText('Frames submitted')).toBeNull();
  });

  it('traces output selection to actual encoded offers separately from feed work', async () => {
    const output = { node: 'local', plane: 'video', producer: { kind: 'output', id: 'wall-out' } };
    const tap = { ...output, tap: { stage: 'encoded' } };
    availableBuses = [
      { address: output, label: 'Wall selection', consumers: [tap], selectable: false },
      { address: tap, label: 'Wall bitstream', consumers: [], selectable: false,
        encoded: { windows: 17, packets: 18, bytes: 9087, keyframes: 2 } },
    ];
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByText('Inspect bus connections'));
    await user.click(await screen.findByRole('button', { name: /Wall selection/ }));
    expect(screen.queryByText('Video packets')).toBeNull();
    await user.click(screen.getByRole('button', { name: /Wall bitstream/ }));
    expect(screen.getByText('Video packets').nextElementSibling).toHaveTextContent('18');
    expect(screen.getByText('Payload bytes').nextElementSibling).toHaveTextContent('9087');
    expect(screen.getByText('Keyframes').nextElementSibling).toHaveTextContent('2');
    expect(screen.getByText('Video windows').nextElementSibling).toHaveTextContent('17');
    expect(screen.queryByText('Shared feed work')).toBeNull();
    emitStatus('closed');
    await waitFor(() => { expect(screen.queryByText('Video packets')).toBeNull(); });
  });

  it('traces a discovered track through a cell and layout to shared output work without arming a take', async () => {
    const address = (producer: object) => ({ node: 'local', producer, plane: 'video' });
    const input = address({ kind: 'source', id: 'camera-7' });
    const cell = address({ kind: 'cell', layout: 'studio', cell: 'hero' });
    const layout = address({ kind: 'layout', id: 'studio' });
    const output = address({ kind: 'output', id: 'wall-out' });
    availableBuses = [
      { address: input, label: 'Camera seven', consumers: [cell], selectable: true },
      { address: cell, label: 'Hero tile', consumers: [layout], selectable: false },
      { address: layout, label: 'Studio mosaic', consumers: [output], selectable: false },
      { address: output, label: 'Wall screen', consumers: [], selectable: false,
        work: { tick: 412, width: 1920, height: 1080, published: 400, fitted: 0, shared_cells: 390, box_blits: 10, reused: 0, forwarded: 390, baked: 0 } },
    ];
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByText('Inspect bus connections'));
    await user.type(screen.getByLabelText('Find a bus or track'), 'camera-7');
    await user.click(screen.getByRole('button', { name: /Camera seven/ }));
    expect(screen.getByText('Downstream buses (3)')).toBeInTheDocument();
    expect(screen.getByRole('region', { name: 'Direct destinations' })).toHaveTextContent('Hero tile');
    expect(screen.getByRole('region', { name: 'Direct destinations' })).not.toHaveTextContent('Wall screen');
    expect(screen.getByRole('region', { name: 'Further downstream' })).toHaveTextContent('Studio mosaic');
    expect(screen.getByRole('region', { name: 'Further downstream' })).toHaveTextContent('Wall screen');
    await user.click(screen.getByRole('button', { name: /Wall screen/ }));
    expect(screen.getByRole('region', { name: 'Direct inputs' })).toHaveTextContent('Studio mosaic');
    expect(screen.getByText('Shared feed work')).toBeInTheDocument();
    expect(screen.getByText('1920 × 1080')).toBeInTheDocument();
    expect(screen.getByText('Shared cells').nextElementSibling).toHaveTextContent('390');
    expect(screen.getByText('Box blits').nextElementSibling).toHaveTextContent('10');
    expect(screen.getByRole('button', { name: /Studio mosaic/ })).toBeInTheDocument();
    expect(planRequests).toHaveLength(0);
    expect(takeRequests).toHaveLength(0);
    emitStatus('closed');
    await waitFor(() => { expect(screen.queryByText('Shared feed work')).not.toBeInTheDocument(); });
  });
  it('distinguishes actual history copies from missing delayed cell reads', async () => {
    availableBuses = [{ address: { node: 'local', plane: 'video', producer: { kind: 'output', id: 'wall' } }, label: 'Echo output', consumers: [], selectable: false,
      work: { tick: 412, width: 16, height: 8, published: 400, fitted: 0, shared_cells: 0, box_blits: 0, reused: 0, forwarded: 0, baked: 0,
        history: { reserved_bytes: 384, copied_bytes: 1920, missing_reads: 3, exhausted: 0, incompatible: 0, reused: 6 } } }];
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByText('Inspect bus connections'));
    await user.click(await screen.findByRole('button', { name: /Echo output/ }));
    expect(screen.getByText('Bytes copied').nextElementSibling).toHaveTextContent('1920');
    expect(screen.getByText('Copies avoided').nextElementSibling).toHaveTextContent('6');
    expect(screen.getByText('Missing cell reads').nextElementSibling).toHaveTextContent('3');
  });
  it('counts each visible bus once through fan-out and delayed feedback, ignoring undiscovered addresses', async () => {
    const address = (id: string) => ({ node: 'local', plane: 'audio', track: 'eng', producer: { kind: 'output', id } });
    const delay = { ...address('history'), producer: { kind: 'delay', id: 'history', ticks: 2 } };
    availableBuses = [
      { address: address('root'), label: 'Root mix', consumers: [address('a'), address('b'), address('hidden')], selectable: false },
      { address: address('a'), label: 'Mix A', consumers: [delay], selectable: false },
      { address: address('b'), label: 'Mix B', consumers: [delay], selectable: false },
      { address: delay, label: 'History', consumers: [address('root')], selectable: false },
    ];
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByText('Inspect bus connections'));
    await user.type(screen.getByLabelText('Find a bus or track'), 'eng audio root');
    await user.click(screen.getByRole('button', { name: /Root mix/ }));
    expect(screen.getByText('Downstream buses (3)')).toBeInTheDocument();
    expect(screen.queryByText(/hidden/)).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Back to bus search' }));
    expect(screen.getByLabelText('Find a bus or track')).toHaveValue('eng audio root');
  });
  it('routes a discovered source bus to that source, never the Program rail', async () => {
    availableBuses = [{ address: { node: 'local', producer: { kind: 'source', id: 'abc-news' }, plane: 'video', tap: { stage: 'auto' } }, label: 'Studio Bus Alpha', consumers: [], selectable: true }];
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    const row = (await screen.findByText('Studio Bus Alpha')).closest('tr');
    const target = row?.querySelector('button[data-testid$="-output:hls-1:0"]');
    if (!target) throw new Error('Missing bus destination');
    await user.click(target);
    await user.click(screen.getByRole('button', { name: 'Review selected routes' }));
    await waitFor(() => { expect(planRequests).toHaveLength(1); });
    expect(planRequests[0]).toEqual({ crosspoints: [{ plane: 'video', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news' } }], on_air: 'protect' });
  });
  it('shows selectable fabric buses and filters bus rows by search', async () => {
    availableBuses = [{ address: { node: 'local', producer: { kind: 'source', id: 'cnn-usa' }, plane: 'video', tap: { stage: 'auto' } }, label: 'Studio Bus Alpha', consumers: [], selectable: true }];
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    expect(await screen.findByText('Studio Bus Alpha')).toBeInTheDocument();
    const input = screen.getByLabelText('Search buses');
    await user.type(input, 'preview');
    await waitFor(() => { expect(screen.queryByText('Studio Bus Alpha')).not.toBeInTheDocument(); });
    expect(screen.getAllByText('CNN USA').length).toBeGreaterThan(0);
  });
  it('keeps the routed source separate from the proposed take in each destination head', async () => {
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    const change = await screen.findByTestId('cell-video-source:abc-news-output:srt-1:0');
    const head = screen.getByRole('columnheader', { name: /srt-1/ });
    await waitFor(() => { expect(head).toHaveTextContent(/Now\s*CNN USA/); });
    await user.click(change);
    expect(head).toHaveTextContent(/Now\s*CNN USA.*Next\s*ABC News/);
    expect(takeRequests).toHaveLength(0);
    emitStatus('closed');
    await waitFor(() => { expect(head).not.toHaveTextContent('CNN USA'); });
    expect(head).toHaveTextContent('Cannot verify');
  });

  it('renders the on-air glyph and passthrough-path suffix for the current source', async () => {
    renderMatrix();
    emitStatus('open');
    const cell = await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await waitFor(() => { expect(cell).toHaveTextContent('●⇢'); });
    expect(cell).toHaveTextContent('CNN USA');
  });

  it('renders the available glyph for a row not currently patched', async () => {
    renderMatrix();
    emitStatus('open');
    const cell = await screen.findByTestId('cell-video-source:abc-news-output:srt-1:0');
    await waitFor(() => { expect(cell).toHaveTextContent('○'); });
    expect(cell).toHaveTextContent('Not routed');
  });

  it('exposes the cell state in the accessible name', async () => {
    renderMatrix();
    emitStatus('open');
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    expect(screen.getByRole('button', { name: /CNN USA to srt-1: on air/ })).toBeInTheDocument();
  });

  it('shows the Subtitle tab empty-state when no output reports subtitle slots (patch-f note)', async () => {
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await user.click(screen.getByRole('tab', { name: 'Subtitle' }));
    expect(screen.getByTestId('matrix-subtitle-empty')).toBeInTheDocument();
  });
});

describe('PatchMatrix multi-select set arming', () => {
  it('arms a multi-destination selection and plans a SetPlan body with every member', async () => {
    planResponse = { can_take: true, class: 'class2', crosspoints: [], set: { new_encoders: 1, fits: true } };
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0'));
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:srt-1:0'));
    expect(screen.getByTestId('matrix-arming')).toHaveTextContent('2 selected');
    await user.click(screen.getByRole('button', { name: 'Review selected routes' }));
    await waitFor(() => { expect(planRequests).toHaveLength(1); });
    expect(planRequests[0]).toEqual({
      crosspoints: [
        { plane: 'video', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news' } },
        { plane: 'video', destination: { output: 'srt-1', slot: 0 }, source: { source: 'abc-news' } },
      ],
      on_air: 'protect',
    });
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toHaveTextContent('+1 encoder'); });
    await user.click(screen.getByRole('button', { name: 'Take all' }));
    await waitFor(() => { expect(takeRequests).toHaveLength(1); });
    expect(takeRequests[0]).toEqual(planRequests[0]);
  });

  it('shows the applied outcome once the matching patch.take event arrives', async () => {
    planResponse = { can_take: true, class: 'class2', crosspoints: [], set: { new_encoders: 0, fits: true } };
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0'));
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:srt-1:0'));
    await user.click(screen.getByRole('button', { name: 'Review selected routes' }));
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toBeInTheDocument(); });
    await user.click(screen.getByRole('button', { name: 'Take all' }));
    await waitFor(() => { expect(takeRequests).toHaveLength(1); });
    emitEnvelope({
      v: 1, seq: 1, ts: 1, topic: 'outputs', t: 'patch.take',
      data: { operation_id: 'set-op-1', outcome: 'applied', tick: 42, destination: { output: 'hls-1' } },
    });
    await waitFor(() => { expect(screen.getByText(/Patch take applied/)).toBeInTheDocument(); });
  });

  it('shows a refused outcome with its typed kind', async () => {
    planResponse = { can_take: true, class: 'class2', crosspoints: [], set: { new_encoders: 0, fits: true } };
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0'));
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:srt-1:0'));
    await user.click(screen.getByRole('button', { name: 'Review selected routes' }));
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toBeInTheDocument(); });
    await user.click(screen.getByRole('button', { name: 'Take all' }));
    await waitFor(() => { expect(takeRequests).toHaveLength(1); });
    emitEnvelope({
      v: 1, seq: 1, ts: 1, topic: 'outputs', t: 'patch.take',
      data: { operation_id: 'set-op-1', outcome: 'refused', refusal: 'capacity', tick: 42, destination: { output: 'hls-1' } },
    });
    await waitFor(() => { expect(screen.getByText(/Patch take failed/)).toBeInTheDocument(); });
    expect(screen.getByText(/Refused by the engine/)).toBeInTheDocument();
  });

  it('single-destination selection disables Take all in favour of a single take', async () => {
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0'));
    expect(screen.getByRole('button', { name: 'Review selected routes' })).toBeEnabled();
    expect(screen.queryByRole('button', { name: 'Take all' })).toBeNull();
    expect(screen.getByRole('button', { name: 'Take this crosspoint' })).toBeInTheDocument();
  });
});

describe('PatchMatrix take lock', () => {
  it('requires confirmation before a take that changes a Program-tallied output', async () => {
    const programPatch = {
      mixer: [],
      outputs: [
        {
          output: 'hls-1',
          format: null,
          video: [{ slot: 0, live: true, source: { bus: 'program' }, path: 'P1', pending: null, degraded: false }],
          audio: [{ slot: 0, source: 'follow' }],
        },
        { ...patchBody.outputs[1] },
      ],
    };
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json(programPatch)));
    planResponse = { can_take: true, class: 'class2', crosspoints: [], set: { new_encoders: 0, fits: true } };
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0'));
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:srt-1:0'));
    await user.click(screen.getByRole('button', { name: 'Review selected routes' }));
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toBeInTheDocument(); });
    await user.click(screen.getByRole('button', { name: 'Take all' }));
    expect(await screen.findByText('Confirm a program-affecting take?')).toBeInTheDocument();
    expect(takeRequests).toHaveLength(0);
    await user.click(screen.getByRole('button', { name: 'Confirm take' }));
    await waitFor(() => { expect(takeRequests).toHaveLength(1); });
  });
});

describe('PatchMatrix page states', () => {
  it('is disconnected while the realtime status is reconnecting/closed', async () => {
    renderMatrix();
    emitStatus('reconnecting');
    await waitFor(() => { expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('Disconnected'); });
  });

  it('is read-only on a 403 readback', async () => {
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json({ title: 'forbidden', status: 403 }, { status: 403 })));
    renderMatrix();
    emitStatus('open');
    await waitFor(() => { expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('Read-only'); });
  });
});

describe('PatchMatrix salvo store/recall', () => {
  it('stores the armed selection as a salvo with on_air protect by default', async () => {
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0'));
    await user.click(screen.getByRole('button', { name: 'Store as salvo…' }));
    await user.type(screen.getByLabelText('Salvo id'), 'morning-abc');
    await user.click(screen.getByRole('button', { name: 'Store salvo' }));
    await waitFor(() => { expect(salvoPut).toMatchObject({
      id: 'morning-abc',
      on_air: 'protect',
      patch: [{ plane: 'video', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news' } }],
    }); });
  });

  it('plans then takes a recalled salvo', async () => {
    const user = userEvent.setup();
    renderMatrix();
    emitStatus('open');
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await user.click(screen.getByRole('combobox', { name: 'Salvo' }));
    await user.click(await screen.findByRole('option', { name: 'ABC switch' }));
    await user.click(screen.getByRole('button', { name: 'Classify salvo' }));
    await waitFor(() => { expect(screen.getByTestId('matrix-recall-plan-line')).toHaveTextContent('Can take.'); });
    await user.click(screen.getByRole('button', { name: 'Take salvo' }));
    await waitFor(() => {
      expect(screen.getByTestId('matrix-plan-panel')).toBeInTheDocument();
    });
  });
});

// ---- Review findings E3-01 … E3-11 ------------------------------------------

const mixerPatch = (tick = 7) => ({
  mixer: [{
    me: 'me1', inputs_version: 1, tick,
    inputs: [
      { number: 1, label: 'in1', video: { source: 'cnn-usa' }, on_program: true, on_preview: false },
      { number: 2, label: 'in2', video: { source: 'abc-news' }, on_program: false, on_preview: true },
    ],
  }],
  outputs: patchBody.outputs,
});

async function armAndClassify(user: ReturnType<typeof userEvent.setup>, ...testIds: string[]): Promise<void> {
  for (const id of testIds) await user.click(await screen.findByTestId(id));
  await user.click(screen.getByRole('button', { name: 'Review selected routes' }));
}

describe('E3-01 salvo recall goes through the Program confirm gate', () => {
  it('a recalled salvo touching a Program output opens the confirm and takes only after it', async () => {
    const programPatch = {
      mixer: [],
      outputs: [
        { ...patchBody.outputs[0]!, video: [{ slot: 0, live: true, source: { bus: 'program' }, path: 'P1', pending: null, degraded: false }] },
        patchBody.outputs[1]!,
      ],
    };
    let salvoTakes = 0;
    setSalvos([{
      id: 'abc-salvo', display_name: 'ABC switch', on_air: 'protect',
      patch: [{ plane: 'video', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news' } }],
    }]);
    server.use(
      http.get('*/api/v1/patch', () => HttpResponse.json(programPatch)),
      http.post('*/api/v1/salvos/:id/take', () => {
        salvoTakes += 1;
        return HttpResponse.json({ operation_id: 'salvo-op-1', status: 'accepted' }, { status: 202 });
      }),
    );
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await user.click(screen.getByRole('combobox', { name: 'Salvo' }));
    await user.click(await screen.findByRole('option', { name: 'ABC switch' }));
    await user.click(screen.getByRole('button', { name: 'Classify salvo' }));
    await waitFor(() => { expect(screen.getByTestId('matrix-recall-plan-line')).toHaveTextContent('needs confirmation'); });
    await user.click(screen.getByRole('button', { name: 'Take salvo' }));
    expect(await screen.findByText('Confirm a program-affecting take?')).toBeInTheDocument();
    expect(salvoTakes).toBe(0);
    await user.click(screen.getByRole('button', { name: 'Confirm take' }));
    await waitFor(() => { expect(salvoTakes).toBe(1); });
  });

  it('Take salvo stays disabled until the salvo is classified', async () => {
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await user.click(screen.getByRole('combobox', { name: 'Salvo' }));
    await user.click(await screen.findByRole('option', { name: 'ABC switch' }));
    expect(screen.getByRole('button', { name: 'Take salvo' })).toBeDisabled();
    expect(screen.getByText('Classify the salvo first')).toBeInTheDocument();
  });

  it('a protect salvo whose plan hits the on-air guard is disabled with that reason, not confirmed', async () => {
    server.use(http.post('*/api/v1/salvos/:id/plan', () => HttpResponse.json({
      can_take: false, class: 'class1',
      crosspoints: [{ destination: { mixer: 'me1', input: 1 }, path: 'mixer-input', on_air: true, refusal: { type: 'on-air-protected', detail: 'input 1 is on Program' } }],
    })));
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await user.click(screen.getByRole('combobox', { name: 'Salvo' }));
    await user.click(await screen.findByRole('option', { name: 'ABC switch' }));
    await user.click(screen.getByRole('button', { name: 'Classify salvo' }));
    await waitFor(() => { expect(screen.getByRole('button', { name: 'Take salvo' })).toBeDisabled(); });
    // The protect reason is shown only once the plan has returned; wait for it
    // rather than assert it in the same turn that Take first disables.
    await waitFor(() => { expect(screen.getByText(/stored on-air: protect/)).toBeInTheDocument(); });
  });
});

describe('E3-02 on-air plan vs confirmed take bodies', () => {
  it('a locked PGM-input plan shows needs-confirmation (Take enabled) and the confirmed take sends allow', async () => {
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json(mixerPatch())));
    planResponse = {
      can_take: false, class: 'class1',
      crosspoints: [{ destination: { mixer: 'me1', input: 1 }, path: 'mixer-input', on_air: true, refusal: { type: 'on-air-protected', detail: 'input 1 is on Program' } }],
    };
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-mixer:me1:1');
    await waitFor(() => { expect(planRequests).toHaveLength(1); });
    expect(planRequests[0]).toEqual({
      crosspoints: [{ plane: 'video', destination: { mixer: 'me1', input: 1 }, source: { source: 'abc-news' } }],
      on_air: 'protect',
    });
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toHaveTextContent('needs confirmation'); });
    const take = screen.getByRole('button', { name: 'Take this crosspoint' });
    expect(take).toBeEnabled();
    await user.click(take);
    await user.click(await screen.findByRole('button', { name: 'Confirm take' }));
    await waitFor(() => { expect(takeRequests).toHaveLength(1); });
    expect(takeRequests[0]).toEqual({
      crosspoints: [{ plane: 'video', destination: { mixer: 'me1', input: 1 }, source: { source: 'abc-news' } }],
      on_air: 'allow',
    });
  });

  it('a hard refusal (not the on-air guard) still disables Take', async () => {
    planResponse = {
      can_take: false, class: 'class2',
      crosspoints: [{ destination: { output: 'hls-1', slot: 0 }, path: 'P3', on_air: false, refusal: { type: 'capacity', detail: 'needs 1 encoder, 0 free' } }],
    };
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-output:hls-1:0');
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toHaveTextContent('needs 1 encoder, 0 free'); });
    expect(screen.getByRole('button', { name: 'Take this crosspoint' })).toBeDisabled();
  });
});

describe('E3-03 write capability and connection gate every action', () => {
  it('is read-only when the principal lacks Write (the plan role check answers 403)', async () => {
    server.use(http.post('*/api/v1/patch/plan', () => HttpResponse.json({ title: 'forbidden', status: 403 }, { status: 403 })));
    renderMatrix();
    await waitFor(() => { expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('Read-only'); });
    expect(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0')).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Review selected routes' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Classify salvo' })).toBeDisabled();
    expect(screen.getAllByText('Read-only: your role lacks Write').length).toBeGreaterThan(0);
  });

  it('disconnected disables cells, plan, take, store and recall', async () => {
    const user = userEvent.setup();
    renderMatrix();
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0'));
    emitStatus('reconnecting');
    await waitFor(() => { expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('Disconnected'); });
    expect(screen.getByTestId('cell-video-source:abc-news-output:srt-1:0')).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Review selected routes' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Take this crosspoint' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Store as salvo…' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Classify salvo' })).toBeDisabled();
  });

  it('an already-open confirm dialog closes on disconnect and sends nothing', async () => {
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json(mixerPatch())));
    planResponse = { can_take: true, class: 'class1', crosspoints: [{ destination: { mixer: 'me1', input: 1 }, path: 'mixer-input', on_air: true, refusal: null }] };
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-mixer:me1:1');
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toBeInTheDocument(); });
    await user.click(screen.getByRole('button', { name: 'Take this crosspoint' }));
    expect(await screen.findByRole('button', { name: 'Confirm take' })).toBeInTheDocument();
    emitStatus('closed');
    await waitFor(() => { expect(screen.queryByRole('button', { name: 'Confirm take' })).toBeNull(); });
    expect(takeRequests).toHaveLength(0);
  });
});

describe('E3-04 settle per request path', () => {
  it('a single-output take settles on route.output (and ignores a patch.take for the same id)', async () => {
    server.use(http.post('*/api/v1/patch/take', async ({ request }) => {
      takeRequests.push(await request.json());
      return HttpResponse.json({ operation_id: 'out-op-1', status: 'accepted' }, { status: 202 });
    }));
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-output:hls-1:0');
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toBeInTheDocument(); });
    await user.click(screen.getByRole('button', { name: 'Take this crosspoint' }));
    await waitFor(() => { expect(takeRequests).toHaveLength(1); });
    emitEnvelope({ v: 1, seq: 1, ts: 1, topic: 'outputs', t: 'patch.take', data: { operation_id: 'out-op-1', outcome: 'refused', tick: 1, destination: { output: 'hls-1' } } });
    expect(screen.queryByText(/Patch take failed/)).toBeNull();
    emitEnvelope({ v: 1, seq: 2, ts: 2, topic: 'outputs', id: 'hls-1', corr: 'out-op-1', t: 'route.output', data: { output: 'hls-1', operation_id: 'out-op-1', tick: 9, outcome: 'applied' } });
    await waitFor(() => { expect(screen.getByText(/Patch take applied/)).toBeInTheDocument(); });
  });

  it('a mixer-only take settles on switcher.operation', async () => {
    server.use(
      http.get('*/api/v1/patch', () => HttpResponse.json(mixerPatch())),
      http.post('*/api/v1/patch/take', async ({ request }) => {
        takeRequests.push(await request.json());
        return HttpResponse.json({ operation_id: 'mix-op-1', status: 'accepted' }, { status: 202 });
      }),
    );
    planResponse = { can_take: true, class: 'class1', crosspoints: [{ destination: { mixer: 'me1', input: 2 }, path: 'mixer-input', on_air: false, refusal: null }] };
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:cnn-usa-mixer:me1:2');
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toBeInTheDocument(); });
    await user.click(screen.getByRole('button', { name: 'Take this crosspoint' }));
    await waitFor(() => { expect(takeRequests).toHaveLength(1); });
    emitEnvelope({ v: 1, seq: 1, ts: 1, topic: 'switcher', id: 'me1', corr: 'mix-op-1', t: 'switcher.operation', data: { me: 'me1', program: 'cnn-usa', tick: 9, operation_id: 'mix-op-1', completed: true } });
    await waitFor(() => { expect(screen.getByText(/Patch take applied/)).toBeInTheDocument(); });
  });
});

describe('E3-05 events before the 202', () => {
  it('reconciles a terminal event that arrives before the POST resolves', async () => {
    planResponse = { can_take: true, class: 'class2', crosspoints: [], set: { new_encoders: 0, fits: true } };
    server.use(http.post('*/api/v1/patch/take', async ({ request }) => {
      takeRequests.push(await request.json());
      for (const listener of listeners) {
        listener({ v: 1, seq: 1, ts: 1, topic: 'outputs', t: 'patch.take', data: { operation_id: 'early-op', outcome: 'applied', tick: 4, destination: { output: 'hls-1' } } });
      }
      return HttpResponse.json({ operation_id: 'early-op', status: 'accepted' }, { status: 202 });
    }));
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-output:hls-1:0', 'cell-video-source:abc-news-output:srt-1:0');
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toBeInTheDocument(); });
    await user.click(screen.getByRole('button', { name: 'Take all' }));
    await waitFor(() => { expect(screen.getByText(/Patch take applied/)).toBeInTheDocument(); });
  });

  it('ignores an early event for an unrelated operation id', async () => {
    planResponse = { can_take: true, class: 'class2', crosspoints: [], set: { new_encoders: 0, fits: true } };
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0');
    emitEnvelope({ v: 1, seq: 1, ts: 1, topic: 'outputs', t: 'patch.take', data: { operation_id: 'someone-else', outcome: 'applied', tick: 4, destination: { output: 'hls-1' } } });
    await armAndClassify(user, 'cell-video-source:abc-news-output:hls-1:0', 'cell-video-source:abc-news-output:srt-1:0');
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toBeInTheDocument(); });
    await user.click(screen.getByRole('button', { name: 'Take all' }));
    await waitFor(() => { expect(takeRequests).toHaveLength(1); });
    expect(screen.queryByText(/Patch take applied/)).toBeNull();
    expect(document.querySelector('[data-phase="pending"]')).not.toBeNull();
  });
});

describe('E3-06 stale follows the engine tick', () => {
  it('a frozen tick (> 2 s) is stale: warning, unknown cells, takes still enabled', async () => {
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json(mixerPatch(7))));
    const user = userEvent.setup();
    renderMatrix();
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0'));
    await waitFor(() => { expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('stale'); }, { timeout: 5000 });
    expect(screen.getByTestId('matrix-stale-warning')).toBeInTheDocument();
    expect(screen.getByTestId('cell-video-source:cnn-usa-output:srt-1:0')).toHaveTextContent('?');
    expect(screen.getByRole('button', { name: 'Review selected routes' })).toBeEnabled();
  }, 10_000);

  it('an advancing tick stays live even though each fetch is fresh', async () => {
    let tick = 100;
    server.use(http.get('*/api/v1/patch', () => { tick += 30; return HttpResponse.json(mixerPatch(tick)); }));
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await new Promise((resolve) => { setTimeout(resolve, 2600); });
    expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('Live');
  }, 10_000);
});

describe('E3-07 malformed responses', () => {
  it('a video slot without pending is a readback error state, not a crash', async () => {
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json({
      mixer: [],
      outputs: [{ output: 'hls-1', format: null, video: [{ slot: 0, live: true, source: { source: 'x' }, path: 'P1', degraded: false }], audio: [] }],
    })));
    renderMatrix();
    await waitFor(() => { expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('Readback unavailable'); });
    expect(screen.getByTestId('matrix-readback-error')).toHaveTextContent('Invalid patch readback');
  });

  it('a plan with crosspoints: [null] shows an error and leaves Take disabled', async () => {
    planResponse = { can_take: true, class: 'class2', crosspoints: [null] };
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-output:hls-1:0');
    expect(await screen.findByText('Invalid patch plan')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Take this crosspoint' })).toBeDisabled();
  });
});

describe('E3-08 plans bind to the selection revision', () => {
  it('a plan answered after the selection changed does not enable Take', async () => {
    let release: () => void = () => undefined;
    server.use(http.post('*/api/v1/patch/plan', async ({ request }) => {
      const body: unknown = await request.json();
      if (isEmptyPlan(body)) return HttpResponse.json({ status: 422 }, { status: 422 });
      planRequests.push(body);
      await new Promise<void>((resolve) => { release = resolve; });
      return HttpResponse.json({ can_take: true, class: 'class2', crosspoints: [] });
    }));
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-output:hls-1:0');
    await waitFor(() => { expect(planRequests).toHaveLength(1); });
    await user.click(screen.getByTestId('cell-video-source:abc-news-output:srt-1:0'));
    release();
    await waitFor(() => { expect(screen.getByRole('button', { name: 'Review selected routes' })).toBeEnabled(); });
    expect(screen.queryByTestId('matrix-plan-line')).toBeNull();
    expect(screen.getByRole('button', { name: 'Take all' })).toBeDisabled();
  });

  it('a recall plan does not survive choosing another salvo', async () => {
    setSalvos([
      { id: 'abc-salvo', display_name: 'ABC switch' },
      { id: 'cnn-salvo', display_name: 'CNN switch' },
    ]);
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await user.click(screen.getByRole('combobox', { name: 'Salvo' }));
    await user.click(await screen.findByRole('option', { name: 'ABC switch' }));
    await user.click(screen.getByRole('button', { name: 'Classify salvo' }));
    await waitFor(() => { expect(screen.getByTestId('matrix-recall-plan-line')).toBeInTheDocument(); });
    await user.click(screen.getByRole('combobox', { name: 'Salvo' }));
    await user.click(await screen.findByRole('option', { name: 'CNN switch' }));
    expect(screen.queryByTestId('matrix-recall-plan-line')).toBeNull();
    expect(screen.getByRole('button', { name: 'Take salvo' })).toBeDisabled();
  });
});

describe('E3-09 planned and disabled glyphs', () => {
  it('an armed, planned member shows ◐ with its path; a refused member shows ⊘ with the refusal', async () => {
    planResponse = {
      can_take: false, class: 'class2', set: { new_encoders: 1, fits: true },
      crosspoints: [
        { destination: { output: 'hls-1', slot: 0 }, path: 'P3', on_air: false, refusal: null },
        { destination: { output: 'srt-1', slot: 0 }, path: 'P2', on_air: false, refusal: { type: 'feed-not-fresh', detail: 'abc-news is not fresh' } },
      ],
    };
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-output:hls-1:0', 'cell-video-source:abc-news-output:srt-1:0');
    const planned = screen.getByTestId('cell-video-source:abc-news-output:hls-1:0');
    await waitFor(() => { expect(planned).toHaveTextContent('◐◇'); });
    const refused = screen.getByTestId('cell-video-source:abc-news-output:srt-1:0');
    expect(refused).toHaveTextContent('⊘⇢');
    expect(refused).toHaveAccessibleName(/disabled: abc-news is not fresh/);
    expect(refused).toBeEnabled();
  });
});

describe('named cell patching', () => {
  it.each(['vt1', undefined])('blocks a reviewed cell with changed or absent owner %s before the next poll', async (owner) => {
    const address = { node: 'local', plane: 'video', producer: { kind: 'cell', layout: 'studio', cell: 'hero' } };
    availableBuses = [
      { address, label: 'Studio / hero', selectable: false, consumers: [] },
      { address: { ...address, producer: { kind: 'source', id: 'abc-news' } }, label: 'ABC', selectable: true, consumers: [address] },
    ];
    planResponse = { can_take: true, class: 'class1', crosspoints: [
      { destination: { output: 'hls-1', slot: 0 }, path: 'P3', on_air: false, refusal: null, cell_owner: owner },
    ] };
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-bus:cell:["studio","hero","abc-news"]-output:hls-1:0');
    expect(await screen.findByText('Cannot verify')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Take this crosspoint' })).toBeDisabled();
  });

  it('returns the review proof on recall and retires a rejected cell plan', async () => {
    const proof = 'a'.repeat(64);
    salvoDocs = [{ version: 1, doc: { id: 'studio', display_name: 'Studio cell', on_air: 'protect',
      patch: [{ plane: 'video', destination: { output: 'hls-1', slot: 0 }, source: { cell: { layout: 'studio', cell: 'hero' } } }] } }];
    let sent: string | null = null;
    server.use(
      http.post('*/api/v1/salvos/:id/plan', () => HttpResponse.json({ can_take: true, class: 'class1', crosspoints: [
        { destination: { output: 'hls-1', slot: 0 }, path: 'P3', on_air: false, refusal: null, cell_owner: 'vt1' },
      ] }, { headers: { 'X-Cell-Plan': proof } })),
      http.post('*/api/v1/salvos/:id/take', ({ request }) => {
        sent = request.headers.get('X-Cell-Plan');
        return HttpResponse.json({ status: 412, title: 'Changed', detail: 'Review new cell owner' }, { status: 412 });
      }),
    );
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await user.click(screen.getByRole('combobox', { name: 'Salvo' }));
    await user.click(await screen.findByRole('option', { name: 'Studio cell' }));
    await user.click(screen.getByRole('button', { name: 'Classify salvo' }));
    expect(await screen.findByTestId('matrix-recall-plan-line')).toHaveTextContent('studio / hero ← vt1 → hls-1');
    const take = screen.getByRole('button', { name: 'Take salvo' });
    await user.click(take);
    expect(await screen.findByText(/Review new cell owner/)).toBeInTheDocument();
    expect(sent).toBe(proof);
    expect(take).toBeDisabled();
  });

  it('plans the logical cell and retires the plan on an owner change', async () => {
    planResponse = { can_take: true, class: 'class1', crosspoints: [
      { destination: { output: 'hls-1', slot: 0 }, path: 'P3', on_air: false, refusal: null, cell_owner: 'abc-news' },
    ] };
    const cell = {layout:'studio',cell:'hero'};
    const address = {node:'local',plane:'video',producer:{kind:'cell',...cell}};
    const entries = (id:string) => [
      {address,label:'Studio / hero',selectable:false,consumers:[]},
      {address:{...address,producer:{kind:'source',id}},label:id,selectable:true,consumers:[address]},
    ];
    availableBuses=entries('abc-news');
    const user=userEvent.setup();
    renderMatrix();
    const button=await screen.findByTestId('cell-video-bus:cell:["studio","hero","abc-news"]-output:hls-1:0');
    expect(button).toHaveAccessibleName(/Studio \/ hero.*abc-news/);
    await user.click(button);
    const review=screen.getByRole('button',{name:'Review selected routes'});
    await user.click(review);
    await screen.findByTestId('matrix-plan-line');
    expect(planRequests).toEqual([{on_air:'protect',crosspoints:[{plane:'video',destination:{output:'hls-1',slot:0},source:{cell}}]}]);
    availableBuses=entries('vt1');
    await waitFor(()=>{expect(review).toBeDisabled();},{timeout:3000});
    expect(screen.queryByTestId('matrix-plan-line')).toBeNull();
    expect(screen.getByTestId('cell-video-bus:cell:["studio","hero","vt1"]-output:hls-1:0')).toHaveAttribute('aria-pressed','false');
  });
});

describe('E3-10 audio and subtitle planes', () => {
  it('shows only the exact settled audio bus on air and removes the tally during a fade', async () => {
    const output = { node: 'local', plane: 'audio', producer: { kind: 'output', id: 'hls-1' } };
    const address = { node: 'local', plane: 'audio', producer: { kind: 'source', id: 'abc-news' } };
    const route = { label: 'English clean', selectable: false, consumers: [output], address: {
      ...address, track: 'eng', tap: { stage: 'derived', key: 'audio-route' },
    } };
    const sink = { label: 'Output', selectable: false, consumers: [], address: output };
    availableBuses = [route, sink];
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0');
    await user.click(screen.getByRole('tab', { name: 'Audio' }));
    const discrete = await screen.findByTestId('cell-audio-bus:audio:["abc-news","eng"]-output:hls-1:0');
    const source = screen.getByTestId('cell-audio-source:abc-news-output:hls-1:0');
    const follow = screen.getByTestId('cell-audio-audio:follow-output:hls-1:0');
    expect(discrete).toHaveAccessibleName(/on air/);
    expect(source).toHaveAttribute('data-state', 'available');
    expect(follow).toHaveAttribute('data-state', 'configured');
    availableBuses = [{ ...route, consumers: [] }, sink];
    await waitFor(() => { expect(discrete).toHaveAttribute('data-state', 'unknown'); }, { timeout: 3000 });
    expect(follow).not.toHaveTextContent('●');
    availableBuses = [{ ...route, consumers: [] }, { ...route, address }, sink];
    await waitFor(() => { expect(source).toHaveAccessibleName(/on air/); }, { timeout: 3000 });
    expect(discrete).toHaveAttribute('data-state', 'available');
  });

  it('retires the whole linked plan when its discrete audio route disappears', async () => {
    const route = { label: 'News English clean', selectable: false, consumers: [], address: {
      node: 'local', producer: { kind: 'source', id: 'abc-news' }, plane: 'audio', track: 'eng', tap: { stage: 'derived', key: 'audio-route' },
    } };
    availableBuses = [route];
    const user = userEvent.setup();
    renderMatrix();
    await user.click(await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0'));
    await user.click(screen.getByRole('tab', { name: 'Audio' }));
    const id = 'cell-audio-bus:audio:["abc-news","eng"]-output:hls-1:0';
    await user.click(await screen.findByTestId(id));
    const review = screen.getByRole('button', { name: 'Review selected routes' });
    await user.click(review);
    await screen.findByTestId('matrix-plan-line');
    expect(planRequests).toEqual([{ on_air: 'protect', crosspoints: [
      { plane: 'video', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news' } },
      { plane: 'audio', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news', track: 'eng' } },
    ] }]);
    availableBuses = [];
    await waitFor(() => { expect(review).toBeDisabled(); }, { timeout: 3000 });
    expect(screen.queryByTestId('matrix-plan-line')).toBeNull();
    availableBuses = [route];
    await waitFor(() => { expect(review).toBeEnabled(); }, { timeout: 3000 });
    expect(screen.queryByTestId('matrix-plan-line')).toBeNull();
  });

  it('the Audio tab plans a source without video and explains fixed feeds', async () => {
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0');
    await user.click(screen.getByRole('tab', { name: 'Audio' }));
    expect(screen.getByTestId('cell-audio-audio:follow-output:hls-1:0')).toHaveAccessibleName(/configured/i);
    expect(screen.getByTestId('cell-audio-audio:follow-output:hls-1:0')).not.toHaveTextContent('●');
    const source = screen.getByTestId('cell-audio-source:abc-news-output:hls-1:0');
    expect(source).toBeEnabled();
    const silence = screen.getByTestId('cell-audio-audio:none-output:hls-1:0');
    expect(silence).toBeDisabled();
    expect(silence).toHaveAccessibleName(/fixed by the output/);
    await user.click(source);
    await user.click(screen.getByRole('button', { name: 'Review selected routes' }));
    await waitFor(() => { expect(planRequests).toEqual([{
      crosspoints: [{ plane: 'audio', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news' } }],
      on_air: 'protect',
    }]); });
    expect(screen.queryByTestId('cell-audio-layout:news-one-output:hls-1:0')).toBeNull();
  });

  it('audio Follow can be planned alone; with its output video it is sent as plane audio follow', async () => {
    const programAudio = {
      mixer: [],
      outputs: [{ ...patchBody.outputs[0]!, audio: [{ slot: 0, source: 'program' }] }, patchBody.outputs[1]!],
    };
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json(programAudio)));
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0');
    await user.click(screen.getByRole('tab', { name: 'Audio' }));
    await user.click(screen.getByTestId('cell-audio-audio:follow-output:hls-1:0'));
    expect(screen.getByRole('button', { name: 'Review selected routes' })).toBeEnabled();
    await user.click(screen.getByRole('tab', { name: 'Video' }));
    await user.click(screen.getByTestId('cell-video-source:abc-news-output:hls-1:0'));
    await user.click(screen.getByRole('button', { name: 'Review selected routes' }));
    await waitFor(() => { expect(planRequests).toHaveLength(1); });
    expect(planRequests[0]).toEqual({
      crosspoints: [
        { plane: 'audio', destination: { output: 'hls-1', slot: 0 }, source: 'follow' },
        { plane: 'video', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news' } },
      ],
      on_air: 'protect',
    });
  });

  it('Subtitle cells are disabled with the reason and never arm a crosspoint', async () => {
    const withSubtitle = {
      mixer: [],
      outputs: [{ ...patchBody.outputs[0]!, subtitle: [{ slot: 0, format: 'webvtt', language: null, name: 'English', live: true, source: null }] }],
    };
    server.use(
      http.get('*/api/v1/patch', () => HttpResponse.json(withSubtitle)),
      http.get('*/api/v1/sources', () => HttpResponse.json([
        { id: 'cnn-usa', name: 'CNN USA', body: { kind: 'srt', url: 'srt://[::1]:1', captions: { mode: 'cea608' } } },
      ])),
    );
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:hls-1:0');
    await user.click(screen.getByRole('tab', { name: 'Subtitle' }));
    const cell = await screen.findByTestId('cell-subtitle-source:cnn-usa-output:hls-1:0');
    expect(cell).toBeDisabled();
    expect(cell).toHaveAccessibleName(/patch subtitles in the Subtitle patch panel/);
    expect(screen.getByRole('button', { name: 'Review selected routes' })).toBeDisabled();
  });
});

/**
 * A stand-in pseudo catalog derived from the committed `en` one (the compiled
 * `pseudo` catalog is gitignored, so CI's type check never sees it): every
 * plain string message is marked, so a string that bypasses Lingui stays
 * unmarked and fails the assertions below.
 */
const pseudoMessages: Messages = Object.fromEntries(
  Object.entries(enMessages).map(([id, message]) => [
    id,
    Array.isArray(message)
      ? message.map((part) => (typeof part === 'string' ? `⟦${part}⟧` : part))
      : typeof message === 'string'
        ? `⟦${message}⟧`
        : message,
  ]),
);

describe('E3-11 group headings and built-in rows go through Lingui', () => {
  it('translates group headings and the built-in bus names at render', async () => {
    i18n.load('pseudo', pseudoMessages);
    i18n.activate('pseudo');
    try {
      renderMatrix();
      await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
      const headings = screen.getAllByRole('columnheader').map((h) => h.textContent);
      expect(headings).not.toContain('Buses');
      expect(headings.length).toBeGreaterThan(3);
      const pseudoBuses = t`Buses`;
      expect(pseudoBuses).not.toBe('Buses');
      expect(headings).toContain(pseudoBuses);
      expect(screen.getAllByRole('rowheader').map((h) => h.textContent)).toContain(t`Program`);
      expect(headings).not.toContain('Sources');
      const rowHeaders = screen.getAllByRole('rowheader').map((h) => h.textContent);
      expect(rowHeaders).not.toContain('Program');
      expect(rowHeaders).toContain('CNN USA');
    } finally {
      i18n.activate('en');
    }
  });
});

// ---- Round-2 review findings -------------------------------------------------

describe('E3-07 round 2: a mixer input without video', () => {
  it('an omitted video field is a readback error, not a render crash', async () => {
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json({
      mixer: [{ me: 'me1', inputs_version: 1, tick: 5, inputs: [{ number: 1, label: 'in1', on_program: true, on_preview: false }] }],
      outputs: patchBody.outputs,
    })));
    renderMatrix();
    await waitFor(() => { expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('Readback unavailable'); });
    expect(screen.getByTestId('matrix-readback-error')).toHaveTextContent('Invalid patch readback');
  });
});

describe('E3-06 round 2: no visible engine tick is unknown, never Live', () => {
  it('an output-only principal (mixer omitted) shows no-tick and ? on the on-air cell', async () => {
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json(patchBody)));
    renderMatrix();
    const cell = await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await waitFor(() => { expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('no readback tick'); });
    expect(screen.getByTestId('matrix-page-state')).not.toHaveTextContent('Live');
    expect(screen.getByTestId('matrix-no-tick-warning')).toBeInTheDocument();
    expect(cell).toHaveTextContent('?');
    expect(cell).toHaveAccessibleName(/CNN USA to srt-1: unknown/);
    expect(cell).toHaveTextContent('Cannot verify');
  });
});

describe('E3-03 round 2: only a definite Write answer enables mutations', () => {
  it('a pending probe shows "checking permission" and keeps every mutation control disabled', async () => {
    server.use(http.post('*/api/v1/patch/plan', () => new Promise<never>(() => undefined)));
    renderMatrix();
    const cell = await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0');
    expect(cell).toBeDisabled();
    expect(screen.getAllByText('Checking permission…').length).toBeGreaterThan(0);
    expect(screen.getByRole('button', { name: 'Review selected routes' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Store as salvo…' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Classify salvo' })).toBeDisabled();
  });

  it('a 503 probe shows "permission unavailable (retrying)", retries, and enables once it answers', async () => {
    let probes = 0;
    server.use(http.post('*/api/v1/patch/plan', () => {
      probes += 1;
      if (probes === 1) return HttpResponse.json({ title: 'engine-busy', status: 503 }, { status: 503 });
      return HttpResponse.json({ title: 'validation', status: 422 }, { status: 422 });
    }));
    renderMatrix();
    const cell = await screen.findByTestId('cell-video-source:abc-news-output:hls-1:0');
    await waitFor(() => { expect(screen.getAllByText('Permission unavailable (retrying)').length).toBeGreaterThan(0); });
    expect(cell).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Classify salvo' })).toBeDisabled();
    await waitFor(() => { expect(cell).toBeEnabled(); }, { timeout: 4000 });
    expect(probes).toBe(2);
  }, 10_000);
});

describe('E3-12 an accepted take retires its plan', () => {
  it('after the take, the taken cell shows pending (held ticks) then on air from readback', async () => {
    let phase: 'before' | 'pending' | 'applied' = 'before';
    const slot = (source: unknown, pending: unknown) => ({ slot: 0, live: true, source, path: 'P2', pending, degraded: false });
    server.use(http.get('*/api/v1/patch', () => {
      const hls = phase === 'before'
        ? slot({ layout: 'news-one' }, null)
        : phase === 'pending'
          ? slot({ layout: 'news-one' }, { source: { source: 'abc-news' }, held_ticks: 12 })
          : slot({ source: 'abc-news' }, null);
      return HttpResponse.json(liveBody({ mixer: [], outputs: [{ ...patchBody.outputs[0]!, video: [hls] }, patchBody.outputs[1]!] }));
    }));
    planResponse = { can_take: true, class: 'class2', crosspoints: [{ destination: { output: 'hls-1', slot: 0 }, path: 'P3', on_air: false, refusal: null }] };
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-output:hls-1:0');
    const cell = screen.getByTestId('cell-video-source:abc-news-output:hls-1:0');
    await waitFor(() => { expect(cell).toHaveTextContent('◐◇'); });
    phase = 'pending';
    await user.click(screen.getByRole('button', { name: 'Take this crosspoint' }));
    await waitFor(() => { expect(takeRequests).toHaveLength(1); });
    await waitFor(() => { expect(cell).toHaveTextContent('◌'); }, { timeout: 3000 });
    expect(cell).toHaveAccessibleName(/pending \(12 of 50 ticks\)/);
    expect(cell).toHaveAttribute('aria-pressed', 'false');
    expect(screen.queryByTestId('matrix-plan-line')).toBeNull();
    phase = 'applied';
    await waitFor(() => { expect(cell).toHaveTextContent('●⇢'); }, { timeout: 3000 });
  }, 10_000);

  it('a stale page shows ? even for an armed, planned cell', async () => {
    server.use(http.get('*/api/v1/patch', () => HttpResponse.json(mixerPatch(7))));
    planResponse = { can_take: true, class: 'class2', crosspoints: [{ destination: { output: 'hls-1', slot: 0 }, path: 'P3', on_air: false, refusal: null }] };
    const user = userEvent.setup();
    renderMatrix();
    await armAndClassify(user, 'cell-video-source:abc-news-output:hls-1:0');
    const cell = screen.getByTestId('cell-video-source:abc-news-output:hls-1:0');
    await waitFor(() => { expect(screen.getByTestId('matrix-plan-line')).toBeInTheDocument(); });
    await waitFor(() => { expect(screen.getByTestId('matrix-page-state')).toHaveTextContent('stale'); }, { timeout: 5000 });
    expect(cell).toHaveTextContent('?');
    expect(cell).toHaveAttribute('aria-pressed', 'true');
  }, 10_000);
});

describe('E3-08 round 2: recall plans bind to generation and salvo content', () => {
  async function chooseSalvo(user: ReturnType<typeof userEvent.setup>, name: string): Promise<void> {
    await user.click(screen.getByRole('combobox', { name: 'Salvo' }));
    await user.click(await screen.findByRole('option', { name }));
  }

  it('a late plan for A after choosing A -> B -> A does not enable Take salvo', async () => {
    setSalvos([
      { id: 'abc-salvo', display_name: 'ABC switch' },
      { id: 'cnn-salvo', display_name: 'CNN switch' },
    ]);
    let release: () => void = () => undefined;
    let planCalls = 0;
    server.use(http.post('*/api/v1/salvos/:id/plan', async () => {
      planCalls += 1;
      await new Promise<void>((resolve) => { release = resolve; });
      return HttpResponse.json({ can_take: true, class: 'class2', crosspoints: [] });
    }));
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await chooseSalvo(user, 'ABC switch');
    await user.click(screen.getByRole('button', { name: 'Classify salvo' }));
    await waitFor(() => { expect(planCalls).toBe(1); });
    await chooseSalvo(user, 'CNN switch');
    await chooseSalvo(user, 'ABC switch');
    release();
    await new Promise((resolve) => { setTimeout(resolve, 200); });
    expect(screen.queryByTestId('matrix-recall-plan-line')).toBeNull();
    expect(screen.getByRole('button', { name: 'Take salvo' })).toBeDisabled();
    // E3-13: the dropped request never leaves the recall actions busy; the
    // current salvo classifies afresh.
    expect(screen.getByRole('button', { name: 'Classify salvo' })).toBeEnabled();
    await user.click(screen.getByRole('button', { name: 'Classify salvo' }));
    await waitFor(() => { expect(planCalls).toBe(2); });
    release();
    await waitFor(() => { expect(screen.getByTestId('matrix-recall-plan-line')).toHaveTextContent('Can take.'); });
  });

  it('changed salvo content under the same id drops the old classification', async () => {
    setSalvos([{ id: 'abc-salvo', display_name: 'ABC switch', on_air: 'protect',
      patch: [{ plane: 'video', destination: { output: 'srt-1', slot: 0 }, source: { source: 'abc-news' } }] }]);
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await chooseSalvo(user, 'ABC switch');
    await user.click(screen.getByRole('button', { name: 'Classify salvo' }));
    await waitFor(() => { expect(screen.getByTestId('matrix-recall-plan-line')).toHaveTextContent('Can take.'); });
    salvoDocs = [{ version: 2, doc: { id: 'abc-salvo', display_name: 'ABC switch', on_air: 'protect',
      patch: [{ plane: 'video', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news' } }] } }];
    act(() => { focusManager.setFocused(false); });
    act(() => { focusManager.setFocused(true); });
    await waitFor(() => { expect(screen.queryByTestId('matrix-recall-plan-line')).toBeNull(); });
    expect(screen.getByRole('button', { name: 'Take salvo' })).toBeDisabled();
    act(() => { focusManager.setFocused(undefined); });
  });

  it('a salvo replaced since classification (new version) is not taken', async () => {
    let salvoTakes = 0;
    server.use(http.post('*/api/v1/salvos/:id/take', () => {
      salvoTakes += 1;
      return HttpResponse.json({ operation_id: 'salvo-op-1', status: 'accepted' }, { status: 202 });
    }));
    const user = userEvent.setup();
    renderMatrix();
    await screen.findByTestId('cell-video-source:cnn-usa-output:srt-1:0');
    await chooseSalvo(user, 'ABC switch');
    await user.click(screen.getByRole('button', { name: 'Classify salvo' }));
    await waitFor(() => { expect(screen.getByTestId('matrix-recall-plan-line')).toHaveTextContent('Can take.'); });
    salvoDocs = [{ version: 2, doc: { id: 'abc-salvo', display_name: 'ABC switch', on_air: 'allow',
      patch: [{ plane: 'video', destination: { output: 'hls-1', slot: 0 }, source: { source: 'abc-news' } }] } }];
    await user.click(screen.getByRole('button', { name: 'Take salvo' }));
    expect(await screen.findByText(/The salvo changed since it was classified/)).toBeInTheDocument();
    expect(salvoTakes).toBe(0);
    expect(screen.getByRole('button', { name: 'Take salvo' })).toBeDisabled();
  });
});
