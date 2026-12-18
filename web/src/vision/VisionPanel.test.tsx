import { fireEvent, screen, waitFor } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { renderWithProviders } from '../test/render';
import { VisionPanel } from './VisionPanel';
import { fastInspect, inspect, monitorStart, monitorStatus } from './api';

vi.mock('./api', () => ({ inspect: vi.fn(), saveInspection: vi.fn(), searchMetadata: vi.fn(), getMetadata: vi.fn(), clearMetadata: vi.fn(), fastInspect: vi.fn(), monitorSave: vi.fn(), monitorStart: vi.fn(), monitorStatus: vi.fn().mockResolvedValue({ source: 'au-abc-news', active: false, profile: 'live', phrase: '' }), monitorStop: vi.fn() }));

vi.mock('./SpeechPanel', () => ({ SpeechPanel: ({ source }: { source: string }) => <div>Speech: {source}</div> }));

it('opens on the GPU inspector, offers speech, and never starts a monitor or deep analysis implicitly', async () => {
  vi.mocked(fastInspect).mockResolvedValueOnce({ source: 'au-abc-news', profile: 'live', phrase: '', active: false });
  renderWithProviders(<VisionPanel inputs={['au-abc-news', 'bbc-news']} />);
  fireEvent.click(screen.getByText(/Vision · Inspect and search/));
  const action = await screen.findByRole('button', { name: 'Inspect frame' });
  expect(action).toBeVisible();
  expect(screen.getByRole('button', { name: 'Quick caption · GPU' })).toBeVisible();
  expect(screen.getByRole('button', { name: 'Start server monitor' })).toBeVisible();
  expect(screen.queryByLabelText('Class choices')).toBeNull();
  expect(await screen.findByText('Speech: au-abc-news')).toBeVisible();
  expect(monitorStatus).toHaveBeenCalled();
  expect(fastInspect).not.toHaveBeenCalled();
  fireEvent.click(action);
  await waitFor(() => { expect(action).toBeEnabled(); });
  expect(fastInspect).toHaveBeenCalledTimes(1);
  expect(fastInspect).toHaveBeenCalledWith('au-abc-news', 'live', '', expect.any(AbortSignal), expect.any(Function));
  fireEvent.change(screen.getByLabelText('Vision input'), { target: { value: 'bbc-news' } });
  expect(await screen.findByText('Speech: bbc-news')).toBeVisible();
  expect(monitorStart).not.toHaveBeenCalled();
  expect(inspect).not.toHaveBeenCalled();
});

it('offers deep inspection only on request, sends one request, and announces progress before the result', async () => {
  let fail: (reason: Error) => void = () => { throw new Error('Request not started'); };
  vi.mocked(inspect).mockReturnValueOnce(new Promise<never>((_, reject) => { fail = reject; }));
  renderWithProviders(<VisionPanel inputs={['au-abc-news', 'bbc-news']} />);
  fireEvent.click(screen.getByText(/Vision · Inspect and search/));
  fireEvent.click(await screen.findByRole('button', { name: /Deep inspection/ }));
  const action = await screen.findByRole('button', {name: 'Inspect in depth · slow'});
  expect(screen.queryByRole('button', {name: 'Inspect'})).toBeNull();
  expect(inspect).not.toHaveBeenCalled();
  fireEvent.click(action);
  expect(action).toBeDisabled();
  expect(action).toHaveTextContent('Inspecting in depth…');
  expect(screen.getByRole('status')).toHaveTextContent('Analysing');
  fireEvent.click(action);
  expect(inspect).toHaveBeenCalledTimes(1);
  expect(inspect).toHaveBeenCalledWith('au-abc-news', [], false, expect.any(AbortSignal), false, 'en', expect.any(Function), false);
  fail(new Error('offline'));
  expect(await screen.findByRole('alert')).toBeVisible();
  await waitFor(() => { expect(action).toBeEnabled(); });
  fireEvent.click(screen.getByRole('button', {name: /Search saved metadata/}));
  expect(await screen.findByRole('region', { name: 'Search metadata' })).toBeVisible();
  fireEvent.click(await screen.findByRole('button', {name: 'Back to inspector'}));
  expect(await screen.findByRole('button', {name: 'Inspect frame'})).toBeEnabled();
  expect(screen.queryByLabelText('Class choices')).toBeNull();
  expect(inspect).toHaveBeenCalledTimes(1);
});
