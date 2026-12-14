import { describe, expect, it, vi } from 'vitest';
import { fireEvent, screen } from '@testing-library/react';
import { Overlay } from './Overlay';
import { renderWithProviders } from '../test/render';
import type { VisionRecord } from './api';
const record: VisionRecord = {
  summary: '',
  scene: {},
  objects: [
    {
      id: 7,
      name: 'person',
      bbox: [100, 200, 300, 400],
      score: 0.9,
      mask: [[100, 200, 300, 200, 300, 400]],
      attributes: {},
    },
  ],
  text: [{ string: 'hi', bbox: [400, 500, 600, 600], score: 0.8 }],
  relations: [],
  events: [],
  classification: null,
};
describe('Overlay', () => {
  it('aligns normalized annotation coordinates to the viewBox and toggles features', () => {
    renderWithProviders(<Overlay record={record} width={100} height={50} masks textRegions />);
    const box = screen.getByRole('img').querySelector('rect');
    expect(box).toHaveAttribute('x', '10');
    expect(box).toHaveAttribute('y', '10');
    expect(box).toHaveAttribute('width', '20');
    expect(box).toHaveAttribute('height', '10');
    expect(screen.getByRole('img').querySelector('polygon')).toHaveAttribute('points', '10,10 30,10 30,20');
    expect(screen.getByRole('img').querySelectorAll('polygon')).toHaveLength(1);
    expect(screen.getByRole('img').querySelectorAll('rect')).toHaveLength(2);
  });
  it('uses the selected entity box rather than the model position words', () => {
    const objects = [7, 13].map(id => ({id,name:'character',score:0.7,mask:[],attributes:{position:'center'},bbox:id===7?[866,249,901,338]:[544,507,637,753]}));
    renderWithProviders(<Overlay record={{...record,objects}} width={1000} height={1000} selectedId={7} />);
    const boxes = screen.getByRole('img').querySelectorAll('rect');
    expect(boxes).toHaveLength(1);
    expect(boxes[0]).toHaveAttribute('x','866');
    expect(boxes[0]).toHaveAttribute('y','249');
  });
  it('selects interactive boxes', () => {
    const select = vi.fn();
    renderWithProviders(<Overlay record={record} width={100} height={50} onSelect={select} />);
    fireEvent.click(screen.getByRole('img').querySelector('rect')!);
    expect(select).toHaveBeenCalledWith(7);
  });
});
