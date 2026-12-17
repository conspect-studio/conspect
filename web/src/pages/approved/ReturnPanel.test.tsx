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
