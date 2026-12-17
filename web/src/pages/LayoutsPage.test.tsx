// #317/#307: the Layouts page "Apply" with a switcher M/E declared. The page
// knows in advance that the Program canvas is the M/E bus, so Apply is
// disabled with the reason shown in text; when the server refuses with the
// typed problem anyway, the refusal and its reason are rendered, not a
// generic error.
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest';

vi.mock('../realtime/shared', () => ({ subscribeRealtime: () => () => undefined }));
import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { delay, http, HttpResponse } from 'msw';
import { setupServer } from 'msw/node';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { i18n } from '@lingui/core';
import { I18nProvider } from '@lingui/react';
import { MemoryRouter } from 'react-router-dom';
import { messages } from '../locales/en/messages';
import { LayoutsPage } from './LayoutsPage';
import { busAddressKey } from '../api/buses';
import { Toaster } from '../components/ui/toaster';

i18n.load('en', messages);
i18n.activate('en');

const cell = (id: string, x: number, w: number, source: string) => ({
  id, rect: { x, y: 0, w, h: 1 }, source: { input_id: source },
});
const canvas = { width: 64, height: 64, fps: '25/1' };
const layouts = [
  { id: 'single', name: 'Single', version: 1, body: { canvas, layout: { kind: 'absolute' }, cells: [cell('pgm', 0, 1, 'cam-1')] } },
  { id: 'news', name: 'NewsOne', version: 1, body: { canvas, layout: { kind: 'absolute' }, cells: [cell('a', 0, 0.5, 'cam-1'), cell('b', 0.5, 0.5, 'cam-2')] } },
];
let switcherOn = true;
let applied: unknown[] = [];
let putBodies: Record<string, unknown>[] = [];
let putIfMatches: (string | null)[] = [];
let putStatus = 200;
// The single-layout GET: `getEtag` lets a test simulate a concurrent editor
// save (a changed ETag/body) between the dialog's open-read and its Save.
let getEtag: string | undefined = 'v1';
let getBodyOverride: Record<string, unknown> | undefined;
let getCallCount = 0;
let instanceRequest: { body: unknown; etag: string | null; instance: string; status: number } | undefined;
const server = setupServer(
  http.get('*/api/v1/layouts', () => HttpResponse.json(layouts)),
  http.get('*/api/v1/layouts/:id', ({ params }) => {
    getCallCount += 1;
    const found = layouts.find((l) => l.id === params.id);
    if (found === undefined) {
      return new HttpResponse(null, { status: 404 });
    }
    return HttpResponse.json(
      getBodyOverride !== undefined ? { ...found, body: getBodyOverride } : found,
      getEtag !== undefined ? { headers: { ETag: getEtag } } : {},
    );
  }),
  http.put('*/api/v1/layouts/:id', async ({ request, params }) => {
    const body = (await request.json()) as Record<string, unknown>;
    putBodies.push(body);
    putIfMatches.push(request.headers.get('If-Match'));
    // A tiny delay so a test can observe the mutation's pending (disabled)
    // state before the response resolves.
    await delay(10);
    if (putStatus === 403) {
      return HttpResponse.json(
        { type: '/problems/forbidden', title: 'Access denied', status: 403, detail: 'routed-layout: this layout is on air on an output; changing it needs Write on every output it feeds and Read on every source it shows' },
        { status: 403 },
      );
    }
    if (putStatus === 412) {
      return HttpResponse.json(
        { type: '/problems/precondition-failed', title: 'Precondition failed', status: 412, detail: 'the If-Match ETag no longer matches the stored version' },
        { status: 412 },
      );
    }
    const found = layouts.find((l) => l.id === params.id);
    return HttpResponse.json(
      { id: params.id, name: body.name, version: (found?.version ?? 1) + 1, body: body.body },
      { headers: { ETag: 'v2' } },
    );
  }),
  http.get('*/api/v1/buses', () => HttpResponse.json({ buses: [
    { address: { node: 'local', producer: { kind: 'source', id: 'cam-1' }, plane: 'video', tap: { stage: 'auto' } }, label: 'Camera One', consumers: [{ node: 'local', producer: { kind: 'source', id: 'cam-1' }, plane: 'video', tap: { stage: 'auto' } }], selectable: true },
    { address: { node: 'local', producer: { kind: 'source', id: 'cam-2' }, plane: 'video', tap: { stage: 'auto' } }, label: 'Camera Two', consumers: [], selectable: true },
  ] })),
  http.post('*/api/v1/layouts/:id/instances/:instance', async ({ request, params }) => {
    instanceRequest = { body: await request.json(), etag: request.headers.get('If-Match'), instance: String(params.instance), status: 201 };
    return HttpResponse.json({ id: params.instance, name: 'News Copy', body: { cells: [] } }, { status: 201, headers: { ETag: 'v2' } });
  }),
  http.get('*/api/v1/switcher/me1', () => (switcherOn
    ? HttpResponse.json({ program_source: 'cam-1', preview_source: 'cam-2', tick: 7, in_flight: false })
    : HttpResponse.json({ type: '/problems/conflict', title: 'Conflict', status: 409 }, { status: 409 }))),
  http.post('*/api/v1/commands/apply-layout', async ({ request }) => {
    applied.push(await request.json());
    return HttpResponse.json({
      type: '/problems/switcher-owns-program',
      title: 'The switcher owns the Program canvas',
      status: 422,
      detail: 'The switcher is on: the Program canvas is the M/E bus, so layout "single" cannot replace it.',
    }, { status: 422 });
  }),
);
beforeAll(() => { server.listen(); });
afterEach(() => {
  server.resetHandlers();
  switcherOn = true;
  applied = [];
  putBodies = [];
  putIfMatches = [];
  instanceRequest = undefined;
  putStatus = 200;
  getEtag = 'v1';
  getBodyOverride = undefined;
  getCallCount = 0;
});
afterAll(() => { server.close(); });

