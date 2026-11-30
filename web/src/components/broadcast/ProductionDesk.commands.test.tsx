import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest';

vi.mock('../../realtime/shared', () => ({ subscribeRealtime: () => () => undefined }));
const takeLock = vi.hoisted(() => ({ locked: false }));
vi.mock('./BroadcastShell', () => ({ useTakeLock: () => takeLock }));
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { http, HttpResponse } from 'msw';
import { setupServer } from 'msw/node';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { i18n } from '@lingui/core';
import { I18nProvider } from '@lingui/react';
import { MemoryRouter } from 'react-router-dom';
import { messages } from '../../locales/en/messages';
import { ProductionDesk } from './ProductionDesk';
vi.mock('../../realtime/useEngineEvents', () => ({ useEngineEvents: () => ({ status: 'open' }), TILES_QUERY_KEY: ['tiles'] }));
vi.mock('../../preview/PreviewSurface', () => ({ PreviewSurface: () => null }));
vi.mock('../../preview/useJpegPreview', () => ({ useJpegPreview: () => undefined, useJpegStill: () => ({ url: undefined, state: 'loading' }) }));
import { getOperationTracker } from './operationTracker';
import type { Envelope } from '../../realtime/envelope';

i18n.load('en', messages);
i18n.activate('en');

const state = { program_source: 'cam-1', preview_source: 'cam-2', tick: 7, in_flight: false };
let commandCount = 0;
let polls = 0;
let frozenTick = false;
const server = setupServer(
  http.get('*/api/v1/switcher/me1', () => { polls += 1; return HttpResponse.json({ ...state, tick: frozenTick ? state.tick : state.tick + polls }); }),
  http.get('*/api/v1/layouts', () => HttpResponse.json([])),
  http.get('*/api/v1/alarms', () => HttpResponse.json([])),
  http.get('*/api/v1/preview/capabilities', () => HttpResponse.json({ webrtc: false })),
  http.get('*/api/v1/sources', () => HttpResponse.json([])),
  http.post('*/api/v1/switcher/plan', () => HttpResponse.json({ can_take: true, class: 'cut', scene_version: 1 })),
  http.post('*/api/v1/switcher/commands/cut', () => {
    commandCount += 1;
    return HttpResponse.json({ operation_id: `op-${String(commandCount)}`, kind: 'cut' }, { status: 202 });
  }),
);
beforeAll(() => { server.listen(); });
afterEach(() => { server.resetHandlers(); commandCount = 0; polls = 0; frozenTick = false; takeLock.locked = false; vi.useRealTimers(); });
afterAll(() => { server.close(); });

function page() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
  const view = render(<QueryClientProvider client={client}><I18nProvider i18n={i18n}><MemoryRouter><ProductionDesk /></MemoryRouter></I18nProvider></QueryClientProvider>);
  return { client, ...view };
}
function frame(id: string, data: unknown, override: Partial<Envelope> = {}): Envelope {
  return { v: 1, t: 'switcher.operation', topic: 'switcher', id: 'me1', seq: 1, ts: 1, corr: id, data, ...override };
}
function outcome(id: string, completed: boolean, error?: string) {
  return { operation_id: id, me: 'me1', program: 'main', tick: 8, completed, ...(error ? { error } : {}) };
}

