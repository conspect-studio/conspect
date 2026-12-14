import { describe, expect, it, vi } from 'vitest';
import { fireEvent, screen } from '@testing-library/react';
import { Overlay } from './Overlay';
import { renderWithProviders } from '../test/render';
import type { VisionRecord } from './api';
const record: VisionRecord = { summary: '', scene: {}, objects: [{ id: 7, name: 'person', bbox: [.1, .2, .3, .4], score: .9, mask: [[.1,.2],[.3,.2],[.3,.4]], attributes: {} }], text: [{ string: 'hi', bbox: [.4,.5,.2,.1], score: .8 }], relations: [], events: [], classification: null };
describe('Overlay', () => { it('aligns normalized annotation coordinates to the viewBox and toggles features', () => { renderWithProviders(<Overlay record={record} width={100} height={50} masks textRegions />); const box = screen.getByRole('img').querySelector('rect'); expect(box).toHaveAttribute('x', '10'); expect(box).toHaveAttribute('y', '10'); expect(screen.getByRole('img').querySelectorAll('polygon')).toHaveLength(1); expect(screen.getByRole('img').querySelectorAll('rect')).toHaveLength(2); }); it('selects interactive boxes', () => { const select = vi.fn(); renderWithProviders(<Overlay record={record} width={100} height={50} onSelect={select} />); fireEvent.click(screen.getByRole('img').querySelector('rect')!); expect(select).toHaveBeenCalledWith(7); }); });
