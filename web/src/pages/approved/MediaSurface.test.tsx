import { describe, expect, it } from 'vitest';
import { screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { useState } from 'react';
import { MemoryRouter } from 'react-router-dom';
import { renderWithProviders } from '../../test/render';
import { MediaSurface } from './MediaSurface';
import type { MediaTab } from './MediaSurface';

function Harness(): React.JSX.Element {
  const [tab, setTab] = useState<MediaTab>('transport');
  return <MediaSurface tab={tab} onTabChange={setTab} transport={<p>transport-body</p>} capture={<p>windy-studio</p>} />;
}

describe('MediaSurface', () => {
  it('switches tabs and shows the real capture workspace and honest unavailable library', async () => {
    const { container } = renderWithProviders(<MemoryRouter><Harness /></MemoryRouter>);
    expect(container.querySelector('[data-approved-page="media"]')).not.toBeNull();
    expect(screen.getByText('transport-body')).toBeInTheDocument();
    await userEvent.click(screen.getByRole('button', { name: 'Windy studio' }));
    expect(screen.queryByText('transport-body')).toBeNull();
    expect(screen.getByText('windy-studio')).toBeInTheDocument();
    await userEvent.click(screen.getByRole('button', { name: 'Clip library' }));
    expect(screen.getByTestId('library-listing-unavailable')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: 'Clip library' })).toHaveAttribute('aria-pressed', 'true');
  });

  it('titles the page per the reference and links the real graphics workflow', () => {
    renderWithProviders(<MemoryRouter><Harness /></MemoryRouter>);
    expect(screen.getByRole('heading', { level: 1 })).toHaveTextContent('VT playout');
    const region = screen.getByTestId('media-graphics-region');
    expect(region.querySelector('a[href="/graphics"]')).not.toBeNull();
    expect(region.querySelector('a[href="/graphics/templates"]')).not.toBeNull();
  });
});