function page() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <I18nProvider i18n={i18n}>
        <MemoryRouter><LayoutsPage /><Toaster /></MemoryRouter>
      </I18nProvider>
    </QueryClientProvider>,
  );
}

function applyButton(name: string): HTMLButtonElement {
  return screen.getByRole('button', { name: `Apply layout to engine: ${name}` });
}

describe('LayoutsPage Apply with the switcher on (#307)', () => {
  it('disables Apply for every layout and shows the reason in text', async () => {
    page();
    await screen.findByText('NewsOne');
    await waitFor(() => { expect(applyButton('NewsOne').disabled).toBe(true); });
    expect(applyButton('NewsOne').getAttribute('data-testid')).toBe('layout-apply-blocked-by-switcher');
    const reasons = screen.getAllByTestId('layout-apply-blocked-reason');
    const reason = reasons.find((r) => r.id === applyButton('NewsOne').getAttribute('aria-describedby'));
    expect(reason?.textContent).toContain('The switcher is on: Program is the M/E bus.');
    // Layout-to-output takes live on the Outputs page (#307 review M2).
    expect(reason?.textContent).toContain('Take this layout to an output from Outputs.');
    expect(reason?.textContent).not.toContain('Routing');
    const link = reason?.querySelector('a');
    expect(link?.getAttribute('href')).toBe('/outputs');
    expect(applyButton('Single').disabled).toBe(true);
  });

  it('keeps Apply enabled for a multi-cell layout when no switcher is declared', async () => {
    switcherOn = false;
    page();
    await screen.findByText('NewsOne');
    await waitFor(() => { expect(applyButton('NewsOne').disabled).toBe(false); });
    expect(screen.queryByTestId('layout-apply-blocked-reason')).toBeNull();
  });

  it('renders the typed server refusal with its reason, not a generic failure', async () => {
    // The switcher is turned on after the page loaded without it (stale page):
    // the server is authoritative and its typed refusal is rendered.
    switcherOn = false;
    page();
    await screen.findByText('Single');
    await waitFor(() => { expect(applyButton('Single').disabled).toBe(false); });
    await userEvent.click(applyButton('Single'));
    await waitFor(() => { expect(applied).toEqual([{ layout: 'single' }]); });
    const title = await screen.findByText('Layout not applied: the switcher is on');
    const toast = title.closest('li') ?? document.body;
    expect(within(toast).getByText(/Program canvas is the M\/E bus/).textContent)
      .toContain('Nothing was changed; the current layout keeps running.');
    expect(screen.queryByText('Could not apply layout')).toBeNull();
  });
});

