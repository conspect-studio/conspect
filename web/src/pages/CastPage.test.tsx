// CastPage over MSW: the browser-cast section (feed picker, empty state,
// unsupported browser, default-receiver notice, "show something else" take)
// and the engine-side section (discovery scan, TXT names, sessions, volume).
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { fireEvent, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { http, HttpResponse } from 'msw';
import type { JsonBodyType } from 'msw';
import { createStrictServer } from '../test/strictServer';

import { MemoryRouter, Link } from 'react-router-dom';
import { render } from '@testing-library/react';
import { TestProviders } from '../test/render';
import { CastPage } from './CastPage';
import { renderWithProviders } from '../test/render';
import { resetCastSdkLoaderForTests } from '../cast/sdkLoader';
import { installMemoryStorage } from '../cast/testApi';
import { installMockCastSdk } from '../cast/testMocks';

const BASE = 'http://localhost:3000';
let lastStartBody: unknown = null;
const starts: unknown[] = [];
let lastVolumeBody: unknown = null;
let deletes: string[] = [];
let scans = 0;
let saves: unknown[] = [];
const takes: { body: unknown; key: string | null }[] = [];

async function openBrowser(user: ReturnType<typeof userEvent.setup>): Promise<void> {
  await user.click(await screen.findByRole('button', { name: /Cast from this browser/ }));
}

const session = {
  address: '[2001:db8::5]:8009',
  id: 'cast-session-1',
  media_url: 'https://engine.example/cast/<redacted>/master.m3u8',
  name: 'Lobby TV',
  output: 'cast-1',
  state: 'ONLINE',
  player_state: 'PLAYING',
  last_report: { received_unix_ms: 1, report: { state: 'playing', stats: { width: 1920, height: 1080, latency_s: 7.5 } } },
};

function config(
  appId: string | null,
  outputs: { id: string; active: boolean; ready: boolean; streams: number }[] = [{ id: 'cast-1', active: false, ready: true, streams: 0 }],
): JsonBodyType {
  return { receiver_app_id: appId, receiver_path: '/cast/receiver/', namespace: 'urn:x-cast:studio.conspect.cast', outputs };
}

const server = createStrictServer(
  http.get(`${BASE}/api/v1/cast/config`, () => HttpResponse.json(config('8E05190C'))),
  http.get(`${BASE}/api/v1/cast/streams`, () => HttpResponse.json([])),
  http.get(`${BASE}/api/v1/switcher/me1`, () => HttpResponse.json({ error: 'none' }, { status: 404 })),
  http.get(`${BASE}/api/v1/layouts`, () => HttpResponse.json([])),
  http.get(`${BASE}/api/v1/sources`, () =>
    HttpResponse.json([
      { id: 'cam1', name: 'Studio camera', body: { kind: 'hls', url: 'https://example.test/a.m3u8' } },
      { id: 'cam2', name: 'Roof camera', body: { kind: 'hls', url: 'https://example.test/b.m3u8' } },
    ]),
  ),
  http.post(`${BASE}/api/v1/routing/output/take`, async ({ request }) => {
    takes.push({ body: await request.json(), key: request.headers.get('Idempotency-Key') });
    return HttpResponse.json({ operation_id: 'op-take-1', status: 'accepted' }, { status: 202 });
  }),
  // Live stills of what the TV shows: the engine serves none in these tests.
  http.get(`${BASE}/api/v1/preview/program.jpg`, () => new HttpResponse(null, { status: 404 })),
  http.get(`${BASE}/api/v1/preview/inputs/:id`, () => new HttpResponse(null, { status: 404 })),
  http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([session])),
  http.post(`${BASE}/api/v1/cast/sessions`, async ({ request }) => {
    lastStartBody = await request.json();
    starts.push(lastStartBody);
    return HttpResponse.json(session, { status: 201 });
  }),
  http.delete(`${BASE}/api/v1/cast/sessions/:id`, ({ params }) => {
    deletes.push(String(params.id));
    return new HttpResponse(null, { status: 204 });
  }),
  http.post(`${BASE}/api/v1/cast/sessions/:id/volume`, async ({ request }) => {
    lastVolumeBody = await request.json();
    return HttpResponse.json({ kind: 'cast-volume', operation_id: 'op-vol-1' }, { status: 202 });
  }),
  http.post(`${BASE}/api/v1/cast/sessions/:id/save`, async ({ request }) => {
    saves.push(await request.json());
    return HttpResponse.json({ id: 'cast-lobby' }, { status: 201 });
  }),
  http.post(`${BASE}/api/v1/discovery/devices/scan`, () => {
    scans += 1;
    return HttpResponse.json({ operation_id: 'op-scan', budget_ms: 500, note: '', service_types: [] }, { status: 202 });
  }),
  http.get(`${BASE}/api/v1/discovery/devices`, () =>
    HttpResponse.json([
      {
        key: 'svc-1',
        name: 'Chromecast-abc123',
        host: 'living-room.local.',
        driver_kind: 'cast',
        service_type: '_googlecast._tcp',
        port: 8009,
        primary_address: '[2001:db8::9]:8009',
        endpoints: [{ address: '[2001:db8::9]:8009', family: 'ipv6' }],
        last_seen_unix_ns: 1,
        txt: [
          { key: 'fn', value: 'Living Room' },
          { key: 'md', value: 'Chromecast Ultra' },
        ],
      },
      {
        key: 'svc-2',
        name: 'A Camera',
        host: 'cam.local.',
        driver_kind: 'ndi-source',
        service_type: '_ndi._tcp',
        port: 5961,
        primary_address: '[2001:db8::2]:5961',
        endpoints: [],
        last_seen_unix_ns: 1,
        txt: [],
      },
    ]),
  ),
);

