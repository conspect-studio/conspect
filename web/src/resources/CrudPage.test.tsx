import { afterEach, describe, expect, it, vi } from 'vitest';
import { screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { CrudPage } from './CrudPage';
import type { CrudPageProps } from './CrudPage';
import { renderWithProviders } from '../test/render';

const removeSource = vi.fn();
afterEach(() => { vi.unstubAllGlobals(); removeSource.mockClear(); });
vi.mock('./queries', () => ({
  ApiError: Error,
  useSaveResource: () => ({ mutate: vi.fn(), isPending: false }),
  useDeleteResource: () => ({ mutate: removeSource, isPending: false }),
}));
vi.mock('./api', () => ({ getResource: vi.fn(() => Promise.resolve({ record: {} })) }));

const row = { id: 'camera', name: 'Camera' };
const props: CrudPageProps<typeof row, string, 'name'> = {
  kind: 'sources', title: 'Sources', description: 'Inputs', newLabel: 'New source',
  dialogCreateTitle: 'New source', dialogEditTitle: 'Edit source', dialogDescription: 'Input form',
  caption: 'Configured sources', emptyMessage: <>No sources configured.</>, list: [row],
  isPending: false, isError: false, errorMessage: undefined, loadingMessage: 'Loading sources',
  errorPrefix: 'Could not load sources', savedDescription: 'Stored', deletedDescription: 'Removed',
  columns: () => [{ accessorKey: 'name', header: 'Name', cell: (ctx) => ctx.row.original.name }],
  emptyForm: () => '', formFromRecord: () => 'Camera', validate: () => ({}),
  toSaveVars: () => ({ id: 'camera', create: true, input: { name: 'Camera', body: {} } }),
  rowId: (item) => item.id, rowName: (item) => item.name, renderFields: () => <input aria-label="Name" />,
};

describe('CrudPage optional item renderer', () => {
  it('keeps the default table and caption without an override', () => {
    renderWithProviders(<CrudPage {...props} />);
    expect(screen.getByRole('table')).toHaveAccessibleName('Configured sources');
    expect(screen.getByRole('cell', { name: 'Camera' })).toBeInTheDocument();
  });

  it('opts into portalled dialog styling without changing default pages', async () => {
    renderWithProviders(<CrudPage {...props} dialogClassName="sources-dialog-controls" />);
    await userEvent.click(screen.getByRole('button', { name: 'New source' }));
    expect(await screen.findByRole('dialog')).toHaveClass('sources-dialog-controls');
    await userEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  });

  it('passes the original rows and CRUD callbacks to the renderer', async () => {
    const renderer = vi.fn((rows: readonly typeof row[], edit: (item: typeof row) => void, remove: (item: typeof row) => void) => (
      <><button onClick={() => { edit(rows[0]!); }}>Card edit</button><button onClick={() => { remove(rows[0]!); }}>Card delete</button></>
    ));
    renderWithProviders(<CrudPage {...props} renderItems={renderer} />);
    expect(renderer.mock.calls[0]?.[0]).toBe(props.list);
    expect(screen.queryByRole('table')).not.toBeInTheDocument();
    await userEvent.click(screen.getByText('Card edit'));
    expect(await screen.findByRole('dialog', { name: 'Edit source' })).toBeInTheDocument();
    await userEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    await userEvent.click(screen.getByText('Card delete'));
    expect(await screen.findByRole('dialog', { name: 'Delete this resource?' })).toBeInTheDocument();
  });

  it.each([200, 412, 503])('requires a separate delete after audio reassignment (%i)', async (status) => {
    const route = { input_id: row.id, target_track: 'us-fox', channels: { kind: 'stereo' },
      gain_db: -3, mute: false, include_in_program_bus: false };
    const other = { ...route, input_id: 'busy', target_track: 'news' };
    const routing = { sample_rate_hz: 48000, routes: [other, route] };
    let current = routing;
    const puts: RequestInit[] = [];
    vi.stubGlobal('fetch', vi.fn(async (_url: string, init: RequestInit) => {
      if (status === 503 && puts.length > 0) return new Response(null, { status });
      if (init.method === 'PUT') {
        puts.push(init);
        if (status === 412) return Response.json({ status, title: 'Stale route' }, { status });
        current = await new Response(init.body).json() as typeof routing;
      }
      return Response.json({ configured: true, routing: current, selectable_tracks: ['news', 'us-fox'] },
        { headers: { ETag: current === routing ? '"7"' : '"8"', 'X-Multiview-Apply': 'partial' } });
    }));
    renderWithProviders(<CrudPage {...props} list={[row, { ...row, id: 'backup' }, { ...row, id: 'busy' }]}
      renderItems={(_, __, remove) => <button onClick={() => { remove(row); }}>Delete source</button>} />);
    await userEvent.click(screen.getByRole('button', { name: 'Delete source' }));
    const dialog = within(await screen.findByRole('dialog'));
    const select = await dialog.findByRole('combobox');
    expect(dialog.getByText(/us-fox/)).toBeInTheDocument();
    expect(dialog.queryByRole('option', { name: /busy/ })).toBeNull();
    const del = dialog.getByRole('button', { name: 'Delete' });
    expect(del).toBeDisabled();
    await userEvent.selectOptions(select, 'backup');
    await userEvent.click(dialog.getByRole('button', { name: 'Reassign audio' }));
    await waitFor(() => { expect(puts).toHaveLength(1); });
    expect(new Headers(puts[0]?.headers).get('If-Match')).toBe('"7"');
    expect(await new Response(puts[0]?.body).json()).toEqual({ ...routing, routes: [other, { ...route, input_id: 'backup' }] });
    expect(removeSource).not.toHaveBeenCalled();
    if (status === 503) {
      expect(await dialog.findByText(/Cannot verify audio routing/)).toBeInTheDocument();
      expect(del).toBeDisabled();
    } else if (status === 412) {
      expect(await dialog.findByRole('alert')).toBeInTheDocument();
      expect(del).toBeDisabled();
    } else {
      expect(await dialog.findByText(/not fully live/)).toBeInTheDocument();
      await waitFor(() => { expect(del).toBeEnabled(); });
      await userEvent.click(del);
      expect(removeSource).toHaveBeenCalledWith(row.id, expect.anything());
    }
  });

  it.each([
    { isPending: true, isError: false, list: [row], text: 'Loading sources' },
    { isPending: false, isError: true, list: [row], text: 'Could not load sources' },
    { isPending: false, isError: false, list: [], text: 'No sources configured.' },
  ])('retains scaffold state: $text', (state) => {
    const renderer = vi.fn(() => <p>Cards</p>);
    renderWithProviders(<CrudPage {...props} {...state} renderItems={renderer} />);
    expect(screen.getByText(state.text)).toBeInTheDocument();
    expect(renderer).not.toHaveBeenCalled();
  });
});
