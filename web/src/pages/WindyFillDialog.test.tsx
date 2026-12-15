// WindyFillDialog — the "Fill from web…" VT-fill dialog.
//
// Covers: the terms checkbox gates submit; a capture_available=false server
// disables the whole dialog with an honest message; the happy path
// capture -> succeeded -> artifact load -> committed, with every HTTP call
// going through a real MSW handler (never a fixture-only shortcut); and a
// capture failure surfaces the problem-detail text.
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { http, HttpResponse } from 'msw';
import { setupServer } from 'msw/node';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { i18n } from '@lingui/core';
import { I18nProvider } from '@lingui/react';

import { WindyFillDialog } from './WindyFillDialog';

vi.mock('./WindyStudioMap', () => ({ WindyStudioMap: () => <div aria-label="Geographic framing map" /> }));

const preview = (id: number) => ({ job_id: id, fill_id: 'vt-vt-1-windy', frames: [{ image_base64: '/9j/first', duration_ms: 200 }, { image_base64: '/9j/second', duration_ms: 1000 }] });
async function confirmCue(): Promise<void> {
  await screen.findByRole('img', { name: /captured windy frame/i });
  await userEvent.click(screen.getByRole('button', { name: /Review these captured frames/i }));
  await userEvent.click(screen.getByRole('button', { name: /load & cue/i }));
  await userEvent.click(screen.getByRole('button', { name: /confirm load & cue/i }));
}
import type { MediaPlayer } from '../api/media-playersQueries';
import { messages } from '../locales/en/messages';

i18n.load('en', messages);
i18n.activate('en');

const PLAYER: MediaPlayer = {
  id: 'vt-1',
  name: 'VT 1',
  body: { id: 'vt-1' },
};

function renderDialog(player: MediaPlayer | null = PLAYER): {
  readonly client: QueryClient;
  readonly unmount: () => void;
} {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  });
  const {unmount} = render(
    <QueryClientProvider client={client}>
      <I18nProvider i18n={i18n}>
        <WindyFillDialog player={player} onOpenChange={(): void => undefined} />
      </I18nProvider>
    </QueryClientProvider>,
  );
  return { client, unmount };
}

const server = setupServer(
  http.get('*/api/v1/media/fills/*/refresh', () => new HttpResponse(null, { status: 404 })),
  http.get('*/api/v1/media/captures/:id/preview', ({ params }) => HttpResponse.json(preview(Number(params.id)))),
);

beforeAll(() => {
  server.listen();
});
afterEach(() => {
  server.resetHandlers();
  try {
    window.localStorage.clear();
    window.sessionStorage.clear();
  } catch {
    // Not available in this jsdom configuration; the dialog's own
    // load/saveDraft already degrade gracefully (try/catch) when absent.
  }
});
afterAll(() => {
  server.close();
});

function capabilitiesHandler(
  overrides: Partial<{
    capture_available: boolean;
    premium_available: boolean;
    url_fetch_available: boolean;
  }> = {},
) {
  return http.get('*/api/v1/media/captures/capabilities', () =>
    HttpResponse.json({
      capture_available: true,
      premium_available: false,
      url_fetch_available: false,
      ...overrides,
    }));
}