// Tracker events are supplied as the shell-owned socket supplies them; no second socket.
// Confirmation needs two polls with an advancing tick (2 s refetch), hence the longer waits.
describe('ProductionDesk single-authority completion', { timeout: 15000 }, () => {
  it('keeps Cut and Auto disabled with a recovery instruction while takes are locked', async () => {
    takeLock.locked = true;
    page();
    await screen.findByText('Takes locked — unlock in the header before sending video to air.');
    expect(screen.getByRole('button', { name: 'CUT' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'AUTO' })).toBeDisabled();
    await userEvent.click(screen.getByRole('button', { name: 'CUT' }));
    expect(commandCount).toBe(0);
  });
  it('allows transition configuration while locked because it does not change Program', async () => {
    takeLock.locked = true;
    let configured = 0;
    server.use(http.post('*/api/v1/switcher/commands/set_transition', () => {
      configured += 1;
      return HttpResponse.json({ operation_id: 'config-1', kind: 'set_transition' }, { status: 202 });
    }));
    page();
    const wipe = screen.getByRole('button', { name: 'WIPE' });
    await waitFor(() => { expect(wipe).toBeEnabled(); }, { timeout: 6000 });
    await userEvent.click(wipe);
    await waitFor(() => { expect(configured).toBe(1); });
    expect(commandCount).toBe(0);
  });
  it('enables MIX/WIPE/DIP before the dominant CUT in DOM order; AUTO works', async () => {
    const { container } = page();
    await waitFor(() => { expect(screen.getByRole('button', { name: 'CUT' })).not.toBeDisabled(); }, { timeout: 6000 });
    const keys = [...container.querySelectorAll('.bd-takes button')];
    // #647-r5: CUT is a single word — the take source is in its accessible description, not its label.
    expect(keys.map((key) => key.textContent)).toEqual(['MIX', 'WIPE', 'DIP', 'STING', 'AUTO', 'CUT']);
    // ADR-0112 §4: the transition keys are a supported control contract now.
    for (const key of keys.slice(0, 3)) expect(key).not.toBeDisabled();
    // ADR-0112 §5: no configured media player, so STING says why it is off.
    expect(screen.getByRole('button', { name: 'STING' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'STING' }).title).toContain('Configure a media player');
    expect(screen.getByRole('button', { name: 'MIX' })).toHaveAttribute('aria-pressed', 'true');
    expect(screen.getByRole('button', { name: 'AUTO' })).not.toBeDisabled();
    expect(screen.getByRole('button', { name: 'AUTO' }).title).toContain('AUTO MIX over 30 frames');
    expect(screen.getByRole('spinbutton', { name: 'Auto frames' })).not.toBeDisabled();
    expect(commandCount).toBe(0);
  });

  it('selects a wall tile to Preview by keyboard without a take confirmation, then guards repeated commands', async () => {
    let body: unknown;
    server.use(
      http.get('*/api/v1/sources', () => HttpResponse.json([{ id: 'cam-3', name: 'CAM 3', body: { kind: 'bars' } }])),
      http.post('*/api/v1/switcher/commands/select_preview', async ({ request }) => { body = await request.json(); commandCount += 1; return HttpResponse.json({ operation_id: 'op-wall', kind: 'select_preview' }, { status: 202 }); }),
    );
    page();
    const tile = await screen.findByRole('button', { name: 'Preview CAM 3' });
    await waitFor(() => { expect(tile).toHaveAttribute('aria-disabled', 'false'); }, { timeout: 6000 });
    tile.focus();
    await userEvent.keyboard('{Enter}');
    await waitFor(() => { expect(commandCount).toBe(1); });
    expect(body).toMatchObject({ action: 'select_preview', source: 'cam-3' });
    expect(screen.queryByRole('button', { name: 'Confirm take' })).not.toBeInTheDocument();
    expect(tile).toHaveAttribute('aria-disabled', 'true');
    expect(tile).toHaveAccessibleDescription(/Signal unconfirmed/);
    await userEvent.click(tile);
    expect(commandCount).toBe(1);
  });

  it('shows why a refused Preview select cannot work, not only "Conflict"', async () => {
    server.use(
      http.get('*/api/v1/sources', () => HttpResponse.json([{ id: 'vt-1-src', name: 'VT 1 (Windy)', body: { kind: 'media_player', player: 'vt-1' } }])),
      http.post('*/api/v1/switcher/commands/select_preview', () => HttpResponse.json(
        { type: '/problems/source-unavailable', title: 'Selection refused', status: 409, detail: 'media player "vt-9" has no channel in this run; it shows no picture' },
        { status: 409, headers: { 'Content-Type': 'application/problem+json' } },
      )),
    );
    page();
    const tile = await screen.findByRole('button', { name: 'Preview VT 1 (Windy)' });
    await waitFor(() => { expect(tile).toHaveAttribute('aria-disabled', 'false'); }, { timeout: 6000 });
    await userEvent.click(tile);
    expect(await screen.findByRole('alert')).toHaveTextContent('Selection refused: media player "vt-9" has no channel in this run; it shows no picture');
  });

  it('AUTO sends duration_frames from the rate field, after a passing plan', async () => {
    let body: unknown;
    server.use(http.post('*/api/v1/switcher/commands/auto', async ({ request }) => { body = await request.json(); commandCount += 1; return HttpResponse.json({ operation_id: 'op-auto', kind: 'auto' }, { status: 202 }); }));
    page();
    const auto = screen.getByRole('button', { name: 'AUTO' });
    await waitFor(() => { expect(auto).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(auto);
    // The take lock is on by default: AUTO confirms once, like CUT.
    await userEvent.click(await screen.findByRole('button', { name: 'Confirm take' }));
    await waitFor(() => { expect(commandCount).toBe(1); });
    expect(body).toMatchObject({ me: 'me1', program: 'main', action: 'auto', duration_frames: 30 });
  });

  it('disables every key the engine would refuse, with the reason', async () => {
    server.use(
      http.get('*/api/v1/sources', () => HttpResponse.json([{ id: 'cam-1', name: 'CAM 1', body: { kind: 'srt', url: 'srt://[::1]:1' } }, { id: 'cam-2', name: 'CAM 2', body: { kind: 'srt', url: 'srt://[::1]:2' } }, { id: 'cam-3', name: 'CAM 3', body: { kind: 'srt', url: 'srt://[::1]:3' } }, { id: 'cam-4', name: 'CAM 4', body: { kind: 'srt', url: 'srt://[::1]:4' } }])),
      http.get('*/api/v1/sources/status', () => HttpResponse.json([{ id: 'cam-4', phase: 'failed', video_wanted: true, audio_wanted: false, video_running: false, audio_running: false, consumers: [], activation: 'on_demand' }, { id: 'cam-3', phase: 'idle', video_wanted: false, audio_wanted: false, video_running: false, audio_running: false, consumers: [], activation: 'on_demand' }])),
    );
    page();
    const pvw = await screen.findByRole('group', { name: 'PVW bus' });
    const pgm = screen.getByRole('group', { name: /PGM bus/ });
    await waitFor(() => { expect(within(pvw).getByRole('button', { name: /CAM 3/ })).not.toBeDisabled(); }, { timeout: 6000 });
    expect(within(pvw).getByRole('button', { name: /CAM 1/ }).title).toContain('Already on Program');
    expect(within(pvw).getByRole('button', { name: /CAM 1/ })).toBeDisabled();
    expect(within(pvw).getByRole('button', { name: /CAM 2/ })).toBeDisabled();
    expect(within(pgm).getByRole('button', { name: /CAM 1/ })).toBeDisabled();
    expect(within(pgm).getByRole('button', { name: /CAM 2/ })).not.toBeDisabled();
    // An idle on-demand source is selectable (the engine starts it); a failed one is not.
    expect(within(pgm).getByRole('button', { name: /CAM 3/ })).not.toBeDisabled();
    await waitFor(() => { expect(within(pvw).getByRole('button', { name: /CAM 4/ })).toBeDisabled(); });
    expect(within(pvw).getByRole('button', { name: /CAM 4/ }).title).toContain('Source failed');
  });

  it('pairs CUT with its real source via its accessible description, and an alarm button; AUTO frames sit in a disclosure', async () => {
    const { container } = page();
    await waitFor(() => { expect(screen.getByRole('button', { name: 'CUT' })).not.toBeDisabled(); }, { timeout: 6000 });
    // #647-r5: CUT is a single word; the real take source is in its accessible description, not its label.
    expect(screen.getByRole('button', { name: 'CUT' })).toHaveTextContent('CUT');
    expect(screen.getByRole('button', { name: 'CUT' })).toHaveAccessibleDescription(/cam-2/);
    expect(container.querySelector('.bd-heading-side .bd-alarm-btn')).toHaveAttribute('href', '/alarms');
    expect(container.querySelector('.bd-more')).toContainElement(screen.getByRole('spinbutton', { name: 'Auto frames' }));
    expect(container.querySelector('.bd-takes>label')).toBeNull();
  });

  it('marks ON AIR — PROGRAM only for engine-confirmed state; tally glyphs follow real buses', async () => {
    server.use(http.get('*/api/v1/sources', () => HttpResponse.json([{ id: 'cam-1', name: 'CAM 1', body: { kind: 'srt', url: 'srt://[::1]:1' } }, { id: 'cam-2', name: 'CAM 2', body: { kind: 'srt', url: 'srt://[::1]:2' } }])));
    page();
    expect(screen.getByText('○ PROGRAM — unconfirmed')).toBeInTheDocument();
    expect(screen.queryByText('● ON AIR — PROGRAM')).toBeNull();
    await screen.findByText('● ON AIR — PROGRAM', undefined, { timeout: 6000 });
    expect(screen.getByText('● PGM')).toBeInTheDocument();
    expect(screen.getByText('▲ PVW')).toBeInTheDocument();
  });

  it('does not confirm ON AIR from a same-tick poll, and CUT stays disabled', async () => {
    frozenTick = true;
    server.use(http.get('*/api/v1/sources', () => HttpResponse.json([{ id: 'cam-1', name: 'CAM 1', body: { kind: 'srt', url: 'srt://[::1]:1' } }])));
    page();
    await waitFor(() => { expect(polls).toBeGreaterThanOrEqual(1); });
    await new Promise((r) => setTimeout(r, 2600));
    expect(polls).toBeGreaterThanOrEqual(2);
    expect(screen.getByText('○ PROGRAM — unconfirmed')).toBeInTheDocument();
    expect(screen.queryByText('● ON AIR — PROGRAM')).toBeNull();
    expect(screen.getByRole('button', { name: /CUT/ })).toBeDisabled();
  }, 10000);

  it('a cached remount alone does not confirm; advancement after remount does', async () => {
    frozenTick = true;
    const { client, unmount } = page();
    await waitFor(() => { expect(client.getQueryData(['switcher', 'me1'])).toBeTruthy(); });
    unmount();
    render(<QueryClientProvider client={client}><I18nProvider i18n={i18n}><MemoryRouter><ProductionDesk /></MemoryRouter></I18nProvider></QueryClientProvider>);
    expect(screen.getByText('○ PROGRAM — unconfirmed')).toBeInTheDocument();
    frozenTick = false;
    await screen.findByText('● ON AIR — PROGRAM', undefined, { timeout: 6000 });
  }, 10000);

  it('blocks a double-activation of Confirm take for the life of the command', async () => {
    page();
    await waitFor(() => { expect(screen.getByRole('button', { name: 'CUT' })).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(screen.getByRole('button', { name: 'CUT' }));
    const confirm = screen.getByRole('button', { name: 'Confirm take' });
    await userEvent.dblClick(confirm);
    await waitFor(() => { expect(commandCount).toBe(1); });
    expect(screen.getByRole('button', { name: 'CUT' })).toBeDisabled();
    expect(screen.queryByText(/Engine state confirmed/)).toBeNull();
    await userEvent.click(screen.getByRole('button', { name: 'CUT' }));
    expect(commandCount).toBe(1);
  });

  it('two synchronous Confirm clicks in one act produce exactly one POST', async () => {
    page();
    await waitFor(() => { expect(screen.getByRole('button', { name: 'CUT' })).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(screen.getByRole('button', { name: 'CUT' }));
    const confirm = screen.getByRole('button', { name: 'Confirm take' });
    act(() => { confirm.click(); confirm.click(); });
    await waitFor(() => { expect(commandCount).toBe(1); });
    await new Promise((r) => setTimeout(r, 200));
    expect(commandCount).toBe(1);
  });

  it('two synchronous source clicks produce exactly one POST', async () => {
    server.use(
      // cam-1 is on Program, so its PVW key is (honestly) disabled; cam-3 is a legal PVW pick.
      http.get('*/api/v1/sources', () => HttpResponse.json([{ id: 'cam-1', name: 'CAM 1', body: { kind: 'srt', url: 'srt://[::1]:1' } }, { id: 'cam-3', name: 'CAM 3', body: { kind: 'srt', url: 'srt://[::1]:3' } }])),
      http.post('*/api/v1/switcher/commands/select_preview', () => { commandCount += 1; return HttpResponse.json({ operation_id: `op-${String(commandCount)}`, kind: 'select_preview' }, { status: 202 }); }),
    );
    page();
    const pvw = await screen.findByRole('group', { name: 'PVW bus' });
    expect(await within(pvw).findByRole('button', { name: /CAM 1/ })).toBeDisabled();
    const btn = await within(pvw).findByRole('button', { name: /CAM 3/ });
    await waitFor(() => { expect(btn).not.toBeDisabled(); }, { timeout: 6000 });
    act(() => { btn.click(); btn.click(); });
    await waitFor(() => { expect(commandCount).toBe(1); });
    await new Promise((r) => setTimeout(r, 200));
    expect(commandCount).toBe(1);
  });

  it('exposes Open alarms as a 48px button-class link', async () => {
    page();
    expect(await screen.findByRole('link', { name: 'Open alarms' })).toHaveClass('bd-btn');
  });

  it('reads only active system alarms and renders the truthful empty summary', async () => {
    let filter = '';
    server.use(http.get('*/api/v1/alarms', ({ request }) => { filter = new URL(request.url).search; return HttpResponse.json([]); }));
    page();
    await screen.findByText('No active system alarms reported');
    expect(new URLSearchParams(filter).get('active')).toBe('true');
    expect(new URLSearchParams(filter).get('scope')).toBe('system');
    expect(screen.getByRole('region', { name: 'Active system alarm summary' })).not.toHaveTextContent('DEMO');
    expect(screen.getByRole('link', { name: 'Open alarms' })).toHaveAttribute('href', '/alarms');
  });

  it('does not present failed alarm reads as an all-clear', async () => {
    server.use(http.get('*/api/v1/alarms', () => HttpResponse.json({ title: 'Unavailable' }, { status: 503 })));
    page();
    await screen.findByText('Alarm summary unavailable');
    expect(screen.queryByText('No active system alarms reported')).toBeNull();
  });

  it('shows at most three actual system alarm records without a synthetic count', async () => {
    server.use(http.get('*/api/v1/alarms', () => HttpResponse.json(Array.from({ length: 4 }, (_, i) => ({ id: `alarm-${String(i)}`, kind: 'SignalLoss', severity: 'major', scope: { kind: 'system' }, ack: {}, dwell: 0, raised_at: 0, latched: false })))));
    page();
    await waitFor(() => { expect(screen.getAllByRole('listitem')).toHaveLength(3); });
    expect(screen.getAllByText('major')).toHaveLength(3);
  });
  it('does not clear awaiting state on unrelated topic, M/E, corr or media loading', async () => {
    const { client } = page();
    await waitFor(() => { expect(screen.getByRole('button', { name: 'CUT' })).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(screen.getByRole('button', { name: 'CUT' }));
    expect(commandCount).toBe(0);
    await userEvent.click(screen.getByRole('button', { name: 'Confirm take' }));
    await waitFor(() => { expect(commandCount).toBe(1); });
    const tracker = getOperationTracker(client);
    for (const event of [
      frame('op-1', outcome('op-1', true), { topic: 'outputs' }),
      frame('op-1', outcome('op-1', true), { id: 'me2' }),
      frame('wrong', outcome('wrong', true)),
      frame('op-1', { player: 'me1', state: { kind: 'loading' } }, { t: 'media.player_state' }),
    ]) act(() => { tracker.onEnvelope(event); });
    expect(screen.getByText(/waiting for the applied event/i)).toBeTruthy();
    expect(screen.getByRole('button', { name: 'CUT' })).toHaveProperty('disabled', true);
    act(() => { tracker.onEnvelope(frame('op-1', outcome('op-1', false, 'engine rejected'))); });
    await waitFor(() => { expect(screen.getByText(/Switcher failed/i)).toBeTruthy(); });
    expect(screen.getByRole('button', { name: 'CUT' })).toHaveProperty('disabled', false);
  });

  it('keeps unknown outcome visibly unresolved and prevents a second cut', async () => {
    const { client } = page();
    await waitFor(() => { expect(screen.getByRole('button', { name: 'CUT' })).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(screen.getByRole('button', { name: 'CUT' }));
    expect(commandCount).toBe(0);
    await userEvent.click(screen.getByRole('button', { name: 'Confirm take' }));
    await waitFor(() => { expect(commandCount).toBe(1); });
    act(() => { getOperationTracker(client).onGap(); });
    await waitFor(() => { expect(screen.getByText(/Switcher outcome unknown/i)).toBeTruthy(); });
    expect(screen.getByRole('button', { name: 'CUT' })).toHaveProperty('disabled', true);
    expect(commandCount).toBe(1);
  });

  it('accepts exact completed true output-tick event and allows the next cut', async () => {
    const { client } = page();
    await waitFor(() => { expect(screen.getByRole('button', { name: 'CUT' })).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(screen.getByRole('button', { name: 'CUT' }));
    expect(commandCount).toBe(0);
    await userEvent.click(screen.getByRole('button', { name: 'Confirm take' }));
    await waitFor(() => { expect(commandCount).toBe(1); });
    act(() => { getOperationTracker(client).onEnvelope(frame('op-1', outcome('op-1', true))); });
    await waitFor(() => { expect(screen.getByText(/Switcher applied/i)).toBeTruthy(); });
    expect(screen.getByRole('button', { name: 'CUT' })).toHaveProperty('disabled', false);
  });

  it('WIPE sends set_transition with the picked pattern and parameters, after a passing plan, without a take confirmation', async () => {
    const bodies: unknown[] = [];
    let planned: unknown;
    server.use(
      http.post('*/api/v1/switcher/plan', async ({ request }) => { planned = await request.json(); return HttpResponse.json({ can_take: true, class: 'class1', scene_version: 1 }); }),
      http.post('*/api/v1/switcher/commands/set_transition', async ({ request }) => { bodies.push(await request.json()); commandCount += 1; return HttpResponse.json({ operation_id: `op-t${String(commandCount)}`, kind: 'set_transition' }, { status: 202 }); }),
    );
    const { client } = page();
    const circle = await screen.findByRole('button', { name: 'Circle wipe' });
    await waitFor(() => { expect(circle).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(screen.getByRole('checkbox', { name: 'Reverse' }));
    expect(screen.getByRole('img', { name: 'Preview of Horizontal wipe at 50%' })).toHaveAttribute('data-reverse', 'true');
    await userEvent.click(circle);
    await waitFor(() => { expect(commandCount).toBe(1); });
    expect(screen.queryByRole('button', { name: 'Confirm take' })).not.toBeInTheDocument();
    expect(planned).toMatchObject({ action: 'set_transition' });
    expect(bodies[0]).toMatchObject({ me: 'me1', program: 'main', action: 'set_transition', transition: { kind: 'wipe', pattern: 'circle', rate: 30, reverse: true, softness: 0, border_width: 0 } });
    expect(bodies[0]).not.toHaveProperty('duration_frames');
    expect(screen.getByRole('img', { name: 'Preview of Circle wipe at 50%' })).toHaveAttribute('data-pattern', 'circle');
    // The applied event releases the guard; DIP then sends its colour.
    await screen.findByText(/waiting for the applied event/i);
    act(() => { getOperationTracker(client).onEnvelope(frame('op-t1', outcome('op-t1', true))); });
    await waitFor(() => { expect(screen.getByText(/Switcher applied/i)).toBeTruthy(); });
    const dip = screen.getByRole('button', { name: 'DIP' });
    await waitFor(() => { expect(dip).not.toBeDisabled(); });
    await userEvent.click(dip);
    await waitFor(() => { expect(commandCount).toBe(2); });
    expect(bodies[1]).toMatchObject({ action: 'set_transition', transition: { kind: 'dip', rate: 30, color: '#000000' } });
  });

  it('reflects the engine-selected transition and AUTO uses it', async () => {
    let body: unknown;
    server.use(
      http.get('*/api/v1/switcher/me1', () => { polls += 1; return HttpResponse.json({ ...state, tick: state.tick + polls, transition: { kind: 'wipe', pattern: 'box', rate: 30, reverse: false, softness: 0, border_width: 0 } }); }),
      http.post('*/api/v1/switcher/commands/auto', async ({ request }) => { body = await request.json(); commandCount += 1; return HttpResponse.json({ operation_id: 'op-auto', kind: 'auto' }, { status: 202 }); }),
    );
    page();
    await waitFor(() => { expect(screen.getByRole('button', { name: 'WIPE' })).toHaveAttribute('aria-pressed', 'true'); }, { timeout: 6000 });
    expect(screen.getByRole('button', { name: 'MIX' })).toHaveAttribute('aria-pressed', 'false');
    expect(screen.getByRole('button', { name: 'Box wipe' })).toHaveAttribute('aria-pressed', 'true');
    const auto = screen.getByRole('button', { name: 'AUTO' });
    await waitFor(() => { expect(auto).not.toBeDisabled(); }, { timeout: 6000 });
    expect(auto.title).toContain('AUTO WIPE over 30 frames');
    await userEvent.click(auto);
    await userEvent.click(await screen.findByRole('button', { name: 'Confirm take' }));
    await waitFor(() => { expect(commandCount).toBe(1); });
    // AUTO carries only its rate; the engine uses the selected WIPE.
    expect(body).toMatchObject({ action: 'auto', duration_frames: 30 });
    expect(body).not.toHaveProperty('transition');
  });

  // MED-P3-2: the draft starts from the engine's confirmed selection, keeps unsaved
  // local edits across a later engine change, and keeps the fields it does not expose.
  it('loads the persisted selection into the draft and an edit keeps the other fields', async () => {
    let selection: Record<string, unknown> = { kind: 'wipe', pattern: 'box', rate: 30, reverse: true, softness: 0.3, border_width: 0, position_xy: [0.2, 0.8], flip_flop: false };
    const bodies: unknown[] = [];
    server.use(
      http.get('*/api/v1/switcher/me1', () => { polls += 1; return HttpResponse.json({ ...state, tick: state.tick + polls, transition: selection }); }),
      http.post('*/api/v1/switcher/plan', () => HttpResponse.json({ can_take: true, class: 'class1', scene_version: 1 })),
      http.post('*/api/v1/switcher/commands/set_transition', async ({ request }) => { bodies.push(await request.json()); commandCount += 1; return HttpResponse.json({ operation_id: 'op-t', kind: 'set_transition' }, { status: 202 }); }),
    );
    page();
    const reverse = await screen.findByRole('checkbox', { name: 'Reverse' });
    await waitFor(() => { expect(reverse).toBeChecked(); }, { timeout: 6000 });
    expect(screen.getByRole('slider', { name: 'Wipe softness' })).toHaveValue('0.3');
    expect(screen.getByRole('img', { name: 'Preview of Box wipe at 50%' })).toHaveAttribute('data-reverse', 'true');
    // One local edit, then the engine changes another field: the edit survives.
    await waitFor(() => { expect(reverse).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(reverse);
    expect(reverse).not.toBeChecked();
    selection = { ...selection, softness: 0.4 };
    await waitFor(() => { expect(screen.getByRole('slider', { name: 'Wipe softness' })).toHaveValue('0.4'); }, { timeout: 6000 });
    expect(reverse).not.toBeChecked();
    const apply = screen.getByRole('button', { name: 'Apply to WIPE' });
    await waitFor(() => { expect(apply).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(apply);
    await waitFor(() => { expect(commandCount).toBe(1); });
    expect(bodies[0]).toMatchObject({ action: 'set_transition', transition: { kind: 'wipe', pattern: 'box', rate: 30, reverse: false, softness: 0.4, border_width: 0, position_xy: [0.2, 0.8], flip_flop: false } });
    expect(bodies[0]).not.toHaveProperty('transition.border_color');
  });

  // P3R2-A: a positive-width wipe without a border colour draws no border; editing
  // only Reverse must not invent a white border colour for later AUTOs.
  it('keeps border_color absent for a colourless positive-width wipe when only Reverse changes', async () => {
    const selection: Record<string, unknown> = { kind: 'wipe', pattern: 'box', rate: 30, reverse: false, softness: 0, border_width: 0.05 };
    const bodies: unknown[] = [];
    server.use(
      http.get('*/api/v1/switcher/me1', () => { polls += 1; return HttpResponse.json({ ...state, tick: state.tick + polls, transition: selection }); }),
      http.post('*/api/v1/switcher/plan', () => HttpResponse.json({ can_take: true, class: 'class1', scene_version: 1 })),
      http.post('*/api/v1/switcher/commands/set_transition', async ({ request }) => { bodies.push(await request.json()); commandCount += 1; return HttpResponse.json({ operation_id: 'op-t', kind: 'set_transition' }, { status: 202 }); }),
    );
    page();
    await waitFor(() => { expect(screen.getByRole('slider', { name: 'Wipe border width' })).toHaveValue('0.05'); }, { timeout: 6000 });
    const reverse = screen.getByRole('checkbox', { name: 'Reverse' });
    await waitFor(() => { expect(reverse).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(reverse);
    const apply = screen.getByRole('button', { name: 'Apply to WIPE' });
    await waitFor(() => { expect(apply).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(apply);
    await waitFor(() => { expect(commandCount).toBe(1); });
    expect(bodies[0]).toMatchObject({ action: 'set_transition', transition: { kind: 'wipe', pattern: 'box', reverse: true, border_width: 0.05 } });
    expect(bodies[0]).not.toHaveProperty('transition.border_color');
  });

  // P3R2-A: an explicit border colour edit is still sent.
  it('sends border_color once the operator sets it on a colourless positive-width wipe', async () => {
    const selection: Record<string, unknown> = { kind: 'wipe', pattern: 'box', rate: 30, reverse: false, softness: 0, border_width: 0.05 };
    const bodies: unknown[] = [];
    server.use(
      http.get('*/api/v1/switcher/me1', () => { polls += 1; return HttpResponse.json({ ...state, tick: state.tick + polls, transition: selection }); }),
      http.post('*/api/v1/switcher/plan', () => HttpResponse.json({ can_take: true, class: 'class1', scene_version: 1 })),
      http.post('*/api/v1/switcher/commands/set_transition', async ({ request }) => { bodies.push(await request.json()); commandCount += 1; return HttpResponse.json({ operation_id: 'op-t', kind: 'set_transition' }, { status: 202 }); }),
    );
    page();
    await waitFor(() => { expect(screen.getByRole('slider', { name: 'Wipe border width' })).toHaveValue('0.05'); }, { timeout: 6000 });
    const colour = screen.getByLabelText('Wipe border colour');
    await waitFor(() => { expect(colour).not.toBeDisabled(); }, { timeout: 6000 });
    fireEvent.input(colour, { target: { value: '#ff0000' } });
    const apply = screen.getByRole('button', { name: 'Apply to WIPE' });
    await waitFor(() => { expect(apply).not.toBeDisabled(); }, { timeout: 6000 });
    await userEvent.click(apply);
    await waitFor(() => { expect(commandCount).toBe(1); });
    expect(bodies[0]).toMatchObject({ action: 'set_transition', transition: { kind: 'wipe', border_width: 0.05, border_color: '#ff0000' } });
  });

  // ADR-0112 §5: STING selects a stinger through a configured media player,
  // with the popover's parameters; AUTO's title names the stinger's own length.
  it('STING sends set_transition with the media player and the stinger parameters', async () => {
    const bodies: unknown[] = [];
    const engine: { selection?: Record<string, unknown> } = {};
    server.use(
      http.get('*/api/v1/media/players', () => HttpResponse.json([{ id: 'vt1', name: 'VT 1', body: { id: 'vt1' } }, { id: 'vt2', name: 'VT 2', body: { id: 'vt2' } }])),
      http.get('*/api/v1/switcher/me1', () => { polls += 1; return HttpResponse.json({ ...state, tick: state.tick + polls, ...(engine.selection ? { transition: engine.selection } : {}) }); }),
      http.post('*/api/v1/switcher/plan', () => HttpResponse.json({ can_take: true, class: 'class1', scene_version: 1 })),
      http.post('*/api/v1/switcher/commands/set_transition', async ({ request }) => { bodies.push(await request.json()); commandCount += 1; return HttpResponse.json({ operation_id: 'op-s', kind: 'set_transition' }, { status: 202 }); }),
    );
    page();
    const sting = await screen.findByRole('button', { name: 'STING' });
    await waitFor(() => { expect(sting).not.toBeDisabled(); }, { timeout: 6000 });
    // Parameters: the second player, a 3-frame pre-roll, a cut on frame 12 of 40.
    fireEvent.change(screen.getByRole('combobox', { name: 'Stinger media player' }), { target: { value: 'vt2' } });
    fireEvent.change(screen.getByRole('spinbutton', { name: 'Stinger pre-roll frames' }), { target: { value: '3' } });
    fireEvent.change(screen.getByRole('spinbutton', { name: 'Stinger clip frames' }), { target: { value: '40' } });
    fireEvent.change(screen.getByRole('spinbutton', { name: 'Stinger trigger point frame' }), { target: { value: '12' } });
    fireEvent.change(screen.getByRole('spinbutton', { name: 'Stinger mix frames' }), { target: { value: '1' } });
    await userEvent.click(sting);
    await waitFor(() => { expect(commandCount).toBe(1); });
    expect(screen.queryByRole('button', { name: 'Confirm take' })).not.toBeInTheDocument();
    expect(bodies[0]).toMatchObject({ action: 'set_transition', transition: { kind: 'stinger', player: 'vt2', pre_roll: 3, clip_duration: 40, trigger_point: 12, mix_rate: 1 } });
    expect(bodies[0]).not.toHaveProperty('duration_frames');
    // The engine applied it: STING is pressed. This test never resolves op-s
    // with a tracked outcome event, so the desk stays genuinely blocked on
    // that unresolved operation (#647-r7 item 2: AUTO's title while blocked
    // names the same reason the "Controls disabled" banner shows, not the
    // frame count a disabled control cannot honour).
    engine.selection = { kind: 'stinger', player: 'vt2', pre_roll: 3, clip_duration: 40, trigger_point: 12, mix_rate: 1 };
    await waitFor(() => { expect(sting).toHaveAttribute('aria-pressed', 'true'); }, { timeout: 6000 });
    expect(screen.getByRole('button', { name: 'AUTO' }).title).toContain('AUTO — Operation outcome pending or unknown');
  });

  it('STING is refused locally when the mix would end after the clip', async () => {
    server.use(http.get('*/api/v1/media/players', () => HttpResponse.json([{ id: 'vt1', name: 'VT 1', body: { id: 'vt1' } }])));
    page();
    const sting = await screen.findByRole('button', { name: 'STING' });
    await waitFor(() => { expect(sting).not.toBeDisabled(); }, { timeout: 6000 });
    fireEvent.change(screen.getByRole('spinbutton', { name: 'Stinger trigger point frame' }), { target: { value: '45' } });
    expect(sting).toBeDisabled();
    expect(sting.title).toContain('The mix must end inside the clip');
    expect(screen.getByTestId('stinger-reason').textContent).toContain('The mix must end inside the clip');
    fireEvent.change(screen.getByRole('spinbutton', { name: 'Stinger trigger point frame' }), { target: { value: '1001' } });
    expect(sting.title).toContain('1–1000');
    expect(commandCount).toBe(0);
  });
});
