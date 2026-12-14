import { describe, expect, it } from 'vitest';
import { screen } from '@testing-library/react';
import { RecordView } from './RecordView';
import { renderWithProviders } from '../test/render';
import type { VisionRecord } from './api';
const record: VisionRecord = {
  summary: 'A scene',
  scene: { weather: 'sunny' },
  objects: [
    { id: 2, name: 'person', bbox: [], score: 0.9, mask: [], attributes: { shirt: 'red' } },
    { id: 3, name: 'ball', bbox: [], score: 0.8, mask: [], attributes: {} },
  ],
  text: [{ string: 'SCORE 2-1', bbox: [], score: 1 }],
  relations: [{ subject: 2, predicate: 'holds', object: 3 }],
  events: ['A goal'],
  classification: { value: 'Sports', probabilities: { Sports: 0.93 } },
};
describe('RecordView', () => {
  it('renders saved scene, classification, object details, literal OCR, relations and events', () => {
    renderWithProviders(<RecordView record={record} />);
    for (const value of [
      'A scene',
      'sunny',
      'Sports',
      '93.0%',
      'person',
      'red',
      'SCORE 2-1',
      'holds',
      'A goal',
    ])
      expect(screen.getAllByText(new RegExp(value)).length).toBeGreaterThan(0);
  });
  it('does not interpret record strings as HTML', () => {
    renderWithProviders(<RecordView record={{ ...record, summary: '<img src=x onerror=alert(1)>' }} />);
    expect(document.querySelector('img')).toBeNull();
    expect(screen.getByText('<img src=x onerror=alert(1)>')).toBeTruthy();
  });
});