beforeEach(() => {
  installMemoryStorage();
  resetCastSdkLoaderForTests();
  installMockCastSdk();
});
afterEach(() => {
  server.resetHandlers();
  lastStartBody = null;
  starts.length = 0;
  lastVolumeBody = null;
  deletes = [];
  scans = 0;
  saves = [];
  takes.length = 0;
  delete window.cast;
  delete window.chrome;
  delete window.__onGCastApiAvailable;
});

describe('CastPage — from this browser', () => {
  it('offers Program and every readable source (no Preview/Clean without a switcher)', async () => {
    const user = userEvent.setup();
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await openBrowser(user);
    const select = await screen.findByLabelText('What to cast');
    await within(select).findByRole('option', { name: 'Studio camera' });
    const names = within(select).getAllByRole('option').map((o) => o.textContent);
    expect(names).toEqual(['Program', 'Studio camera', 'Roof camera']);
    expect(await screen.findByRole('button', { name: 'Cast: Program' })).toBeInTheDocument();
    expect(screen.queryByText(/never falls back/)).not.toBeInTheDocument();
    expect(await screen.findByText('Receiver: Conspect (8E05190C)')).toBeInTheDocument();
  });

  it('shows an error (no silent Default Media Receiver) when no receiver app id is configured', async () => {
    server.use(http.get(`${BASE}/api/v1/cast/config`, () => HttpResponse.json(config(null))));
    const user = userEvent.setup();
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await openBrowser(user);
    expect(await screen.findByText(/never falls back to Google's Default Media Receiver/)).toBeInTheDocument();
  });

  it('explains how to add a cast output when none is configured', async () => {
    server.use(http.get(`${BASE}/api/v1/cast/config`, () => HttpResponse.json(config('8E05190C', []))));
    const user = userEvent.setup();
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await openBrowser(user);
    expect(await screen.findByText(/No cast output is configured/)).toBeInTheDocument();
    expect(screen.getByLabelText('Configuration snippet')).toHaveTextContent('kind = "cast"');
    expect(screen.queryByRole('button', { name: /^Cast: / })).not.toBeInTheDocument();
  });

  it('says Cast needs Chrome or Edge on an unsupported browser', async () => {
    delete window.chrome;
    const user = userEvent.setup();
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await openBrowser(user);
    expect(await screen.findByText('Cast needs Chrome or Edge on a computer or Android.')).toBeInTheDocument();
  });

  it('"Show something else" takes the cast output once, with an Idempotency-Key', async () => {
    const user = userEvent.setup();
    server.use(
      http.post(`${BASE}/api/v1/cast/streams`, () =>
        HttpResponse.json(
          {
            id: 'cs-1', output: 'cast-1', feed: { bus: 'program' }, path: '/cast/tok/master.m3u8',
            content_type: 'application/vnd.apple.mpegurl', hls_segment_format: 'fmp4', hls_video_segment_format: 'fmp4',
            ready: true, segments: 9, expires_unix_ms: 0, fetches: { playlists: 0, segments: 0, cast_device: false },
          },
          { status: 201 },
        ),
      ),
    );
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await openBrowser(user);
    const cast = await screen.findByRole('button', { name: 'Cast: Program' });
    await waitFor(() => {
      expect(cast).toBeEnabled();
    });
    await user.click(cast);
    const other = await screen.findByLabelText('Show something else');
    await user.selectOptions(other, 'src:cam2');
    await waitFor(() => {
      expect(takes).toHaveLength(1);
    });
    expect(takes[0]?.body).toMatchObject({ target: { kind: 'output', output: 'cast-1', stream: 'video' }, feed: { source: 'cam2' } });
    expect(takes[0]?.key).toMatch(/^[0-9a-f-]{36}$/);
  });
});

describe('CastPage — from the engine', () => {
  it('lists live displays by plain status, never an internal id', async () => {
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    expect(await screen.findByText('Lobby TV')).toBeInTheDocument();
    expect(screen.getByText('Playing')).toBeInTheDocument();
    expect(screen.getByText('No auto-reconnect')).toBeInTheDocument();
    expect(screen.queryByText('cast-session-1')).not.toBeInTheDocument();
  });

  it('shows the empty state with a start action', async () => {
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([])));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    expect(await screen.findByText('No displays yet')).toBeInTheDocument();
  });

  it('shows a retryable error when sessions fail to load', async () => {
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json({ title: 'Boom', status: 500 }, { status: 500 })));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    expect(await screen.findByText('We couldn’t load your displays.')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Try again' })).toBeInTheDocument();
  });

  it('shows the reconnect countdown, reason and auto-reconnect, with no Retry now', async () => {
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([
      { ...session, name: 'Studio TV', player_state: 'idle', maintain: true, feed: { bus: 'program' },
        retry: { attempt: 2, delay_seconds: 30, next_retry_unix_ms: Date.now() + 24_000, reason: 'network' } },
    ])));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    expect(await screen.findByText(/Retry in 2\ds/)).toBeInTheDocument();
    expect(screen.getByText('Network unavailable')).toBeInTheDocument();
    expect(screen.getByText('Auto-reconnect on')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: /Retry now/ })).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Cancel retries/ })).toBeInTheDocument();
  });

  it('offers Cast again only for a stopped display whose feed is known', async () => {
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([
      { ...session, id: 's-a', name: 'Kitchen', player_state: 'idle', last_report: null, feed: { bus: 'preview' } },
      { ...session, id: 's-b', name: 'Hall', player_state: 'idle', last_report: null },
    ])));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await screen.findByText('Kitchen');
    expect(screen.getAllByRole('button', { name: /^Cast again/ })).toHaveLength(1);
  });

  it('asks for confirmation before stopping, then deletes the session', async () => {
    const user = userEvent.setup();
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Stop: Lobby TV' }));
    const dialog = await screen.findByRole('dialog', { name: /Stop casting to/ });
    expect(deletes).toEqual([]);
    await user.click(within(dialog).getByRole('button', { name: 'Keep playing' }));
    expect(deletes).toEqual([]);
    await user.click(screen.getByRole('button', { name: 'Stop: Lobby TV' }));
    await user.click(within(await screen.findByRole('dialog')).getByRole('button', { name: 'Stop casting' }));
    await waitFor(() => { expect(deletes).toEqual(['cast-session-1']); });
  });

  it('unescapes mDNS names for display and for the session request', async () => {
    const user = userEvent.setup();
    server.use(http.get(`${BASE}/api/v1/discovery/devices`, () => HttpResponse.json([
      { key: 'svc-1', name: 'Chromecast', host: 'a.local.', driver_kind: 'cast', service_type: '_googlecast._tcp', port: 8009, primary_address: '[2001:db8::9]:8009', endpoints: [], last_seen_unix_ns: 1, txt: [{ key: 'fn', value: 'Living\\032Room' }] },
    ])));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Start a cast' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Living Room' }));
    await user.click(screen.getByRole('button', { name: /^Cast Program to 1 display/ }));
    await waitFor(() => { expect(starts).toEqual([{ address: '[2001:db8::9]:8009', name: 'Living Room', feed: { bus: 'program' } }]); });
  });

  const HUB = '0123456789abcdef0123456789abcdef';
  const display = (key: string, name: string, address: string, id: string) => ({
    key, name, host: 'a.local.', driver_kind: 'cast', service_type: '_googlecast._tcp', port: 8009, primary_address: address,
    endpoints: [], last_seen_unix_ns: 1, txt: [{ key: 'fn', value: name }, { key: 'id', value: id }],
  });
  const discover = (...rows: readonly ReturnType<typeof display>[]): void => {
    server.use(http.get(`${BASE}/api/v1/discovery/devices`, () => HttpResponse.json(rows)));
  };

  it('keeps the chosen display when it moves and another takes its address', async () => {
    const user = userEvent.setup();
    discover(display('a', 'Lobby hub', '[2001:db8::9]:8009', HUB.toUpperCase()));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Start a cast' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Lobby hub' }));
    discover(display('b', 'Other', '[2001:db8::9]:8009', 'f'.repeat(32)), display('a', 'Lobby hub', '[2001:db8::10]:8009', HUB));
    const rescan = await screen.findByRole('button', { name: 'Rescan' }, { timeout: 3000 });
    await user.click(rescan);
    const other = await screen.findByRole('checkbox', { name: 'Other' }, { timeout: 3000 });
    expect(other).not.toBeChecked();
    await user.click(screen.getByRole('button', { name: /^Cast Program to 1 display/ }));
    await waitFor(() => { expect(starts).toEqual([{ address: '[2001:db8::10]:8009', receiver_id: HUB, name: 'Lobby hub', feed: { bus: 'program' } }]); });
  });

  it('refuses displays whose id is duplicated or malformed', async () => {
    const user = userEvent.setup();
    discover(
      display('a', 'One', '[2001:db8::9]:8009', HUB),
      display('b', 'Two', '[2001:db8::10]:8009', HUB),
      display('c', 'Three', '[2001:db8::11]:8009', 'nonsense'),
    );
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Start a cast' }));
    for (const name of ['One', 'Two', 'Three']) {
      expect(await screen.findByRole('checkbox', { name })).toBeDisabled();
    }
    expect(screen.getAllByText('Identity conflict')).toHaveLength(3);
    expect(screen.getByRole('button', { name: /^Cast Program to/ })).toBeDisabled();
  });

  it('casts one feed to several displays, sending maintain only when chosen', async () => {
    const user = userEvent.setup();
    server.use(http.get(`${BASE}/api/v1/discovery/devices`, () => HttpResponse.json([
      { key: 'svc-1', name: 'One', host: 'one.local.', driver_kind: 'cast', service_type: '_googlecast._tcp', port: 8009, primary_address: '[2001:db8::9]:8009', endpoints: [], last_seen_unix_ns: 1, txt: [{ key: 'fn', value: 'Living Room' }] },
      { key: 'svc-3', name: 'Three', host: 'three.local.', driver_kind: 'cast', service_type: '_googlecast._tcp', port: 8009, primary_address: '[2001:db8::10]:8009', endpoints: [], last_seen_unix_ns: 1, txt: [{ key: 'fn', value: 'Kitchen' }] },
    ])));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Start a cast' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Living Room' }));
    await user.click(screen.getByRole('checkbox', { name: 'Kitchen' }));
    await user.click(screen.getByRole('checkbox', { name: /Reconnect automatically/ }));
    await user.click(screen.getByRole('button', { name: 'Cast Program to 2 displays' }));
    await waitFor(() => { expect(starts).toHaveLength(2); });
    expect(starts).toEqual([
      { address: '[2001:db8::9]:8009', name: 'Living Room', feed: { bus: 'program' }, maintain: true },
      { address: '[2001:db8::10]:8009', name: 'Kitchen', feed: { bus: 'program' }, maintain: true },
    ]);
    expect(scans).toBe(1);
  });

  it('keeps a failed display selected for retry', async () => {
    const user = userEvent.setup();
    server.use(http.post(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json({ title: 'Offline', status: 409 }, { status: 409 })));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Start a cast' }));
    const receiver = await screen.findByRole('checkbox', { name: 'Living Room' });
    await user.click(receiver);
    await user.click(screen.getByRole('button', { name: /^Cast Program to 1 display/ }));
    expect(await screen.findByText(/Living Room: Offline/)).toBeInTheDocument();
    expect(receiver).toBeChecked();
  });

  it.each([
    ['refused-feed-not-fresh', 409, 'The source has no picture: check it', /The source has no picture yet\. Try again in a few seconds\./],
    ['cast-no-public-base', 409, 'set control.cast_media_base', /no public https address/],
    ['cast-feed-changed', 409, 'changed', /changed to another feed/],
    ['cast-capacity', 409, 'Every cast output is in use: add one', /Every cast output is in use/],
    ['cast-capacity', 409, 'This display plays 1280x720 at most, and every cast output of that size is in use', /This display plays 1280x720 at most/],
    ['cast-unavailable', 409, 'This display requires a Cast output at 1280x720 or below', /no usable cast output of that size/],
    ['cast-unavailable', 409, 'the cast directory is not writable', /no usable cast output\. the cast directory is not writable/],
    ['conflict', 409, 'The receiver already has an engine session', /The receiver already has an engine session/],
    ['validation', 422, 'address "tv" did not resolve', /address "tv" did not resolve/],
    ['too-many-requests', 429, 'too many takes', /Too many cast requests/],
  ])('shows why a start was refused: %s (%i, %s)', async (reason, status, detail, sentence) => {
    const user = userEvent.setup();
    server.use(http.post(`${BASE}/api/v1/cast/sessions`, () =>
      HttpResponse.json({ type: `/problems/${reason}`, title: 'Cast refused', status, detail }, { status })));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Start a cast' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Living Room' }));
    await user.click(screen.getByRole('button', { name: /^Cast Program to 1 display/ }));
    const failure = await screen.findByText(/^Living Room: /);
    expect(failure).toHaveTextContent(sentence);
    expect(failure).not.toHaveTextContent('Cast refused');
  });

  it('says that the server was not reached when the start request fails', async () => {
    const user = userEvent.setup();
    server.use(http.post(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.error()));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Start a cast' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Living Room' }));
    await user.click(screen.getByRole('button', { name: /^Cast Program to 1 display/ }));
    expect(await screen.findByText(/Living Room: Could not reach the server/)).toBeInTheDocument();
  });

  it('adds a display by address', async () => {
    const user = userEvent.setup();
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Start a cast' }));
    await user.click(screen.getByRole('button', { name: 'Add by address' }));
    await user.click(screen.getByLabelText('Display address'));
    await user.paste('[2001:db8::77]:8009');
    await user.click(screen.getByRole('button', { name: 'Add display' }));
    await user.click(screen.getByRole('button', { name: /^Cast Program to 1 display/ }));
    await waitFor(() => { expect(lastStartBody).toEqual({ address: '[2001:db8::77]:8009', name: '[2001:db8::77]:8009', feed: { bus: 'program' } }); });
  });

  it('sets the volume from the display settings, with details one click away', async () => {
    const user = userEvent.setup();
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Cast settings: Lobby TV' }));
    const dialog = await screen.findByRole('dialog');
    fireEvent.change(within(dialog).getByRole('slider'), { target: { value: '35' } });
    await user.click(within(dialog).getByRole('button', { name: 'Set volume' }));
    await waitFor(() => { expect(lastVolumeBody).toEqual({ level_percent: 35 }); });
    await user.click(within(dialog).getByText('Details'));
    expect(within(dialog).getByText('PLAYING · 1920×1080 · 7.5 s')).toBeInTheDocument();
  });

  it('rescans on demand', async () => {
    const user = userEvent.setup();
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Start a cast' }));
    await waitFor(() => { expect(scans).toBe(1); });
    const rescan = await screen.findByRole('button', { name: 'Rescan' }, { timeout: 3000 });
    await waitFor(() => { expect(rescan).toBeEnabled(); }, { timeout: 3000 });
    await user.click(rescan);
    await waitFor(() => { expect(scans).toBe(2); });
  });

  it('saves a display as a device from its settings', async () => {
    const user = userEvent.setup();
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([session])));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Cast settings: Lobby TV' }));
    const dialog = await screen.findByRole('dialog');
    await user.click(within(dialog).getByText('Keep this display'));
    await user.click(within(dialog).getByRole('button', { name: 'Save as device' }));
    expect(saves).toEqual([]);
    await user.click(within(dialog).getByLabelText('Device id'));
    await user.paste('cast-lobby');
    await user.click(within(dialog).getByRole('button', { name: 'Save as device' }));
    await waitFor(() => { expect(saves).toEqual([{ device_id: 'cast-lobby', display_name: 'Lobby TV' }]); });
  });

  it('cast again stops the old session, then starts the new one', async () => {
    const user = userEvent.setup();
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([
      { ...session, player_state: 'idle', last_report: null, feed: { bus: 'preview' } },
    ])));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Cast again: Lobby TV' }));
    await user.click(await screen.findByRole('button', { name: /^Cast .* to 1 display/ }));
    await waitFor(() => { expect(starts).toHaveLength(1); });
    expect(deletes).toEqual(['cast-session-1']);
  });

  it('cast again keeps an older session selected when discovery now identifies its display', async () => {
    const user = userEvent.setup();
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([
      { ...session, player_state: 'idle', last_report: null, feed: { bus: 'preview' } },
    ])));
    discover(display('a', 'Lobby hub', session.address, HUB));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Cast again: Lobby TV' }));
    const choice = await screen.findByRole('checkbox', { name: 'Lobby hub' });
    expect(choice).toBeChecked();
    await user.click(choice);
    expect(choice).not.toBeChecked();
    await user.click(choice);
    await user.click(screen.getByRole('button', { name: /^Cast .* to 1 display/ }));
    await waitFor(() => { expect(starts).toEqual([expect.objectContaining({ address: session.address, receiver_id: HUB })]); });
    expect(deletes).toEqual(['cast-session-1']);
  });

  it('cast again never passes an identified choice to another display at its old address', async () => {
    const user = userEvent.setup();
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([
      { ...session, receiver_id: HUB, player_state: 'idle', last_report: null, feed: { bus: 'preview' } },
    ])));
    const unnamed = display('b', 'Newcomer', session.address, HUB);
    discover({ ...unnamed, txt: unnamed.txt.filter((record) => record.key !== 'id') });
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Cast again: Lobby TV' }));
    expect(await screen.findByRole('checkbox', { name: 'Newcomer' })).not.toBeChecked();
    expect(screen.getByRole('checkbox', { name: 'Lobby TV' })).toBeChecked();
    await user.click(screen.getByRole('button', { name: /^Cast .* to 1 display/ }));
    await waitFor(() => { expect(starts).toEqual([expect.objectContaining({ receiver_id: HUB, name: 'Lobby TV' })]); });
  });

  it('stops the previous session once when two chosen displays match it', async () => {
    const user = userEvent.setup();
    server.use(
      http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([
        { ...session, receiver_id: HUB, player_state: 'idle', last_report: null, feed: { bus: 'preview' } },
      ])),
      http.delete(`${BASE}/api/v1/cast/sessions/:id`, ({ params }) => {
        deletes.push(String(params.id));
        return new HttpResponse(null, { status: deletes.length === 1 ? 204 : 404 });
      }),
    );
    const unnamed = display('b', 'Newcomer', session.address, HUB);
    discover({ ...unnamed, txt: unnamed.txt.filter((record) => record.key !== 'id') });
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    await user.click(await screen.findByRole('button', { name: 'Cast again: Lobby TV' }));
    await user.click(await screen.findByRole('checkbox', { name: 'Newcomer' }));
    await user.click(screen.getByRole('button', { name: /^Cast .* to 2 displays/ }));
    await waitFor(() => { expect(starts).toHaveLength(2); });
    expect(deletes).toEqual(['cast-session-1']);
  });

  it('offers a display again after the engine gave its session up', async () => {
    const user = userEvent.setup();
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([
      { ...session, receiver_id: HUB, player_state: 'unreachable', state: 'UNREACHABLE', idle_reason: 'x', ended: true, last_report: null, feed: { bus: 'preview' } },
    ])));
    discover(display('a', 'Lobby hub', session.address, HUB));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    expect(await screen.findByText('Problem')).toBeInTheDocument();
    expect(screen.getByText('The engine could not reach the display.')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /^Cast again/ })).toBeInTheDocument();
    await user.click(screen.getByRole('button', { name: 'Start a cast' }));
    expect(await screen.findByRole('checkbox', { name: 'Lobby hub' })).toBeEnabled();
  });

  it('shows a display that another sender took as ended, not as paused', async () => {
    server.use(http.get(`${BASE}/api/v1/cast/sessions`, () => HttpResponse.json([
      { ...session, player_state: 'preempted', ended: true, last_report: null, feed: { bus: 'preview' } },
    ])));
    renderWithProviders(<MemoryRouter><CastPage /></MemoryRouter>);
    expect(await screen.findByText('Another sender took the display.')).toBeInTheDocument();
    expect(screen.queryByText(/Display in use/)).not.toBeInTheDocument();
    expect(screen.getByRole('button', { name: /^Cast again/ })).toBeInTheDocument();
  });

  it('a same-page navigation to ?feed= or ?view=browser re-targets the page, and bare /cast is the overview', async () => {
    const user = userEvent.setup();
    render(
      <TestProviders>
        <MemoryRouter initialEntries={['/cast']}>
          <Link to="/cast?feed=bus%3Aprogram">go-program</Link>
          <Link to="/cast?view=browser">go-browser</Link>
          <Link to="/cast">go-overview</Link>
          <CastPage />
        </MemoryRouter>
      </TestProviders>,
    );
    expect(await screen.findByText('Your displays')).toBeInTheDocument();
    await user.click(screen.getByText('go-program'));
    expect(await screen.findByRole('heading', { name: 'Start a cast' })).toBeInTheDocument();
    await user.click(screen.getByText('go-overview'));
    expect(await screen.findByText('Your displays')).toBeInTheDocument();
    await user.click(screen.getByText('go-browser'));
    expect((await screen.findAllByRole('heading', { name: 'Cast from this browser' })).length).toBeGreaterThan(0);
  });

  it('opens the browser view directly from ?view=browser', async () => {
    render(<TestProviders><MemoryRouter initialEntries={['/cast?view=browser']}><CastPage /></MemoryRouter></TestProviders>);
    expect(await screen.findByRole('button', { name: 'Back to Cast' })).toBeInTheDocument();
  });
});
