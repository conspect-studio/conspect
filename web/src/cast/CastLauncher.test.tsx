import { render, screen } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { describe, expect, it } from 'vitest';

import { TestProviders } from '../test/render';
import { CastLauncher } from './CastLauncher';

describe('CastLauncher', () => {
  it('is one prominent Cast button that opens the picker sheet', async () => {
    render(<TestProviders><MemoryRouter><CastLauncher /></MemoryRouter></TestProviders>);
    const button = await screen.findByTestId('cast-launcher');
    expect(button).toHaveAccessibleName('Cast to a display');
    button.click();
    expect(await screen.findByRole('dialog', { name: 'Cast to a display' })).toBeInTheDocument();
    expect(screen.getByRole('link', { name: 'Open the Cast page' })).toHaveAttribute('href', '/cast?feed=bus%3Aprogram');
  });
});