describe('LayoutsPage independent instances', () => {
  it('only starts requested input stills, shares duplicate bindings and clears them on opt-out', async () => {
    const user = userEvent.setup();
    const requests: string[] = [];
    server.use(http.get('*/api/v1/preview/inputs/:file', ({ params }) => {
      requests.push(String(params.file));
      return new HttpResponse('sample', { headers: { 'Content-Type': 'image/jpeg' } });
    }));
    vi.stubGlobal('URL', class extends URL {
      static override createObjectURL() { return 'blob:camera-one'; }
      static override revokeObjectURL() { /* test URL */ }
    });
    try {
      page();
      await user.click(await screen.findByRole('button', { name: 'Patch cells: NewsOne' }));
      await screen.findByRole('button', { name: 'Select cell b: Camera Two' });
      await user.selectOptions(screen.getByLabelText('b'), 'Camera One');
      expect(requests).toEqual([]);
      const toggle = screen.getByRole('checkbox', { name: 'Show input stills' });
      await user.click(toggle);
      const dialog = screen.getByRole('dialog');
      await waitFor(() => { expect(dialog.querySelectorAll('img[src="blob:camera-one"]')).toHaveLength(2); });
      expect(within(dialog).getAllByText('Input still · not output')).toHaveLength(2);
      expect(requests).toEqual(['cam-1.jpg']);
      await user.click(toggle);
      expect(dialog.querySelector('img')).toBeNull();
    } finally { vi.unstubAllGlobals(); }
  });

  it('cues a source by position without touching the neighbouring cell or taking it live', async () => {
    const user = userEvent.setup();
    page();
    await user.click(await screen.findByRole('button', { name: 'Patch cells: NewsOne' }));
    const right = await screen.findByRole('button', { name: 'Select cell b: Camera Two' });
    expect(right).toHaveStyle({ left: '50%', width: '50%' });
    await user.click(right);
    await user.click(screen.getByRole('button', { name: 'Assign Camera One to b' }));
    expect(screen.getByLabelText('a')).toHaveDisplayValue('Camera One');
    expect(screen.getByLabelText('b')).toHaveDisplayValue('Camera One');
    expect(right).toHaveTextContent(/Camera Two.*Camera One/);
    expect(screen.getByRole('button', { name: 'Apply cell changes' })).toBeEnabled();
    await user.click(screen.getByRole('button', { name: 'Undo change to b' }));
    expect(screen.getByLabelText('b')).toHaveDisplayValue('Camera Two');
    expect(screen.getByRole('button', { name: 'Apply cell changes' })).toBeDisabled();
  });

  it('reviews affected outputs, sends only changed cells and pins the opening revision', async () => {
    const user = userEvent.setup();
    const edits: unknown[] = [];
    const output = { node: 'local', producer: { kind: 'output', id: 'out' }, plane: 'video' };
    server.use(http.get('*/api/v1/buses', () => HttpResponse.json({ buses: [
      { address: { node: 'local', producer: { kind: 'layout', id: 'news' }, plane: 'video' }, label: 'NewsOne', consumers: [output], selectable: false },
      { address: output, label: 'Lobby screen', consumers: [], selectable: false },
      ...['One', 'Two'].map((name, i) => ({ address: { node: 'local', producer: { kind: 'source', id: `cam-${String(i + 1)}` }, plane: 'video' }, label: `Camera ${name}`, consumers: [], selectable: true })),
    ] })), http.patch('*/api/v1/layouts/news/bindings', async ({ request }) => {
      edits.push([request.headers.get('If-Match'), await request.json()]);
      return HttpResponse.json(layouts[1], { headers: { ETag: 'v3' } });
    }));
    page();
    await user.click(await screen.findByRole('button', { name: 'Patch cells: NewsOne' }));
    expect(await screen.findByText('Lobby screen')).toBeInTheDocument();
    const save = screen.getByRole('button', { name: 'Apply cell changes' });
    expect(save).toBeDisabled();
    expect(screen.getByLabelText('a')).toHaveDisplayValue('Camera One');
    await user.selectOptions(screen.getByLabelText('a'), 'Camera Two');
    expect(save).toBeEnabled();
    await user.selectOptions(screen.getByLabelText('a'), 'Camera One');
    expect(save).toBeDisabled();
    await user.selectOptions(screen.getByLabelText('b'), 'Unbound');
    getEtag = 'v2';
    await user.click(save);
    await waitFor(() => { expect(screen.queryByRole('dialog')).toBeNull(); });
    expect(edits).toEqual([['v1', { bindings: { b: null } }]]);
    expect(instanceRequest).toBeUndefined();
    expect(putBodies).toEqual([]);
  });

  it('requires another review when a new output starts using the layout before apply', async () => {
    let writes = 0;
    let routed = false;
    const output = { node: 'local', producer: { kind: 'output', id: 'tx' }, plane: 'video' };
    server.use(http.get('*/api/v1/buses', () => HttpResponse.json({ buses: [
      { address: { node: 'local', producer: { kind: 'layout', id: 'news' }, plane: 'video' }, label: 'NewsOne', consumers: routed ? [output] : [], selectable: false },
      { address: output, label: 'Transmission', consumers: [], selectable: false },
    ] })), http.patch('*/api/v1/layouts/news/bindings', () => {
      writes += 1;
      return HttpResponse.json(layouts[1], { headers: { ETag: 'v3' } });
    }));
    page();
    await userEvent.click(await screen.findByRole('button', { name: 'Patch cells: NewsOne' }));
    await screen.findByText('Keep current source: cam-1');
    await userEvent.selectOptions(screen.getByLabelText('a'), 'Unbound');
    const apply = screen.getByRole('button', { name: 'Apply cell changes' });
    routed = true;
    await userEvent.click(apply);
    expect(await screen.findByRole('alert')).toHaveTextContent('Connections changed');
    expect(writes).toBe(0);
    expect(screen.getByText('Transmission')).toBeInTheDocument();
    await userEvent.click(apply);
    await waitFor(() => { expect(writes).toBe(1); });
  });

  it('retains the intended cell patch but refuses to retry a stale revision', async () => {
    const edits: unknown[] = [];
    server.use(http.patch('*/api/v1/layouts/news/bindings', async ({ request }) => {
      edits.push(await request.json());
      return HttpResponse.json({ title: 'Conflict', detail: 'Layout changed since opening.' }, { status: 412 });
    }));
    page();
    await userEvent.click(await screen.findByRole('button', { name: 'Patch cells: NewsOne' }));
    await screen.findAllByText('Camera One');
    await userEvent.selectOptions(screen.getByLabelText('a'), 'Camera Two');
    const save = screen.getByRole('button', { name: 'Apply cell changes' });
    await userEvent.click(save);
    expect(await screen.findByRole('alert')).toHaveTextContent('Layout changed since opening.');
    expect(screen.getByLabelText('a')).toHaveDisplayValue('Camera Two');
    expect(save).toBeDisabled();
    await userEvent.click(save);
    expect(edits).toEqual([{ bindings: { a: { node: 'local', producer: { kind: 'source', id: 'cam-2' }, plane: 'video', tap: { stage: 'auto' } } } }]);
  });

  it('matches reordered bus addresses and explicit defaults without conflating tracks or stages', () => {
    const source = { node: 'local', plane: 'video', producer: { id: 'cam', kind: 'source' } } as const;
    const key = busAddressKey(source);
    expect(busAddressKey({ tap: { stage: 'auto' }, track: null, producer: { kind: 'source', id: 'cam' }, plane: 'video', node: 'local' })).toBe(key);
    expect(busAddressKey({ ...source, track: '1' })).not.toBe(key);
    expect(busAddressKey({ ...source, tap: { stage: 'original' } })).not.toBe(key);
  });

  it('shows the precise refusal for an invalid instance without losing bindings', async () => {
    server.use(http.post('*/api/v1/layouts/:id/instances/:instance', () => HttpResponse.json({
      title: 'Validation failed', status: 422, detail: 'Audio follows two different sources.',
    }, { status: 422 })));
    page();
    await userEvent.click(await screen.findByRole('button', { name: 'Create instance: NewsOne' }));
    await screen.findAllByText('Camera One');
    await userEvent.selectOptions(screen.getByLabelText('a'), 'Camera One');
    await userEvent.click(screen.getByRole('button', { name: 'Create instance' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('Audio follows two different sources.');
    expect(screen.getByLabelText('a')).toHaveDisplayValue('Camera One');
  });

  it('searches selectable cell bindings, exposes consumers, and creates via the template ETag only', async () => {
    const user = userEvent.setup();
    page();
    await user.click(await screen.findByRole('button', { name: 'Create instance: NewsOne' }));
    expect(await screen.findByText('a')).toBeInTheDocument();
    expect(screen.getAllByText('Camera One').length).toBe(2);
    expect(screen.getAllByText('Camera One').length).toBe(2);
    await user.type(screen.getByLabelText('Search buses'), 'Camera Two');
    const addr = JSON.stringify({ node: 'local', producer: { kind: 'source', id: 'cam-2' }, plane: 'video', tap: { stage: 'auto' } });
    await user.selectOptions(screen.getByLabelText('a'), addr);
    await user.selectOptions(screen.getByLabelText('b'), addr);
    await user.clear(screen.getByLabelText('Search buses'));
    await user.type(screen.getByLabelText('Search buses'), 'Camera One');
    expect(screen.getByLabelText('a')).toHaveDisplayValue('Camera Two');
    expect(screen.getByLabelText('b')).toHaveDisplayValue('Camera Two');
    await user.clear(screen.getByLabelText('Instance name'));
    await user.type(screen.getByLabelText('Instance name'), 'News Copy');
    await user.click(screen.getByRole('button', { name: 'Create instance' }));
    await waitFor(() => { expect(instanceRequest).toBeDefined(); });
    expect(instanceRequest?.etag).toBe('v1');
    const body = instanceRequest?.body as { name: string; bindings: Record<string, unknown> };
    expect(body.name).toBe('News Copy');
    expect(body.bindings).toEqual({ a: JSON.parse(addr), b: JSON.parse(addr) });
    expect(Object.keys(body.bindings).sort()).toEqual(['a', 'b']);
    expect(instanceRequest?.instance).toBeTruthy();
    expect(screen.queryByText('News Copy')).not.toBeInTheDocument();
  });
});

// PR-B: the "Layers" column + dialog editing the engine `overlays` sub-doc.
function layersButton(name: string): HTMLButtonElement {
  return screen.getByRole('button', { name: `Layers: ${name}` });
}

describe('LayoutsPage Layers column + dialog', () => {
  it('keeps delayed cells out of source patching and removes the final tap explicitly', async () => {
    const user = userEvent.setup();
    const cells = [cell('a', 0, 0.5, 'cam-1'), { ...cell('b', 0.5, 0.5, ''), source: {} }];
    const base = { ...layouts[1]?.body, cells };
    getBodyOverride = { ...base, routed_feedback: [{ cell: 'b', ticks: 6 }] };
    page();
    await user.click(await screen.findByRole('button', { name: 'Patch cells: NewsOne' }));
    expect(await screen.findByText(/Clean feedback: 6 ticks/)).toBeInTheDocument();
    expect(screen.queryByLabelText('b')).not.toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Cancel' }));
    await user.click(layersButton('NewsOne'));
    const delay = await screen.findByLabelText('Delay in ticks: b');
    await user.click(screen.getByRole('button', { name: 'Reset to defaults' }));
    expect(delay).toHaveValue('6');
    await user.clear(delay);
    await user.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => { expect(putBodies).toHaveLength(1); });
    expect(putBodies[0]?.body).toEqual(base);
  });

  it('budgets a shared clean writer by deepest tap and saves only empty destinations', async () => {
    const user = userEvent.setup();
    const cells = [cell('live', 0, 0.4, 'cam-1'), { id: 'echo', source: {} },
      { id: 'second', source: {} }, { id: 'inline', source: { kind: 'ndi' } }];
    getBodyOverride = { canvas: { ...canvas, width: 2048, height: 1024 }, cells,
      routed_feedback: [{ cell: 'echo', ticks: 2 }], routed_sampling: 'box' };
    page();
    await screen.findByText('Single');
    await user.click(layersButton('Single'));
    const echo = await screen.findByLabelText('Delay in ticks: echo');
    expect(echo).toHaveValue('2');
    expect(screen.getAllByLabelText(/^Delay in ticks:/)).toHaveLength(2);
    const second = screen.getByLabelText('Delay in ticks: second');
    const save = screen.getByRole('button', { name: 'Save' });
    for (const invalid of ['0', '1.5', '85']) {
      await user.type(second, invalid);
      expect(save).toBeDisabled();
      await user.clear(second);
    }
    await user.type(second, '4');
    expect(screen.getByText(/15\.00 MiB/)).toBeInTheDocument();
    await user.clear(echo);
    await user.click(save);
    await waitFor(() => { expect(putBodies).toHaveLength(1); });
    expect(putIfMatches).toEqual(['v1']);
    expect(putBodies[0]?.body).toMatchObject({ cells, routed_sampling: 'box', routed_feedback: [{ cell: 'second', ticks: 4 }] });
  });

  it('does not erase a feedback destination it cannot resolve', async () => {
    getBodyOverride = { ...layouts[0]?.body, routed_feedback: [{ cell: 'gone', ticks: 2 }] };
    page();
    await screen.findByText('Single');
    await userEvent.click(layersButton('Single'));
    await screen.findByLabelText('Routed cell scaling');
    expect(screen.getByRole('button', { name: 'Save' })).toBeDisabled();
    expect(screen.getByRole('alert')).toHaveTextContent(/feedback/i);
  });

  it('enables routed box sampling independently of overlays with a conditional save', async () => {
    page();
    await screen.findByText('Single');
    await userEvent.click(layersButton('Single'));
    const sampling = await screen.findByLabelText('Routed cell scaling');
    expect(sampling).toHaveValue('reference');
    await userEvent.selectOptions(sampling, 'box');
    await userEvent.click(screen.getByRole('button', { name: 'Clean (no overlays)' }));
    await userEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => { expect(putBodies).toHaveLength(1); });
    expect(putIfMatches[0]).toBe('v1');
    expect(putBodies[0]?.body).toMatchObject({ routed_sampling: 'box', overlays: { labels: false } });
  });

  it('loads the latest routed sampling choice and can restore reference scaling', async () => {
    getBodyOverride = { ...layouts[0]?.body, routed_sampling: 'box' };
    page();
    await screen.findByText('Single');
    await userEvent.click(layersButton('Single'));
    const sampling = await screen.findByLabelText('Routed cell scaling');
    expect(sampling).toHaveValue('box');
    await userEvent.selectOptions(sampling, 'reference');
    await userEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => { expect(putBodies).toHaveLength(1); });
    expect(putBodies[0]?.body).toEqual(layouts[0]?.body);
  });

  it('shows "All" for a layout with no overlays key (every layer at its default)', async () => {
    page();
    await screen.findByText('Single');
    const row = screen.getByText('Single').closest('tr');
    expect(row).not.toBeNull();
    // The engine default is 5-of-6 (safe_area off), not "All" — labels/
    // meters/flags/tally/clock on, safe_area off.
    expect(within(row as HTMLElement).getByText('5 of 6')).toBeInTheDocument();
  });

  it('opens the Layers dialog with the accessible title/description and six controls', async () => {
    page();
    await screen.findByText('Single');
    await userEvent.click(layersButton('Single'));
    const dialog = await screen.findByRole('dialog');
    expect(within(dialog).getByText('Layers')).toBeInTheDocument();
    expect(within(dialog).getByLabelText('Source names')).toBeInTheDocument();
    expect(within(dialog).getByLabelText('Audio meters')).toBeInTheDocument();
    expect(within(dialog).getByLabelText('State & fault flags')).toBeInTheDocument();
    expect(within(dialog).getByLabelText('Tally borders')).toBeInTheDocument();
    expect(within(dialog).getByLabelText('Clock')).toBeInTheDocument();
    expect(within(dialog).getByLabelText('Safe-area markers')).toBeInTheDocument();
    const metersCheckbox = within(dialog).getByLabelText('Audio meters');
    expect(metersCheckbox).toHaveProperty('checked', true);
    const safeAreaCheckbox = within(dialog).getByLabelText('Safe-area markers');
    expect(safeAreaCheckbox).toHaveProperty('checked', false);
  });

  it('toggling meters off and saving sends overlays {..., meters:false} with every other key unchanged', async () => {
    page();
    await screen.findByText('Single');
    await userEvent.click(layersButton('Single'));
    const dialog = await screen.findByRole('dialog');
    await userEvent.click(within(dialog).getByLabelText('Audio meters'));
    await userEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    await waitFor(() => { expect(putBodies).toHaveLength(1); });
    // Review finding #1: Save must send the If-Match of the dialog's OWN
    // fresh read (the mocked GET's ETag "v1"), not a list-derived/cached one.
    expect(putIfMatches[0]).toBe('v1');
    const sent = putBodies[0];
    expect(sent?.name).toBe('Single');
    const body = sent?.body as Record<string, unknown>;
    expect(body.overlays).toEqual({
      labels: true,
      meters: false,
      flags: true,
      tally: true,
      clock: true,
      safe_area: false,
    });
    expect(body.canvas).toEqual(canvas);
    expect(body.layout).toEqual({ kind: 'absolute' });
    expect(body.cells).toEqual(layouts[0]?.body.cells);
  });

  it('"Clean (no overlays)" sets every layer off and saves all-false', async () => {
    page();
    await screen.findByText('Single');
    await userEvent.click(layersButton('Single'));
    const dialog = await screen.findByRole('dialog');
    await userEvent.click(within(dialog).getByRole('button', { name: 'Clean (no overlays)' }));
    await userEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    await waitFor(() => { expect(putBodies).toHaveLength(1); });
    const body = putBodies[0]?.body as Record<string, unknown>;
    expect(body.overlays).toEqual({
      labels: false,
      meters: false,
      flags: false,
      tally: false,
      clock: false,
      safe_area: false,
    });
  });

  it('"Reset to defaults" after toggling clears the overlays key entirely (byte-stable default)', async () => {
    page();
    await screen.findByText('Single');
    await userEvent.click(layersButton('Single'));
    const dialog = await screen.findByRole('dialog');
    await userEvent.click(within(dialog).getByLabelText('Audio meters'));
    await userEvent.click(within(dialog).getByRole('button', { name: 'Reset to defaults' }));
    await userEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    await waitFor(() => { expect(putBodies).toHaveLength(1); });
    const body = putBodies[0]?.body as Record<string, unknown>;
    expect('overlays' in body).toBe(false);
  });

  it('a 403 routed-layout failure on save shows a readable message, not a generic error', async () => {
    putStatus = 403;
    page();
    await screen.findByText('Single');
    await userEvent.click(layersButton('Single'));
    const dialog = await screen.findByRole('dialog');
    await userEvent.click(within(dialog).getByLabelText('Audio meters'));
    await userEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    const title = await screen.findByText('Could not save layers: this layout is routed');
    const toast = title.closest('li') ?? document.body;
    expect(within(toast).getByText(/routed-layout:/).textContent).toContain(
      'needs Write on every output it feeds',
    );
  });

  it('is disabled while saving', async () => {
    page();
    await screen.findByText('Single');
    await userEvent.click(layersButton('Single'));
    const dialog = await screen.findByRole('dialog');
    // Wait for the dialog's own fresh GET to resolve (enables Save) before
    // clicking, so the click is on the loaded form, not the loading state.
    await waitFor(() => { expect(within(dialog).getByLabelText('Audio meters')).toBeInTheDocument(); });
    const saveBtn = within(dialog).getByRole('button', { name: 'Save' });
    await userEvent.click(saveBtn);
    // Immediately after the click the mutation is pending; the Save button
    // (and the checkboxes) must already be disabled.
    expect(saveBtn.hasAttribute('disabled')).toBe(true);
    await waitFor(() => { expect(putBodies).toHaveLength(1); });
  });

  // Review finding #1 (HIGH, LayoutsPage.tsx:507-511): the dialog must base
  // its edit on a FRESH single-layout read (its own ETag), not the
  // list-derived row, and send exactly that ETag as If-Match.
  describe('finding #1 — fresh read + If-Match, 412 on a concurrent save', () => {
    it('saves the freshly-read body plus the overlays edit, not the list body', async () => {
      // The fresh single-layout read differs from the list row (an editor
      // save could have landed between the list fetch and opening Layers):
      // an extra cell AND a different operator_note root key.
      getBodyOverride = {
        operator_note: 'from the fresh read, not the list',
        canvas,
        layout: { kind: 'absolute' },
        cells: [cell('pgm', 0, 1, 'cam-1'), cell('extra', 0.5, 0.5, 'cam-9')],
      };
      page();
      await screen.findByText('Single');
      await userEvent.click(layersButton('Single'));
      const dialog = await screen.findByRole('dialog');
      await waitFor(() => { expect(within(dialog).getByLabelText('Audio meters')).toBeInTheDocument(); });
      await userEvent.click(within(dialog).getByLabelText('Audio meters'));
      await userEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
      await waitFor(() => { expect(putBodies).toHaveLength(1); });
      const body = putBodies[0]?.body as Record<string, unknown>;
      expect(body.operator_note).toBe('from the fresh read, not the list');
      expect(body.cells).toEqual(getBodyOverride.cells);
      expect(body.overlays).toEqual({
        labels: true,
        meters: false,
        flags: true,
        tally: true,
        clock: true,
        safe_area: false,
      });
    });

    it('sends the If-Match of the fresh read, never a stale list/cached ETag', async () => {
      getEtag = 'fresh-etag-77';
      page();
      await screen.findByText('Single');
      await userEvent.click(layersButton('Single'));
      const dialog = await screen.findByRole('dialog');
      await waitFor(() => { expect(within(dialog).getByLabelText('Audio meters')).toBeInTheDocument(); });
      // Exactly one GET of the single layout happened for this open session
      // (the dialog's own fresh read — not reused from any other source).
      expect(getCallCount).toBe(1);
      await userEvent.click(within(dialog).getByLabelText('Audio meters'));
      await userEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
      await waitFor(() => { expect(putBodies).toHaveLength(1); });
      expect(putIfMatches[0]).toBe('fresh-etag-77');
    });

    it.each([
      ['absent', undefined],
      ['empty', ''],
      ['whitespace', '   '],
    ])('fails closed when the fresh read\'s ETag is %s: no Save, no PUT', async (_kind, tag) => {
      getEtag = tag;
      page();
      await screen.findByText('Single');
      await userEvent.click(layersButton('Single'));
      const dialog = await screen.findByRole('dialog');
      await within(dialog).findByText(/Could not load this layout/);
      expect(within(dialog).queryByLabelText('Audio meters')).toBeNull();
      const saveBtn = within(dialog).queryByRole('button', { name: 'Save' });
      if (saveBtn !== null) {
        expect(saveBtn.hasAttribute('disabled')).toBe(true);
        await userEvent.click(saveBtn).catch(() => undefined);
      }
      expect(putBodies).toHaveLength(0);
    });

    it('a 412 shows a clear "this layout changed" message, makes no second PUT, and never replays the stale body', async () => {
      putStatus = 412;
      page();
      await screen.findByText('Single');
      await userEvent.click(layersButton('Single'));
      const dialog = await screen.findByRole('dialog');
      await waitFor(() => { expect(within(dialog).getByLabelText('Audio meters')).toBeInTheDocument(); });
      await userEvent.click(within(dialog).getByLabelText('Audio meters'));
      await userEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
      await waitFor(() => { expect(putBodies).toHaveLength(1); });
      const conflict = await within(dialog).findByTestId('layers-conflict');
      expect(conflict.textContent).toContain('This layout changed elsewhere');
      // Save is disabled once a conflict is shown — there must be no way to
      // trigger a second PUT that would replay the (now stale) body.
      const saveBtn = within(dialog).getByRole('button', { name: 'Save' });
      expect(saveBtn.hasAttribute('disabled')).toBe(true);
      await userEvent.click(saveBtn).catch(() => undefined);
      expect(putBodies).toHaveLength(1);
    });
  });

  // Review finding #2 (MEDIUM, LayoutsPage.tsx:268-272): Cancel/Escape then
  // reopening the SAME layout must never resume a discarded draft, and a
  // reopen must reflect a persisted change made in between.
  describe('finding #2 — the draft resets on every closed→open session', () => {
    it('cancelling a toggle then reopening shows the persisted (unmodified) values', async () => {
      page();
      await screen.findByText('Single');
      await userEvent.click(layersButton('Single'));
      let dialog = await screen.findByRole('dialog');
      await waitFor(() => { expect(within(dialog).getByLabelText('Audio meters')).toBeInTheDocument(); });
      await userEvent.click(within(dialog).getByLabelText('Audio meters'));
      expect(within(dialog).getByLabelText('Audio meters')).toHaveProperty('checked', false);
      await userEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
      await waitFor(() => { expect(screen.queryByRole('dialog')).toBeNull(); });

      await userEvent.click(layersButton('Single'));
      dialog = await screen.findByRole('dialog');
      await waitFor(() => { expect(within(dialog).getByLabelText('Audio meters')).toHaveProperty('checked', true); });
      // No PUT was ever sent for the cancelled edit.
      expect(putBodies).toHaveLength(0);
    });

    it('reopening after a persisted change (elsewhere) shows the new values, not the stale draft', async () => {
      page();
      await screen.findByText('Single');
      await userEvent.click(layersButton('Single'));
      let dialog = await screen.findByRole('dialog');
      await waitFor(() => { expect(within(dialog).getByLabelText('Audio meters')).toBeInTheDocument(); });
      await userEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }));
      await waitFor(() => { expect(screen.queryByRole('dialog')).toBeNull(); });

      // Simulate a persisted change made elsewhere (another editor, or this
      // same save) between the two opens: the next fresh read reports
      // meters already off.
      getBodyOverride = { canvas, layout: { kind: 'absolute' }, cells: layouts[0]?.body.cells, overlays: { labels: true, meters: false, flags: true, tally: true, clock: true, safe_area: false } };

      await userEvent.click(layersButton('Single'));
      dialog = await screen.findByRole('dialog');
      await waitFor(() => { expect(within(dialog).getByLabelText('Audio meters')).toHaveProperty('checked', false); });
    });
  });
});
