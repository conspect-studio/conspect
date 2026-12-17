import { expect, it, vi } from 'vitest';
import { screen, fireEvent } from '@testing-library/react';
import { renderWithProviders } from '../../test/render';
import { createApiClient } from '../../api/client';
import type { OutputPatchView } from '../../api/patch';
import type { BusEntry } from '../../api/buses';
import { ReturnPanel } from './ReturnPanel';

const output = (id: string, source: { source: string } | { layout: string }): OutputPatchView => ({
  output: id, audio: [], subtitle: [], video: [{ slot: 0, live: true, source, path: 'P2', pending: null, degraded: false }],
});
const outputs = [output('out-1', { source: 'cam' }), output('out-2', { layout: 'News' })];
const sample = { width: 640, height: 360, tick: 5, submitted: 6 };
const entry: BusEntry = { label: 'Feed', selectable: false, address: { node: 'local', producer: { kind: 'output', id: 'out-1' }, plane: 'video', tap: { stage: 'formatted' } }, consumers: [], formatted: sample };
const layouts = [{ id: 'News', name: 'News', body: { cells: [{ id: 'left', source: { input_id: 'cam' } }, { id: 'right', source: {} }] } }];

const review = { change_class: 1, submission_enabled: true, review: 'a'.repeat(64), history_bytes: 1382400, sample, end_tick: 305 };
const accepted = { operation_id: '0f8fad5b-d9cb-469f-a165-70867728950e', finished: false, applied_tick: null };

function selectReturn() {
  fireEvent.click(screen.getByText('Temporary video return'));
  fireEvent.change(screen.getByLabelText('Encoder input'), { target: { value: 'out-1' } });
  fireEvent.change(screen.getByLabelText('Destination cell'), { target: { value: JSON.stringify(['out-2', 'News', 'right']) } });
  fireEvent.click(screen.getByRole('button', { name: 'Review return' }));
}

it('retires a refused review on HTTP 412 without offering a replay', async () => {
  const client = createApiClient();
  const post = vi.spyOn(client, 'POST')
    .mockResolvedValueOnce({ response: new Response(), data: review })
    .mockResolvedValueOnce({ response: new Response(null, { status: 412 }), error: { title: 'Stale review', detail: 'The wall changed.' } });
  renderWithProviders(<ReturnPanel client={client} outputs={outputs} layouts={layouts} entries={[entry]} locked={false} enabled />);
  selectReturn();
  fireEvent.click(await screen.findByRole('button', { name: 'Apply return' }));
  expect(await screen.findByRole('alert')).toHaveTextContent('Wall changed');
  expect(screen.getByRole('alert')).toHaveTextContent('The wall changed.');
  expect(screen.queryByText('Retry same return')).toBeNull();
  fireEvent.click(screen.getByText('Dismiss operation'));
  expect(screen.queryByText('Apply return')).toBeNull();
  expect(post).toHaveBeenCalledTimes(2);
});

it('keeps an applied return and its release control above the matrix outside the disclosure', async () => {
  const client = createApiClient();
  const banner = document.createElement('div');
  vi.spyOn(client, 'POST')
    .mockResolvedValueOnce({ response: new Response(), data: review })
    .mockResolvedValueOnce({ response: new Response(null, { status: 202 }), data: accepted });
  vi.spyOn(client, 'GET').mockResolvedValue({ response: new Response(), data: { ...accepted, applied_tick: 9 } });
  renderWithProviders(<ReturnPanel banner={banner} client={client} outputs={outputs} layouts={layouts} entries={[entry]} locked={false} enabled />);
  selectReturn();
  fireEvent.click(await screen.findByRole('button', { name: 'Apply return' }));
  await vi.waitFor(() => { expect(banner).toHaveTextContent('Applied at tick 9'); });
  expect(banner).toHaveTextContent('out-2');
  expect(banner).toHaveTextContent('News / right');
  expect(banner).toHaveTextContent('Release return');
});