describe('WindyFillDialog', () => {
  it('saves a local draft per player without capture, terms, or an immediate load', async () => {
    server.use(capabilitiesHandler());
    const first = renderDialog();
    await userEvent.selectOptions(screen.getByLabelText(/City preset/i), 'London, UK');
    await userEvent.click(screen.getByRole('button',{name:/Save local draft/i}));
    expect(screen.getByText(/Draft saved/i)).toBeVisible();
    first.unmount();
    const second=renderDialog();
    expect(screen.getByLabelText(/Latitude/)).toHaveValue(51.51);
    expect(screen.getByLabelText(/accept the/i)).not.toBeChecked();
    second.unmount();
    renderDialog({...PLAYER,id:'vt-2'});
    expect(screen.getByLabelText(/Latitude/)).toHaveValue(-33.87);
  });

  it('saves the edited schedule only after confirmation without submitting a capture or load', async () => {
    const writes:string[]=[];
    server.use(capabilitiesHandler(),http.put('*/api/v1/media/fills/:id/refresh',async({request})=>{
      const body=await request.json();expect(body).toMatchObject({minutes:5,then:'cue',start_now:false,capture:{target_player:'vt-1',view:{lat:51.51}}});
      writes.push('schedule');return HttpResponse.json({fill_id:'vt-vt-1-windy',player:'vt-1',minutes:5,source:'api',phase:'idle',then:'cue',in_flight:false,persistent:true});
    }),http.post('*/api/v1/media/*',()=>{writes.push('unexpected');return HttpResponse.error();}));
    renderDialog();
    await userEvent.selectOptions(screen.getByLabelText(/City preset/i),'London, UK');
    await userEvent.selectOptions(screen.getByLabelText(/^Refresh schedule$/i),'replace');
    const save=screen.getByRole('button',{name:/Save schedule/i});expect(save).toBeDisabled();
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(save);expect(writes).toEqual([]);
    await userEvent.click(screen.getByRole('button',{name:'Confirm schedule'}));
    await waitFor(()=>{expect(writes).toEqual(['schedule']);});
    expect(await screen.findByText(/Schedule saved/)).toBeVisible();
  });

  it('warns when the previous radar is stale and shows the renderer failure', async () => {
    server.use(capabilitiesHandler(),http.get('*/api/v1/media/fills/:id/refresh',()=>HttpResponse.json({fill_id:'vt-vt-1-windy',player:'vt-1',source:'api',minutes:5,then:'resume',phase:'idle',persistent:true,in_flight:false,last_error:'capture failed: windy_map_unavailable',consecutive_failures:143,last_success_at:'2026-12-14T11:08:47Z'})),http.post('*/api/v1/media/captures',()=>HttpResponse.json({job_id:3801},{status:202})),http.get('*/api/v1/media/captures/3801',()=>HttpResponse.json({job_id:3801,fill_id:'vt-vt-1-windy',state:'failed',failure:'windy_map_unavailable'})));
    renderDialog();
    expect(await screen.findByText(/previous clip may be stale/i)).toHaveTextContent('2026-12-14 11:08:47 UTC');
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button',{name:'Capture new preview'}));
    await waitFor(()=>{expect(screen.getByRole('button',{name:/Load & play/i})).toHaveAccessibleDescription(/Windy map did not finish loading/i);});
    expect(screen.getByRole('button',{name:/Load & play/i})).toBeDisabled();
  });
  it('shows storage exhaustion beside the blocked VT actions and permits another attempt', async () => {
    server.use(capabilitiesHandler(),http.post('*/api/v1/media/captures',()=>HttpResponse.json({job_id:3517},{status:202})),http.get('*/api/v1/media/captures/3517',()=>HttpResponse.json({job_id:3517,fill_id:'vt-vt-1-windy',state:'failed',failure:'storage_full'})));
    renderDialog();await waitFor(()=>{expect(screen.getByLabelText(/accept the/i)).toBeEnabled();});
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button',{name:'Capture new preview'}));
    expect(await screen.findByText(/Capture storage is full/i)).toBeVisible();
    expect(screen.getByRole('button',{name:/Load & cue/i})).toHaveAccessibleDescription(/storage is full/i);
    expect(screen.getByRole('button',{name:'Capture new preview'})).toBeEnabled();
  });

  it('disables the dialog with a clear message when capture is not provisioned', async () => {
    server.use(capabilitiesHandler({ capture_available: false }));
    renderDialog();

    await waitFor(() => {
      expect(
        screen.getByText(/Web capture is not provisioned on this server/i),
      ).toBeInTheDocument();
    });

    const captureButton = screen.getByRole('button', { name: 'Capture new preview' });
    expect(captureButton).toBeDisabled();
    // The terms checkbox and fields are inside the disabled fieldset.
    expect(screen.getByLabelText(/accept the/i)).toBeDisabled();
  });

  it('keeps custom timing open through incomplete and valid frame durations', async () => {
    server.use(capabilitiesHandler());
    renderDialog();
    await waitFor(() => { expect(screen.getByLabelText(/accept the/i)).toBeEnabled(); });
    await userEvent.click(screen.getByRole('button', { name: /Custom timing/ }));
    const input = screen.getByLabelText(/frame duration/i);
    await userEvent.clear(input);
    await userEvent.type(input, '1500');
    expect(screen.getByRole('button', { name: /Custom timing/ })).toHaveAttribute('aria-expanded', 'true');
    expect(input).toHaveValue(1500);
  });

  it('shows the rounded loop estimate and changes radar speed without changing the hold', async () => {
    server.use(capabilitiesHandler());
    renderDialog();
    await waitFor(() => { expect(screen.getByLabelText(/accept the/i)).toBeEnabled(); });
    expect(screen.getByText(/3\.40 s.*per loop/)).toBeVisible();
    await userEvent.click(screen.getByRole('button', { name: /Custom timing/ }));
    await userEvent.click(screen.getByRole('button', { name: '100 ms' }));
    expect(screen.getByLabelText(/frame duration/i)).toHaveValue(100);
    expect(screen.getByLabelText(/end hold/i)).toHaveValue(1000);
    expect(screen.getByText(/2\.20 s.*per loop/)).toBeVisible();
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.clear(screen.getByLabelText(/max steps/i));
    expect(screen.getByRole('button', { name: 'Capture new preview' })).toBeDisabled();
  });

  it('keeps Capture disabled until the terms checkbox is ticked', async () => {
    server.use(capabilitiesHandler());
    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });

    const captureButton = screen.getByRole('button', { name: 'Capture new preview' });
    expect(captureButton).toBeDisabled();

    const terms = screen.getByLabelText(/accept the/i);
    await userEvent.click(terms);

    expect(captureButton).toBeEnabled();
  });

  it.each([
    ['Weather radar','',120,60,'radar','steps'],['Satellite','',120,0,'satellite','steps'],
    ['Temperature','gfs',0,1440,'temp','steps'],['Wind','bomAccessSy',0,720,'wind','steps'],
    ['Rain accumulation','ecmwf',0,720,'rainAccu','realtime'],['UV Index','cams',0,1440,'uvindex','steps'],
  ] as const)('sends the exact weather window for %s independent of playback',async(name,model,history,forecast,overlay,capture)=>{
    let payload:unknown;
    server.use(capabilitiesHandler({premium_available:true}),http.post('*/api/v1/media/captures',async({request})=>{payload=await request.json();return HttpResponse.json({job_id:25},{status:202});}),http.get('*/api/v1/media/captures/25',()=>HttpResponse.json({job_id:25,fill_id:'vt-vt-1-windy',state:'queued'})));
    renderDialog();await userEvent.click(screen.getByRole('button',{name:/Browse layers/i}));
    await userEvent.click(screen.getByRole('button',{name}));
    if(model)await userEvent.selectOptions(screen.getByLabelText('Forecast model'),model);
    if(history)await userEvent.click(screen.getByRole('button',{name:'History 2 h'}));
    if(forecast)await userEvent.click(screen.getByRole('button',{name:`Forecast ${String(forecast/60)} h`}));
    if(capture==='steps')await userEvent.click(screen.getByRole('button',{name:'600 ms'}));
    await userEvent.click(screen.getByLabelText(/accept the/i));await userEvent.click(screen.getByRole('button',{name:'Capture new preview'}));
    await waitFor(()=>{expect(payload).toMatchObject({view:{overlay,capture,history_minutes:history,forecast_minutes:forecast,...(model?{model}:{}),...(capture==='steps'?{frame_ms:600}:{})}});});
  });

  it('exposes schedule editing without needing to find the replacement dropdown',async()=>{
    server.use(capabilitiesHandler());renderDialog();await userEvent.click(await screen.findByRole('button',{name:/Set up schedule/i}));
    expect(screen.getByLabelText(/Refresh every/)).toBeVisible();
    expect(screen.getByRole('button',{name:/Save schedule/})).toBeDisabled();
  });

  it('reopens, renames, duplicates and removes saved sessions without transmitting a command',async()=>{
    const writes:string[]=[];
    server.use(capabilitiesHandler(),http.all('*/api/v1/media/*',({request})=>{if(request.method!=='GET')writes.push(request.method);return new HttpResponse(null,{status:404});}));
    const first=renderDialog();const btn=(name: string|RegExp)=>screen.getByRole('button',{name});
    await userEvent.type(screen.getByLabelText('Session name'),'Local radar');
    await userEvent.click(btn('History 2 h'));await userEvent.click(btn('Save session'));first.unmount();renderDialog();
    await userEvent.click(btn(/Saved sessions/));await userEvent.click(btn(/Local radar/));expect(btn('History 2 h')).toHaveAttribute('aria-pressed','true');
    const name=screen.getByLabelText('Session name');await userEvent.clear(name);await userEvent.type(name,'Morning radar');await userEvent.click(btn('Save session'));
    await userEvent.click(btn('Duplicate'));await userEvent.click(btn('Save session'));await userEvent.click(btn(/Saved sessions/));
    expect(btn(/Morning radar copy/)).toBeVisible();expect(screen.queryByRole('button',{name:/Local radar/})).toBeNull();
    await userEvent.click(screen.getAllByRole('button',{name:/Delete…/})[0]!);await userEvent.click(btn('Confirm delete'));expect(screen.queryByRole('button',{name:/Morning radar copy/})).toBeNull();expect(writes).toEqual([]);
  });

  it('blocks Premium-only history for public jobs and explains how to recover',async()=>{
    server.use(capabilitiesHandler());renderDialog();await waitFor(()=>{expect(screen.getByLabelText(/accept the/i)).toBeEnabled();});
    await userEvent.click(screen.getByLabelText(/accept the/i));await userEvent.click(screen.getByRole('button',{name:'History 2 h'}));
    expect(screen.getByRole('button',{name:'Capture new preview'})).toBeDisabled();expect(screen.getByText(/History beyond 1 hour/)).toBeVisible();
    await userEvent.click(screen.getByRole('button',{name:'History 1 h'}));expect(screen.getByRole('button',{name:'Capture new preview'})).toBeEnabled();
  });
  it('sends steps-mode defaults for the default radar overlay', async () => {
    let capturedView: Record<string, unknown> | undefined;
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', async ({ request }) => {
        const body = (await request.json()) as { view?: Record<string, unknown> };
        capturedView = body.view;
        return HttpResponse.json({ job_id: 1, status_url: '/api/v1/media/captures/1' }, { status: 202 });
      }),
      http.get('*/api/v1/media/captures/1', () =>
        HttpResponse.json({ job_id: 1, fill_id: 'vt-vt-1-windy', state: 'queued' })),
    );

    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));

    await waitFor(() => {
      expect(capturedView).toBeDefined();
    });
    expect(capturedView).toMatchObject({
      overlay: 'radar', history_minutes:60,forecast_minutes:0,
      capture: 'steps',
      timing: 'equal',
      frame_ms: 200,
      end_hold_ms: 1000,
      max_steps: 12,
    });
  });

  it('sends realtime capture with no step fields when Wind is set to Now', async () => {
    let capturedView: Record<string, unknown> | undefined;
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', async ({ request }) => {
        const body = (await request.json()) as { view?: Record<string, unknown> };
        capturedView = body.view;
        return HttpResponse.json({ job_id: 2, status_url: '/api/v1/media/captures/2' }, { status: 202 });
      }),
      http.get('*/api/v1/media/captures/2', () =>
        HttpResponse.json({ job_id: 2, fill_id: 'vt-vt-1-windy', state: 'queued' })),
    );

    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });

    await userEvent.click(screen.getByRole('button',{name:/Browse layers/i}));
    await userEvent.click(screen.getByRole('button', { name: 'Wind' }));

    await userEvent.click(screen.getByRole('button',{name:'Now'}));
    expect(screen.queryByLabelText(/timing/i)).not.toBeInTheDocument();
    expect(screen.queryByLabelText(/frame duration/i)).not.toBeInTheDocument();
    expect(screen.getByText(/Current model frame/i)).toBeInTheDocument();

    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));

    await waitFor(() => {
      expect(capturedView).toBeDefined();
    });
    expect(capturedView).toMatchObject({ overlay: 'wind', capture: 'realtime' });
    expect(capturedView).not.toHaveProperty('timing');
    expect(capturedView).not.toHaveProperty('frame_ms');
    expect(capturedView).not.toHaveProperty('end_hold_ms');
    expect(capturedView).not.toHaveProperty('max_steps');
  });

  it('disables submit with an inline error when steps-mode exceeds the server frame cap', async () => {
    server.use(capabilitiesHandler());
    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));

    const captureButton = screen.getByRole('button', { name: 'Capture new preview' });
    expect(captureButton).toBeEnabled();

    if (!screen.queryByLabelText(/max steps/i)) await userEvent.click(screen.getByRole('button', { name: /Custom timing/ }));
    const maxSteps = screen.getByLabelText(/max steps/i);
    await userEvent.clear(maxSteps);
    await userEvent.type(maxSteps, '48');

    const frameMs = screen.getByLabelText(/frame duration/i);
    await userEvent.clear(frameMs);
    await userEvent.type(frameMs, '5000');

    await waitFor(() => {
      expect(screen.getByText(/above the server's cap of 600/i)).toBeInTheDocument();
    });
    expect(captureButton).toBeDisabled();

    // Finding 5: the contributing step-loop inputs are marked invalid and
    // described by the SAME stable error id while the cap is exceeded.
    const errorId = screen.getByText(/above the server's cap of 600/i).id;
    expect(errorId).toBeTruthy();
    for (const field of [
      screen.getByLabelText(/^fps$/i),
      frameMs,
      screen.getByLabelText(/end hold/i),
      maxSteps,
    ]) {
      expect(field).toHaveAttribute('aria-invalid', 'true');
      expect(field.getAttribute('aria-describedby')).toBe(errorId);
    }
  });

  it('frame-cap boundary: fps=1, frame_ms=100, max_steps=12, hold=0 -> exactly 12 frames (allowed)', async () => {
    server.use(capabilitiesHandler());
    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));

    await userEvent.click(screen.getByRole('button', { name: /Custom timing/ }));
    const fps = screen.getByLabelText(/^fps$/i);
    await userEvent.clear(fps);
    await userEvent.type(fps, '1');

    const frameMs = screen.getByLabelText(/frame duration/i);
    await userEvent.clear(frameMs);
    await userEvent.type(frameMs, '100');

    const endHoldMs = screen.getByLabelText(/end hold/i);
    await userEvent.clear(endHoldMs);
    await userEvent.type(endHoldMs, '0');

    if (!screen.queryByLabelText(/max steps/i)) await userEvent.click(screen.getByRole('button', { name: /Custom timing/ }));
    const maxSteps = screen.getByLabelText(/max steps/i);
    await userEvent.clear(maxSteps);
    await userEvent.type(maxSteps, '12');

    // framesAt(100, 1) = floor((100*1+500)/1000) = 0, so max(1, 0) = 1 per
    // step; 12 steps * 1 + framesAt(0, 1) = 12 + 0 = 12 total.
    await waitFor(() => {
      expect(screen.getByText(/12 steps.*per loop/)).toBeInTheDocument();
    });
    expect(screen.getByRole('button', { name: 'Capture new preview' })).toBeEnabled();
  });

  it('frame-cap boundary: exactly 600 nominal frames is allowed, 601 is blocked', async () => {
    server.use(capabilitiesHandler());
    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));

    // fps=10, frame_ms=1500 -> framesAt(1500,10) = floor((15000+500)/1000)
    // = 15 frames/step; max_steps=40 (within the 2-48 UI range);
    // end_hold_ms=0 -> 0 hold frames. Nominal total: 40*15+0 = 600 — the
    // cap, exactly allowed.
    await userEvent.click(screen.getByRole('button', { name: /Custom timing/ }));
    const fps = screen.getByLabelText(/^fps$/i);
    await userEvent.clear(fps);
    await userEvent.type(fps, '10');

    const frameMs = screen.getByLabelText(/frame duration/i);
    await userEvent.clear(frameMs);
    await userEvent.type(frameMs, '1500');

    const endHoldMs = screen.getByLabelText(/end hold/i);
    await userEvent.clear(endHoldMs);
    await userEvent.type(endHoldMs, '0');

    if (!screen.queryByLabelText(/max steps/i)) await userEvent.click(screen.getByRole('button', { name: /Custom timing/ }));
    const maxSteps = screen.getByLabelText(/max steps/i);
    await userEvent.clear(maxSteps);
    await userEvent.type(maxSteps, '40');

    await waitFor(() => {
      expect(screen.getByText(/40 steps.*per loop/)).toBeInTheDocument();
    });
    expect(screen.getByRole('button', { name: 'Capture new preview' })).toBeEnabled();

    // Add one hold frame (end_hold_ms=50 -> framesAt(50,10) =
    // floor((500+500)/1000) = 1) to push the nominal total to 601 — one
    // over the cap, blocked.
    await userEvent.clear(endHoldMs);
    await userEvent.type(endHoldMs, '50');

    await waitFor(() => {
      expect(screen.getByText(/above the server's cap of 600/i)).toBeInTheDocument();
    });
    expect(screen.getByRole('button', { name: 'Capture new preview' })).toBeDisabled();
  });

  it('runs the happy path: capture -> succeeded -> artifact load -> completed', async () => {
    let createCalls = 0;
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', ({ request }) => {
        createCalls += 1;
        expect(request.headers.get('idempotency-key')).toBeTruthy();
        return HttpResponse.json({ job_id: 42, status_url: '/api/v1/media/captures/42' }, { status: 202 });
      }),
      http.get('*/api/v1/media/captures/42', () =>
        HttpResponse.json({
          job_id: 42,
          fill_id: 'vt-vt-1-windy',
          state: 'succeeded',
          artifact_id: 'art-1',
        })),
      http.post('*/api/v1/media/players/vt-1/load', async ({ request }) => {
        expect(request.headers.get('idempotency-key')).toBeTruthy();
        const body: unknown = await request.json();
        expect(body).toMatchObject({
          artifactRef: { captureJobId: 42, artifactId: 'art-1' },
        });
        return HttpResponse.json({ operation: 7, state: 'pending' }, { status: 202 });
      }),
      http.get('*/api/v1/media/players/vt-1/load-operations/7', () =>
        // The real terminal success state this provider reports is
        // `completed` — never the fabricated `committed`
        // (`crates/multiview-cli/src/player/provider.rs::classify`).
        HttpResponse.json({
          operation: 7,
          state: 'completed',
          native: {
            cadence_num: 25,
            cadence_den: 1,
            duration_frames: 60,
            duration_ns: 2_400_000_000,
            generation: 1,
            has_audio: false,
            height: 1080,
            operation: 7,
            source_id: 'src-1',
            timeline_ns: 0,
            width: 1920,
          },
        })),
    );

    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });

    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await confirmCue();

    expect(createCalls).toBe(1);

    await waitFor(() => {
      expect(screen.getAllByRole('status').some((node) => /succeeded/i.test(node.textContent))).toBe(true);
    });

    await waitFor(() => {
      expect(screen.getByText(/completed/i)).toBeInTheDocument();
    });

    // The native ack (geometry + audio presence) is shown once completed.
    expect(screen.getByText(/60 frames/)).toBeInTheDocument();
    expect(screen.getByText(/60 frames/)).toBeInTheDocument();

    expect(screen.getByRole('button', { name: 'Capture new preview' })).toBeInTheDocument();
  });

  it('shows the terminal superseded load state with no spinner', async () => {
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () =>
        HttpResponse.json({ job_id: 50, status_url: '/api/v1/media/captures/50' }, { status: 202 })),
      http.get('*/api/v1/media/captures/50', () =>
        HttpResponse.json({ job_id: 50, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-50' })),
      http.post('*/api/v1/media/players/vt-1/load', () =>
        HttpResponse.json({ operation: 9, state: 'pending' }, { status: 202 })),
      http.get('*/api/v1/media/players/vt-1/load-operations/9', () =>
        HttpResponse.json({ operation: 9, state: 'superseded', native: null })),
    );

    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await confirmCue();

    await waitFor(() => {
      expect(screen.getByText(/superseded/i)).toBeInTheDocument();
    });
    // Terminal: no spinner (`animate-spin`) anywhere in the load status row.
    expect(document.querySelector('.animate-spin')).not.toBeInTheDocument();
  });

  it('shows the terminal failed load state with no spinner', async () => {
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () =>
        HttpResponse.json({ job_id: 51, status_url: '/api/v1/media/captures/51' }, { status: 202 })),
      http.get('*/api/v1/media/captures/51', () =>
        HttpResponse.json({ job_id: 51, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-51' })),
      http.post('*/api/v1/media/players/vt-1/load', () =>
        HttpResponse.json({ operation: 10, state: 'pending' }, { status: 202 })),
      http.get('*/api/v1/media/players/vt-1/load-operations/10', () =>
        HttpResponse.json({ operation: 10, state: 'failed', native: null })),
    );

    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await confirmCue();

    await waitFor(() => {
      expect(screen.getAllByRole('status').some((node) => /Load accepted.*failed/i.test(node.textContent))).toBe(true);
    });
    expect(document.querySelector('.animate-spin')).not.toBeInTheDocument();
  });

  it('shows the typed failure reason and detail of a failed load (issue #474)', async () => {
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () =>
        HttpResponse.json({ job_id: 52, status_url: '/api/v1/media/captures/52' }, { status: 202 })),
      http.get('*/api/v1/media/captures/52', () =>
        HttpResponse.json({ job_id: 52, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-52' })),
      http.post('*/api/v1/media/players/vt-1/load', () =>
        HttpResponse.json({ operation: 11, state: 'pending' }, { status: 202 })),
      http.get('*/api/v1/media/players/vt-1/load-operations/11', () =>
        HttpResponse.json({
          operation: 11,
          state: 'failed',
          native: null,
          reason: 'wrong_cadence',
          detail: 'clip frame rate 25/1 does not match the canvas frame rate 30000/1001',
        })),
    );

    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await confirmCue();

    await waitFor(() => {
      expect(screen.getByTestId('load-failure-reason')).toHaveTextContent(
        /Clip frame rate does not match the canvas.*25\/1 does not match the canvas frame rate 30000\/1001/,
      );
    });
  });

  it('mints a distinct load key per new capture->load cycle, and a retried load reuses its key', async () => {
    const loadKeysByOperation = new Map<number, string>();
    let loadCalls = 0;
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () =>
        HttpResponse.json({ job_id: 60, status_url: '/api/v1/media/captures/60' }, { status: 202 })),
      http.get('*/api/v1/media/captures/60', () =>
        HttpResponse.json({ job_id: 60, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-60' })),
      http.post('*/api/v1/media/players/vt-1/load', ({ request }) => {
        loadCalls += 1;
        const key = request.headers.get('idempotency-key');
        expect(key).toBeTruthy();
        loadKeysByOperation.set(100, key ?? '');
        return HttpResponse.json({ operation: 100, state: 'pending' }, { status: 202 });
      }),
      http.get('*/api/v1/media/players/vt-1/load-operations/100', () =>
        HttpResponse.json({ operation: 100, state: 'completed', native: null })),
    );

    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await confirmCue();
    await waitFor(() => {
      expect(screen.getByText(/completed/i)).toBeInTheDocument();
    });

    expect(loadCalls).toBe(1);
    const firstKey = loadKeysByOperation.get(100);
    expect(firstKey).toBeTruthy();

    // Second full capture -> load cycle (Re-capture): a different job
    // produces a different artifact, so this MUST mint a distinct load key
    // (finding 1), never reuse the first job's key.
    server.use(
      http.post('*/api/v1/media/captures', () =>
        HttpResponse.json({ job_id: 61, status_url: '/api/v1/media/captures/61' }, { status: 202 })),
      http.get('*/api/v1/media/captures/61', () =>
        HttpResponse.json({ job_id: 61, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-61' })),
      http.post('*/api/v1/media/players/vt-1/load', ({ request }) => {
        loadCalls += 1;
        const key = request.headers.get('idempotency-key');
        expect(key).toBeTruthy();
        loadKeysByOperation.set(101, key ?? '');
        return HttpResponse.json({ operation: 101, state: 'pending' }, { status: 202 });
      }),
      http.get('*/api/v1/media/players/vt-1/load-operations/101', () =>
        HttpResponse.json({ operation: 101, state: 'completed', native: null })),
    );

    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await confirmCue();
    await waitFor(() => {
      expect(loadCalls).toBe(2);
    });
    await waitFor(() => {
      expect(screen.getByText(/completed/i)).toBeInTheDocument();
    });

    const secondKey = loadKeysByOperation.get(101);
    expect(secondKey).toBeTruthy();
    expect(secondKey).not.toBe(firstKey);
  });

  it('shows the problem-detail text on a capture create failure', async () => {
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () =>
        HttpResponse.json(
          { status: 422, title: 'Invalid body, terms or missing key', detail: 'current Windy terms acceptance required' },
          { status: 422 },
        )),
    );

    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));

    await waitFor(() => {
      expect(screen.getByText(/current Windy terms acceptance required/i)).toBeInTheDocument();
    });
  });

  it('renders nothing for a null player', () => {
    server.use(capabilitiesHandler());
    const { container } = render(
      <QueryClientProvider client={new QueryClient()}>
        <I18nProvider i18n={i18n}>
          <WindyFillDialog player={null} onOpenChange={(): void => undefined} />
        </I18nProvider>
      </QueryClientProvider>,
    );
    expect(container).toBeEmptyDOMElement();
  });

  it('defaults to the public view and offers Premium only when available', async () => {
    server.use(capabilitiesHandler({ premium_available: true }));
    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/Use Premium authenticated capture/i)).toBeInTheDocument();
    });
  });

  async function submitAndCapture(): Promise<Record<string, unknown> | undefined> {
    let capturedView: Record<string, unknown> | undefined;
    server.use(
      http.post('*/api/v1/media/captures', async ({ request }) => {
        const body = (await request.json()) as { view?: Record<string, unknown> };
        capturedView = body.view;
        return HttpResponse.json({ job_id: 7, status_url: '/api/v1/media/captures/7' }, { status: 202 });
      }),
      http.get('*/api/v1/media/captures/7', () =>
        HttpResponse.json({ job_id: 7, fill_id: 'vt-vt-1-windy', state: 'queued' })),
    );
    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await waitFor(() => {
      expect(capturedView).toBeDefined();
    });
    return capturedView;
  }

  it('"Use Premium" is on by default when Premium is available and submits public:false', async () => {
    server.use(capabilitiesHandler({ premium_available: true }));
    const view = await submitAndCapture();
    expect(screen.getByLabelText(/Use Premium authenticated capture/i)).toBeChecked();
    expect(view).toMatchObject({ public: false });
  });

  it('submits the public view when Premium is not available', async () => {
    server.use(capabilitiesHandler({ premium_available: false }));
    const view = await submitAndCapture();
    expect(view).toMatchObject({ public: true });
  });

  it('an operator can opt out of Premium even when it is available', async () => {
    server.use(capabilitiesHandler({ premium_available: true }));
    let capturedView: Record<string, unknown> | undefined;
    server.use(
      http.post('*/api/v1/media/captures', async ({ request }) => {
        const body = (await request.json()) as { view?: Record<string, unknown> };
        capturedView = body.view;
        return HttpResponse.json({ job_id: 8, status_url: '/api/v1/media/captures/8' }, { status: 202 });
      }),
      http.get('*/api/v1/media/captures/8', () =>
        HttpResponse.json({ job_id: 8, fill_id: 'vt-vt-1-windy', state: 'queued' })),
    );
    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/Use Premium/i)).toBeChecked();
    });
    await userEvent.click(screen.getByLabelText(/Use Premium/i));
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await waitFor(() => {
      expect(capturedView).toMatchObject({ public: true });
    });
  });

  it('omits the Premium option when the server does not support it', async () => {
    server.use(capabilitiesHandler({ premium_available: false }));
    renderDialog();

    await waitFor(() => {
      expect(screen.getByRole('button', { name: 'Capture new preview' })).toBeInTheDocument();
    });
    expect(screen.queryByLabelText(/Use Premium authenticated capture/i)).not.toBeInTheDocument();
    expect(screen.getByText(/Premium is not configured/i)).toBeInTheDocument();
  });

  it('a lost capture-create response (network error) offers "Retry same request", which resends the SAME key+body', async () => {
    let postCalls = 0;
    const keysSeen: (string | null)[] = [];
    const bodiesSeen: unknown[] = [];
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', async ({ request }) => {
        postCalls += 1;
        keysSeen.push(request.headers.get('idempotency-key'));
        bodiesSeen.push(await request.json());
        if (postCalls === 1) {
          // Simulate a lost response: the POST may have been admitted
          // server-side, but this client never sees a reply.
          return HttpResponse.error();
        }
        return HttpResponse.json({ job_id: 70, status_url: '/api/v1/media/captures/70' }, { status: 202 });
      }),
      http.get('*/api/v1/media/captures/70', () =>
        HttpResponse.json({ job_id: 70, fill_id: 'vt-vt-1-windy', state: 'queued' })),
    );

    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));

    const retryButton = await screen.findByRole('button', { name: 'Retry same request' });
    await userEvent.click(retryButton);

    await waitFor(() => {
      expect(postCalls).toBe(2);
    });
    // Finding 2: the SAME idempotency key and the SAME body on the retry —
    // never a freshly-minted key, which would risk a duplicate capture if
    // the first (lost-response) POST had actually been admitted.
    expect(keysSeen[1]).toBe(keysSeen[0]);
    expect(keysSeen[0]).toBeTruthy();
    expect(bodiesSeen[1]).toEqual(bodiesSeen[0]);
  });

  it('finding 2: unchecking terms after a failed POST disables "Retry same request" (no resend)', async () => {
    let postCalls = 0;
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () => {
        postCalls += 1;
        return HttpResponse.error();
      }),
    );

    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    const terms = screen.getByLabelText(/accept the/i);
    await userEvent.click(terms);
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));

    const retryButton = await screen.findByRole('button', { name: 'Retry same request' });
    expect(postCalls).toBe(1);

    // Uncheck terms: the Retry button must now be disabled, and clicking it
    // (even if somehow still enabled) must send no further POST.
    await userEvent.click(terms);
    expect(retryButton).toBeDisabled();
    await userEvent.click(retryButton).catch(() => undefined);
    expect(postCalls).toBe(1);
  });

  it('a lost artifact-load response offers "Retry load", which resends the SAME load key AND body', async () => {
    let loadCalls = 0;
    const loadKeysSeen: (string | null)[] = [];
    const loadBodiesSeen: unknown[] = [];
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () =>
        HttpResponse.json({ job_id: 80, status_url: '/api/v1/media/captures/80' }, { status: 202 })),
      http.get('*/api/v1/media/captures/80', () =>
        HttpResponse.json({ job_id: 80, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-80' })),
      http.post('*/api/v1/media/players/vt-1/load', async ({ request }) => {
        loadCalls += 1;
        loadKeysSeen.push(request.headers.get('idempotency-key'));
        loadBodiesSeen.push(await request.json());
        if (loadCalls === 1) {
          return HttpResponse.error();
        }
        return HttpResponse.json({ operation: 200, state: 'pending' }, { status: 202 });
      }),
      http.get('*/api/v1/media/players/vt-1/load-operations/200', () =>
        HttpResponse.json({ operation: 200, state: 'completed', native: null })),
    );

    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await confirmCue();

    const retryLoadButton = await screen.findByRole('button', { name: 'Retry load' });
    await userEvent.click(retryLoadButton);

    await waitFor(() => {
      expect(loadCalls).toBe(2);
    });
    expect(loadKeysSeen[1]).toBe(loadKeysSeen[0]);
    expect(loadKeysSeen[0]).toBeTruthy();
    expect(loadBodiesSeen[1]).toEqual(loadBodiesSeen[0]);

    await waitFor(() => {
      expect(screen.getByText(/completed/i)).toBeInTheDocument();
    });
  });

  it('finding 1: Retry load resends the IDENTICAL body (artifactRef + then) even after Then is changed on the live draft', async () => {
    let loadCalls = 0;
    const loadKeysSeen: (string | null)[] = [];
    const loadBodiesSeen: unknown[] = [];
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () =>
        HttpResponse.json({ job_id: 90, status_url: '/api/v1/media/captures/90' }, { status: 202 })),
      http.get('*/api/v1/media/captures/90', () =>
        HttpResponse.json({ job_id: 90, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-90' })),
      http.post('*/api/v1/media/players/vt-1/load', async ({ request }) => {
        loadCalls += 1;
        loadKeysSeen.push(request.headers.get('idempotency-key'));
        loadBodiesSeen.push(await request.json());
        if (loadCalls === 1) {
          return HttpResponse.error();
        }
        return HttpResponse.json({ operation: 300, state: 'pending' }, { status: 202 });
      }),
      http.get('*/api/v1/media/players/vt-1/load-operations/300', () =>
        HttpResponse.json({ operation: 300, state: 'completed', native: null })),
    );

    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    // Default Then is "Play" (resume). Confirm before submitting.
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await confirmCue();

    const retryLoadButton = await screen.findByRole('button', { name: 'Retry load' });

    // A later operator preference cannot mutate the frozen retry body.
    await userEvent.selectOptions(screen.getByLabelText(/^Refresh schedule$/i), 'replace');

    await userEvent.click(retryLoadButton);

    await waitFor(() => {
      expect(loadCalls).toBe(2);
    });
    // Same key, and the SAME body (including `then`) on the retry — never
    // rebuilt from the live draft's now-changed Then selector.
    expect(loadKeysSeen[1]).toBe(loadKeysSeen[0]);
    expect(loadKeysSeen[0]).toBeTruthy();
    expect(loadBodiesSeen[1]).toEqual(loadBodiesSeen[0]);
    expect(loadBodiesSeen[0]).toMatchObject({
      artifactRef: { captureJobId: 90, artifactId: 'art-90' },
      then: 'cue',
    });

    await waitFor(() => {
      expect(screen.getByText(/completed/i)).toBeInTheDocument();
    });
  });

  it('finding 3: a 422 validation rejection offers "Start new capture", which posts the corrected body with a NEW key', async () => {
    const keysSeen: (string | null)[] = [];
    const bodiesSeen: Record<string, unknown>[] = [];
    let postCalls = 0;
    server.use(
      capabilitiesHandler(),
      // Reject the FIRST submission unconditionally with a definite 422
      // (standing in for any server-side validation/conflict rejection the
      // client's own range checks do not catch, e.g. a combination the
      // server rejects); accept the second.
      http.post('*/api/v1/media/captures', async ({ request }) => {
        postCalls += 1;
        keysSeen.push(request.headers.get('idempotency-key'));
        bodiesSeen.push((await request.json()) as Record<string, unknown>);
        if (postCalls === 1) {
          return HttpResponse.json(
            { status: 422, title: 'Invalid view', detail: 'fps must be 1..30' },
            { status: 422 },
          );
        }
        return HttpResponse.json({ job_id: 95, status_url: '/api/v1/media/captures/95' }, { status: 202 });
      }),
      http.get('*/api/v1/media/captures/95', () =>
        HttpResponse.json({ job_id: 95, fill_id: 'vt-vt-1-windy', state: 'queued' })),
    );

    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));

    await waitFor(() => {
      expect(screen.getByText(/fps must be 1\.\.30/i)).toBeInTheDocument();
    });

    // Both actions are offered; "Start new capture" is used here with a
    // corrected fps (changed from the default 10 to a different valid
    // value, so the resent body differs from the rejected one).
    expect(screen.getByRole('button', { name: 'Retry same request' })).toBeInTheDocument();
    const startNewButton = screen.getByRole('button', { name: 'Start new capture' });

    await userEvent.click(screen.getByRole('button', { name: /Custom timing/ }));
    const fps = screen.getByLabelText(/^fps$/i);
    await userEvent.clear(fps);
    await userEvent.type(fps, '20');

    await userEvent.click(startNewButton);

    await waitFor(() => {
      expect(postCalls).toBe(2);
    });
    // A NEW key, and the corrected body (fps: 20, not the rejected value).
    expect(keysSeen[1]).not.toBe(keysSeen[0]);
    expect(keysSeen[1]).toBeTruthy();
    expect((bodiesSeen[1]?.view as Record<string, unknown> | undefined)?.fps).toBe(20);
    expect(bodiesSeen[1]).not.toEqual(bodiesSeen[0]);
  });

  it('finding 3: client-side validation blocks submit for out-of-range fps/zoom/lat/lon', async () => {
    server.use(capabilitiesHandler());
    renderDialog();

    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));

    const captureButton = screen.getByRole('button', { name: 'Capture new preview' });
    expect(captureButton).toBeEnabled();

    await userEvent.click(screen.getByRole('button', { name: /Custom timing/ }));
    const fps = screen.getByLabelText(/^fps$/i);
    await userEvent.clear(fps);
    await userEvent.type(fps, '0');
    expect(captureButton).toBeDisabled();

    await userEvent.clear(fps);
    await userEvent.type(fps, '31');
    expect(captureButton).toBeDisabled();

    await userEvent.clear(fps);
    await userEvent.type(fps, '10');
    expect(captureButton).toBeEnabled();

    const zoom = screen.getByLabelText(/zoom/i);
    await userEvent.clear(zoom);
    await userEvent.type(zoom, '19');
    expect(captureButton).toBeDisabled();

    await userEvent.clear(zoom);
    await userEvent.type(zoom, '10');
    expect(captureButton).toBeEnabled();

    const lat = screen.getByLabelText(/latitude/i);
    await userEvent.clear(lat);
    await userEvent.type(lat, '95');
    expect(captureButton).toBeDisabled();

    await userEvent.clear(lat);
    await userEvent.type(lat, '-33.87');
    expect(captureButton).toBeEnabled();

    const lon = screen.getByLabelText(/longitude/i);
    await userEvent.clear(lon);
    await userEvent.type(lon, '-181');
    expect(captureButton).toBeDisabled();
  });

  it('registers a server schedule with the chosen interval when "Every N minutes" is selected', async () => {
    let schedule: { minutes?: number; then?: string; start_now?: boolean; capture?: { fill_id?: string } } | undefined;
    server.use(
      capabilitiesHandler(),
      http.get('*/api/v1/media/fills/vt-vt-1-windy/refresh', () =>
        HttpResponse.json({ type: 'about:blank', title: 'Not found', status: 404 }, { status: 404 })),
      http.put('*/api/v1/media/fills/vt-vt-1-windy/refresh', async ({ request }) => {
        schedule = (await request.json()) as typeof schedule;
        return HttpResponse.json({
          fill_id: 'vt-vt-1-windy', player: 'vt-1', source: 'api', minutes: 15,
          during_refresh: 'play_last', then: 'resume', phase: 'idle', in_flight: false,
          next_due: '2026-11-15T00:15:00Z', last_success_at: null, last_artifact_id: null,
          last_capture_job_id: null, last_error: null, consecutive_failures: 0,
          update_pending: false, persistent: false,
        });
      }),
      http.post('*/api/v1/media/captures', () =>
        HttpResponse.json({ job_id: 1, status_url: '/api/v1/media/captures/1' }, { status: 202 })),
      http.get('*/api/v1/media/captures/1', () =>
        HttpResponse.json({ job_id: 1, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-1' })),
      http.post('*/api/v1/media/players/vt-1/load', () => HttpResponse.json({ operation: 7, state: 'pending' }, { status: 202 })),
      http.get('*/api/v1/media/players/vt-1/load-operations/7', () => HttpResponse.json({ operation: 7, state: 'completed', native: null })),
    );
    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    const scheduled = screen.getByLabelText(/^Refresh schedule$/i);
    expect(scheduled).toBeEnabled();
    await userEvent.selectOptions(scheduled, 'replace');
    const minutes = screen.getByLabelText(/Refresh every \(minutes\)/i);
    expect(minutes).toBeEnabled();
    expect(minutes).toHaveAttribute('min', '1');
    expect(minutes).toHaveAttribute('max', '1440');
    await userEvent.clear(minutes);
    await userEvent.type(minutes, '15');
    await userEvent.selectOptions(screen.getByLabelText(/On scheduled refresh/i), 'cue');
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    await screen.findByRole('img', { name: /captured windy frame/i });
    expect(schedule).toBeUndefined(); // Capture cannot register a schedule.
    await confirmCue();
    await waitFor(() => { expect(screen.getAllByRole('status').some((node) => /Load accepted/i.test(node.textContent))).toBe(true); });
    expect(scheduled).toBeDisabled();
    await waitFor(() => { expect(schedule).toBeDefined(); });
    expect(schedule).toMatchObject({ minutes: 15, then: 'cue', start_now: false });
    expect(schedule?.capture?.fill_id).toBe('vt-vt-1-windy');
    expect(await screen.findByText(/Schedule choice applied/i)).toBeInTheDocument();
    expect(await screen.findByText(/Not kept across a server restart/i)).toBeInTheDocument();
  });

  it('permits preview but blocks scheduled load for an out-of-range interval', async () => {
    server.use(capabilitiesHandler());
    renderDialog();
    await waitFor(() => {
      expect(screen.getByLabelText(/accept the/i)).toBeEnabled();
    });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.selectOptions(screen.getByLabelText(/^Refresh schedule$/i), 'replace');
    const minutes = screen.getByLabelText(/Refresh every \(minutes\)/i);
    await userEvent.clear(minutes);
    await userEvent.type(minutes, '2000');
    expect(screen.getByRole('button', { name: 'Capture new preview' })).toBeEnabled();
    expect(screen.getByRole('button', { name: /Load & cue/i })).toBeDisabled();
    expect(screen.getByText(/Refresh interval must be between 1 and 1440 minutes/i)).toBeInTheDocument();
  });

  it('stages without auto-load and lets an operator scrub only authentic preview frames', async () => {
    let loads = 0;
    let schedules = 0;
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () => HttpResponse.json({ job_id: 123 }, { status: 202 })),
      http.get('*/api/v1/media/captures/123', () => HttpResponse.json({ job_id: 123, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-123' })),
      http.post('*/api/v1/media/players/vt-1/load', () => { loads += 1; return HttpResponse.json({ operation: 1, state: 'pending' }, { status: 202 }); }),
      http.get('*/api/v1/media/players/vt-1/load-operations/1', () => HttpResponse.json({ operation: 1, state: 'completed', native: null })),
      http.put('*/api/v1/media/fills/*/refresh', () => { schedules += 1; return HttpResponse.json({ fill_id: 'vt-vt-1-windy', minutes: 5, in_flight: false }); }),
    );
    renderDialog();
    await waitFor(() => { expect(screen.getByLabelText(/accept the/i)).toBeEnabled(); });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    expect(await screen.findByRole('img', { name: /Captured Windy frame/i })).toHaveAttribute('src', 'data:image/jpeg;base64,/9j/first');
    expect(loads).toBe(0);
    expect(schedules).toBe(0);
    await userEvent.click(screen.getByRole('button', { name: /View frame 2/i }));
    expect(screen.getByRole('img', { name: /Captured Windy frame/i })).toHaveAttribute('src', 'data:image/jpeg;base64,/9j/second');
    await userEvent.click(screen.getByRole('button', { name: /Review these captured frames/i }));
    await userEvent.click(screen.getByRole('button', { name: /Load & play/i }));
    expect(loads).toBe(0);
    await userEvent.click(screen.getByRole('button', { name: /Back to review/i }));
    expect(loads).toBe(0);
    await userEvent.click(screen.getByRole('button', { name: /Load & cue/i }));
    await userEvent.click(screen.getByRole('button', { name: /Confirm load & cue/i }));
    await waitFor(() => { expect(loads).toBe(1); });
    expect(schedules).toBe(0);
  });

  it('blocks replacement if a preview frame belongs to another job or fill', async () => {
    server.use(
      capabilitiesHandler(),
      http.post('*/api/v1/media/captures', () => HttpResponse.json({ job_id: 124 }, { status: 202 })),
      http.get('*/api/v1/media/captures/124', () => HttpResponse.json({ job_id: 124, fill_id: 'vt-vt-1-windy', state: 'succeeded', artifact_id: 'art-124' })),
      http.get('*/api/v1/media/captures/124/preview', () => HttpResponse.json(preview(123))),
    );
    renderDialog();
    await waitFor(() => { expect(screen.getByLabelText(/accept the/i)).toBeEnabled(); });
    await userEvent.click(screen.getByLabelText(/accept the/i));
    await userEvent.click(screen.getByRole('button', { name: 'Capture new preview' }));
    expect(await screen.findByText(/preview identity does not match/i)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Load & cue/i })).toBeDisabled();
  });

  it('shows an existing schedule status including the last error', async () => {
    server.use(
      capabilitiesHandler(),
      http.get('*/api/v1/media/fills/vt-vt-1-windy/refresh', () =>
        HttpResponse.json({
          fill_id: 'vt-vt-1-windy', player: 'vt-1', source: 'config', minutes: 5,
          during_refresh: 'play_last', then: 'resume', phase: 'idle', in_flight: false,
          next_due: '2026-11-15T00:05:00Z', last_success_at: '2026-11-15T00:00:00Z',
          last_artifact_id: 'art-1', last_capture_job_id: 3, last_error: 'capture failed',
          consecutive_failures: 2, update_pending: false, persistent: true,
        })),
    );
    renderDialog();
    await waitFor(() => {
      expect(screen.getByText(/Existing 5 min schedule remains active/i)).toBeInTheDocument();
    });
    expect(screen.getByRole('option', { name: 'Keep existing schedule' })).toBeInTheDocument();
    expect(screen.queryByRole('option', { name: 'Stop existing schedule' })).not.toBeInTheDocument();
    expect(screen.queryByRole('option', { name: 'Replace with new schedule' })).not.toBeInTheDocument();
    expect(screen.getByText(/Managed by configuration/)).toBeInTheDocument();
    expect(screen.getByText(/capture failed/)).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Load & cue/i })).toBeDisabled();
  });
});
