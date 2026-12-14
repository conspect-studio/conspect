import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fireEvent, screen, waitFor } from '@testing-library/react';
import { renderWithProviders } from '../test/render';
import { SearchMetadata } from './SearchMetadata';
import { clearMetadata, getMetadata, searchMetadata } from './api';

vi.mock('./api', () => ({ searchMetadata: vi.fn(), getMetadata: vi.fn(), clearMetadata: vi.fn() }));
vi.mock('./RecordView', () => ({ RecordView: () => <div>Full record view</div> }));

const hit = {
  id: 2,
  source: 'cam',
  epoch: 'epoch',
  pts_ns: '9007199254740993123',
  utc_ms: 1_800_000_000_000,
  summary: 'Green field',
  score: 0.8,
};
const detail = {
  ...hit,
  record: {
    summary: 'Green field',
    scene: {},
    objects: [],
    text: [],
    relations: [],
    events: [],
    classification: null,
  },
};

describe('SearchMetadata', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(searchMetadata).mockResolvedValue([hit]);
    vi.mocked(getMetadata).mockResolvedValue(detail);
    vi.mocked(clearMetadata).mockResolvedValue(1);
  });

  it('searches, expands details, and downloads exact metadata', async () => {
    renderWithProviders(<SearchMetadata source="cam" />);
    fireEvent.change(screen.getByLabelText('Search descriptions and text'), { target: { value: 'green' } });
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    expect(await screen.findByText('Green field')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: /Show details/ }));
    expect(await screen.findByText('Full record view')).toBeTruthy();
    const create = vi.spyOn(URL, 'createObjectURL').mockReturnValue('blob:test');
    const revoke = vi.spyOn(URL, 'revokeObjectURL').mockImplementation(() => undefined);
    fireEvent.click(screen.getByRole('button', { name: 'Export JSON metadata' }));
    expect(create).toHaveBeenCalled();
    expect(revoke).toHaveBeenCalled();
  });

  it('requires confirmation before deleting source metadata', async () => {
    renderWithProviders(<SearchMetadata source="cam" />);
    fireEvent.click(screen.getByRole('button', { name: /Delete cam metadata/ }));
    expect(clearMetadata).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('button', { name: 'Delete metadata' }));
    await waitFor(() => {
      expect(clearMetadata).toHaveBeenCalledOnce();
    });
  });

  it('reports invalid date ranges without searching', () => {
    renderWithProviders(<SearchMetadata source="cam" />);
    fireEvent.change(screen.getByLabelText('From · UTC'), { target: { value: '2026-12-15T10:00' } });
    fireEvent.change(screen.getByLabelText('Until · UTC'), { target: { value: '2026-12-14T10:00' } });
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    expect(screen.getByRole('alert').textContent).toMatch(/must be|after/i);
    expect(searchMetadata).not.toHaveBeenCalled();
  });
});