it('honors the take lock and only retries the same reviewed operation after a lost response', async () => {
  const client = createApiClient();
  const post = vi.spyOn(client, 'POST')
    .mockResolvedValueOnce({ response: new Response(), data: review })
    .mockResolvedValueOnce({ response: new Response(), data: review })
    .mockRejectedValueOnce(new Error('lost response'))
    .mockResolvedValueOnce({ response: new Response(null, { status: 202 }), data: accepted });
  vi.spyOn(client, 'GET').mockResolvedValue({ response: new Response(), data: { ...accepted, applied_tick: 9 } });
  const release = vi.spyOn(client, 'DELETE').mockResolvedValue({ response: new Response(), data: { ...accepted, applied_tick: 9, finished: true } });
  const props = { client, outputs, layouts, entries: [entry], enabled: true, locked: false };
  const { rerender } = renderWithProviders(<ReturnPanel {...props} locked />);
  selectReturn();
  expect(await screen.findByText('1382400')).toBeVisible();
  expect(screen.queryByRole('button', { name: 'Apply return' })).toBeNull();
  rerender(<ReturnPanel {...props} />);
  expect(screen.queryByText('1382400')).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: 'Review return' }));
  fireEvent.click(await screen.findByRole('button', { name: 'Apply return' }));
  fireEvent.click(await screen.findByRole('button', { name: 'Retry same return' }));
  expect(await screen.findByText(/Applied at tick 9/)).toBeVisible();
  expect(post.mock.calls[2]).toEqual(post.mock.calls[3]);
  expect(post.mock.calls[2]?.[1]).toMatchObject({ params: { header: { 'If-Match': `"${review.review}"`, 'Idempotency-Key': expect.any(String) } } });
  rerender(<ReturnPanel {...props} entries={[]} enabled={false} />);
  fireEvent.click(screen.getByRole('button', { name: 'Release return' }));
  expect(await screen.findByText(/Lease released/)).toBeVisible();
  expect(release).toHaveBeenCalledWith('/api/v1/buses/returns/{id}', { params: { path: { id: accepted.operation_id } } });
});

it('distinguishes a terminal operation without boundary acceptance from an applied release', async () => {
  const client = createApiClient();
  vi.spyOn(client, 'POST')
    .mockResolvedValueOnce({ response: new Response(), data: review })
    .mockResolvedValueOnce({ response: new Response(null, { status: 202 }), data: accepted });
  vi.spyOn(client, 'GET').mockResolvedValue({ response: new Response(), data: { ...accepted, finished: true } });
  renderWithProviders(<ReturnPanel client={client} outputs={outputs} layouts={layouts} entries={[entry]} locked={false} enabled />);
  selectReturn();
  fireEvent.click(await screen.findByRole('button', { name: 'Apply return' }));
  expect(await screen.findByText(/Return not applied/)).toBeVisible();
  expect(screen.queryByText(/Queued|Lease released|Applied at tick/)).toBeNull();
  expect(screen.queryByRole('button', { name: 'Release return' })).toBeNull();
});

it('does not replay a lost submission after the safe retry window', async () => {
  const client = createApiClient();
  const post = vi.spyOn(client, 'POST')
    .mockResolvedValueOnce({ response: new Response(), data: review })
    .mockRejectedValueOnce(new Error('lost response'));
  renderWithProviders(<ReturnPanel client={client} outputs={outputs} layouts={layouts} entries={[entry]} locked={false} enabled />);
  selectReturn();
  fireEvent.click(await screen.findByRole('button', { name: 'Apply return' }));
  const retry = await screen.findByRole('button', { name: 'Retry same return' });
  const clock = vi.spyOn(Date, 'now').mockReturnValue(Date.now() + 240001);
  try {
    fireEvent.click(retry);
    expect(screen.getByText(/Retry window expired/)).toBeVisible();
    expect(post).toHaveBeenCalledTimes(2);
  } finally { clock.mockRestore(); }
});

it('offers settled formatted sources and empty cells only, invalidates a review on edit', async () => {
  const client = createApiClient();
  const post = vi.spyOn(client, 'POST').mockResolvedValue({ response: new Response(), data: {
    change_class: 1, submission_enabled: false, review: 'a'.repeat(64), history_bytes: 1382400, sample, end_tick: 305,
  } });
  renderWithProviders(<ReturnPanel client={client} outputs={outputs} layouts={layouts} entries={[entry]} locked={false} enabled />);
  fireEvent.click(screen.getByText('Temporary video return'));
  expect(screen.queryByText(/News.*left/)).toBeNull();
  fireEvent.change(screen.getByLabelText('Encoder input'), { target: { value: 'out-1' } });
  fireEvent.change(screen.getByLabelText('Destination cell'), { target: { value: JSON.stringify(['out-2', 'News', 'right']) } });
  fireEvent.click(screen.getByRole('button', { name: 'Review return' }));
  expect(await screen.findByText('1382400')).toBeVisible();
  expect(post).toHaveBeenCalledWith('/api/v1/buses/returns/plan', { body: { upstream: 'out-1', source: 'cam', destination: 'out-2', layout: 'News', cell: 'right', delay: 2, duration: 300 } });
  expect(screen.queryByRole('button', { name: 'Apply return' })).toBeNull();
  fireEvent.change(screen.getByLabelText('Delay (ticks)'), { target: { value: '3' } });
  expect(screen.queryByText('1382400')).toBeNull();
});
