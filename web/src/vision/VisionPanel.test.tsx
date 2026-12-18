import { fireEvent, screen, waitFor } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { renderWithProviders } from '../test/render';
import { VisionPanel } from './VisionPanel';
import { inspect } from './api';

vi.mock('./api', () => ({ inspect: vi.fn(), saveInspection: vi.fn(), searchMetadata: vi.fn(), getMetadata: vi.fn(), clearMetadata: vi.fn(), fastInspect: vi.fn(), monitorSave: vi.fn(), monitorStart: vi.fn(), monitorStatus: vi.fn().mockResolvedValue({ source: 'au-abc-news', active: false, profile: 'live', phrase: '' }), monitorStop: vi.fn() }));

it('offers one inspection action, sends one request, and announces progress before the result', async () => {
  let fail: (reason: Error) => void = () => { throw new Error('Request not started'); };
  vi.mocked(inspect).mockReturnValueOnce(new Promise<never>((_, reject) => { fail = reject; }));
  renderWithProviders(<VisionPanel inputs={['au-abc-news', 'bbc-news']} />);
  fireEvent.click(screen.getByText('Vision · Inspect and search'));
  const action = await screen.findByRole('button', {name: 'Inspect frame'});
  expect(screen.queryByRole('button', {name: 'Inspect'})).toBeNull();
  expect(inspect).not.toHaveBeenCalled();
  fireEvent.click(action);
  expect(action).toBeDisabled();
  expect(action).toHaveTextContent('Inspecting…');
  expect(screen.getByText(/Analysing the frozen frame/)).toBeTruthy();
  fireEvent.click(action);
  expect(inspect).toHaveBeenCalledTimes(1);
  expect(inspect).toHaveBeenCalledWith('au-abc-news', [], false, expect.any(AbortSignal), false, 'en', expect.any(Function), false);
  fail(new Error('offline'));
  expect(await screen.findByRole('alert')).toBeVisible();
  await waitFor(() => { expect(action).toBeEnabled(); });
  fireEvent.click(screen.getByRole('button', {name: /Search saved metadata/}));
  fireEvent.click(await screen.findByRole('button', {name: 'Back to inspector'}));
  expect(await screen.findByRole('button', {name: 'Inspect frame'})).toBeEnabled();
  expect(inspect).toHaveBeenCalledTimes(1);
});
