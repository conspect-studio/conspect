import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, screen } from '@testing-library/react';
import { FastMonitor } from './FastMonitor';
import type { FastResult } from './api';
import { fastInspect, monitorSave, monitorStart, monitorStatus, monitorStop } from './api';
import { renderWithProviders } from '../test/render';

vi.mock('./api', () => ({ fastInspect: vi.fn(), monitorSave: vi.fn(), monitorStart: vi.fn(), monitorStatus: vi.fn(), monitorStop: vi.fn() }));

const reply: FastResult = {
  source: 'cam1', active: false, profile: 'live', phrase: '',
  latest: { pts_ns: '42', epoch: 'opaque-epoch', utc_ms: 1_700_000_000_000,
    objects: [{ label: 'person', score: 0.91, box: [.1, .2, .4, .8], track_id: 9 }],
    text: [{ text: 'EXIT', score: 0.8, box: [.01, .01, .1, .04] }], events: ['person entered'], alert: true, description: 'A person walks past an exit.' },
  diagnostics: { model: 'fast-yolo', provider: 'local', device: 'cuda', p50_ms: 20, p95_ms: 45, fps: 12, dropped: 0, warm: true, fallback: false },
  jpeg: 'YQ==',
};

describe('FastMonitor', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(fastInspect).mockResolvedValue(reply);
    vi.mocked(monitorSave).mockResolvedValue(17);
    vi.mocked(monitorStart).mockResolvedValue({ ...reply, active: true });
    vi.mocked(monitorStatus).mockResolvedValue({ ...reply, active: true });
    vi.mocked(monitorStop).mockResolvedValue({ ...reply, active: false });
  });
  it('sends the selected profile and phrase, then renders aligned frame, caption, detections and diagnostics', async () => {
    vi.mocked(monitorStatus).mockResolvedValue({ ...reply, active: false, latest: undefined });
    renderWithProviders(<FastMonitor source="cam1" />);
    await act(async () => { fireEvent.change(screen.getByLabelText('Profile'), { target: { value: 'news' } }); fireEvent.change(screen.getByLabelText('Alert phrase (optional)'), { target: { value: 'exit' } }); await Promise.resolve(); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Inspect frame' })); await Promise.resolve(); });
    expect(fastInspect).toHaveBeenCalledWith('cam1', 'news', 'exit', expect.any(AbortSignal), expect.any(Function));
    expect(screen.getByAltText('Live vision frame')).toBeTruthy();
    expect(screen.getByText('A person walks past an exit.')).toBeTruthy();
    expect(screen.getByText(/person · 91%/)).toBeTruthy();
    fireEvent.click(screen.getByText('Model diagnostics'));
    expect(screen.getByText('fast-yolo')).toBeTruthy();
  });
  it('shows a separate one-shot GPU caption without replacing an active monitor or its save target', async () => {
    if (!reply.latest) throw new Error('Missing test snapshot');
    vi.mocked(fastInspect).mockResolvedValueOnce({ ...reply, profile: 'describe', latest: { ...reply.latest, pts_ns: '100', description: 'A separate snapshot.' } });
    renderWithProviders(<FastMonitor source="cam1" />);
    await screen.findByRole('button', { name: 'Stop server monitor' });
    fireEvent.click(screen.getByRole('button', { name: 'Quick caption · GPU' }));
    expect(await screen.findByText('A separate snapshot.')).toBeVisible();
    expect(fastInspect).toHaveBeenCalledWith('cam1', 'describe', '', expect.any(AbortSignal), expect.any(Function));
    expect(screen.getByLabelText('Profile')).toHaveValue('live');
    expect(screen.getByText('A person walks past an exit.')).toBeVisible();
    fireEvent.click(screen.getByRole('button', { name: 'Save monitor metadata' }));
    expect(monitorSave).toHaveBeenCalledWith('cam1', 'opaque-epoch', '42', expect.any(AbortSignal));
    expect(monitorStop).not.toHaveBeenCalled();
    await screen.findByText(/Saved for semantic search/);
  });
  it('starts server monitoring and keeps it conceptually separate from browser Watch', async () => {
    renderWithProviders(<FastMonitor source="cam1" />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Start server monitor' })); await Promise.resolve(); });
    expect(monitorStart).toHaveBeenCalledWith('cam1', 'live', '', expect.any(AbortSignal));
    expect(screen.getByRole('status').textContent).toContain('Server monitor active');
    expect(screen.getByRole('button', { name: 'Stop server monitor' })).toBeTruthy();
    expect(monitorStatus).toHaveBeenCalled();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save monitor metadata' })); await Promise.resolve(); });
    expect(monitorSave).toHaveBeenCalledWith('cam1', 'opaque-epoch', '42', expect.any(AbortSignal));
    expect(screen.getByText(/Saved for semantic search/)).toBeTruthy();
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Stop server monitor' })); await Promise.resolve(); });
    expect(monitorStop).toHaveBeenCalledWith('cam1', expect.any(AbortSignal));
  });
  it('does not retry a stale monitor save conflict', async () => {
    vi.mocked(monitorSave).mockRejectedValueOnce(Object.assign(new Error('stale frame'), { status: 409 }));
    renderWithProviders(<FastMonitor source="cam1" />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Start server monitor' })); await Promise.resolve(); });
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Save monitor metadata' })); await Promise.resolve(); });
    expect(monitorSave).toHaveBeenCalledTimes(1);
    expect(screen.getByRole('alert').textContent).toContain('This frame is no longer available');
  });
  it('keeps the monitor controls when the server denies a stop', async () => {
    vi.mocked(monitorStop).mockRejectedValueOnce(Object.assign(new Error('forbidden'), { status: 403 }));
    renderWithProviders(<FastMonitor source="cam1" />);
    fireEvent.click(await screen.findByRole('button', { name: 'Stop server monitor' }));
    expect(await screen.findByRole('alert')).toHaveTextContent('403');
    expect(screen.getByRole('button', { name: 'Stop server monitor' })).toBeEnabled();
    expect(screen.queryByRole('button', { name: 'Start server monitor' })).toBeNull();
    expect(fastInspect).not.toHaveBeenCalled();
  });
  it('clears stale images on service failure and explains missing model configuration', async () => {
    vi.mocked(fastInspect).mockRejectedValueOnce(Object.assign(new Error('unavailable'), { status: 503 }));
    vi.mocked(monitorStatus).mockResolvedValue({ ...reply, active: false, latest: undefined });
    renderWithProviders(<FastMonitor source="cam1" />);
    await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Inspect frame' })); await Promise.resolve(); });
    expect(screen.getByRole('alert').textContent).toContain('Vision model is unavailable or not configured');
    expect(screen.queryByAltText('Live vision frame')).toBeNull();
  });
});
