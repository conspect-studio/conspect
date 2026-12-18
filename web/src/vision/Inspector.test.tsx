import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, screen } from '@testing-library/react';
import { Inspector } from './Inspector';
import { renderWithProviders } from '../test/render';
import { inspect, saveInspection } from './api';
import type { Inspection } from './api';
vi.mock('./api', () => ({ inspect: vi.fn(), saveInspection: vi.fn() }));
const frame: Inspection = {
  source: 'cam1',
  epoch: 'e',
  pts_ns: '1000',
  utc_ms: 1_700_000_000_000,
  token: 'secret',
  id: null,
  jpeg: 'YQ==',
  record: {
    summary: 'Score display',
    scene: {},
    objects: [],
    text: [],
    relations: [],
    events: [],
    classification: null,
  },
};
describe('Inspector', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    vi.mocked(inspect).mockResolvedValue(frame);
    vi.mocked(saveInspection).mockResolvedValue(4);
  });
  it('requests a frozen transient frame and saves metadata only explicitly', async () => {
    renderWithProviders(<Inspector source="cam1" onLock={vi.fn()} />);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Inspect in depth · slow' }));
      await Promise.resolve();
    });
    expect(inspect).toHaveBeenCalledWith('cam1', [], false, expect.any(AbortSignal), false, 'en', expect.any(Function), false);
    expect(screen.getByAltText('Frozen inspection frame')).toBeTruthy();
    expect(saveInspection).not.toHaveBeenCalled();
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Save metadata' }));
      await Promise.resolve();
    });
    expect(saveInspection).toHaveBeenCalledWith('cam1', 'secret', expect.any(AbortSignal));
  });
  it('samples immediately then waits, alerts once per continuous presence and locks while watching', async () => {
    vi.useFakeTimers();
    try {
      const lock = vi.fn();
      renderWithProviders(<Inspector source="cam1" onLock={lock} />);
      fireEvent.change(screen.getByLabelText('Alert phrase (optional)'), { target: { value: 'score' } });
      await act(async () => {
        fireEvent.click(screen.getByRole('button', { name: 'Start watch' }));
        await Promise.resolve();
      });
      expect(inspect).toHaveBeenCalledTimes(1);
      expect(inspect).toHaveBeenLastCalledWith('cam1', [], true, expect.any(AbortSignal), false, 'en', expect.any(Function), false);
      expect(screen.getByText(/Alert · .*score detected/i)).toBeTruthy();
      expect(lock).toHaveBeenLastCalledWith(true);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_000);
      });
      expect(inspect).toHaveBeenCalledTimes(2);
      expect(screen.getAllByText(/score detected/i)).toHaveLength(1);
      fireEvent.click(screen.getByRole('button', { name: 'Stop watch' }));
      expect(lock).toHaveBeenLastCalledWith(false);
    } finally {
      vi.useRealTimers();
    }
  });
  it('clears the frame after an inspection failure', async () => {
    vi.mocked(inspect).mockRejectedValueOnce(new Error('unavailable'));
    renderWithProviders(<Inspector source="cam1" onLock={vi.fn()} />);
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Inspect in depth · slow' }));
      await Promise.resolve();
    });
    expect(screen.getByRole('alert')).toBeTruthy();
    expect(screen.queryByAltText('Frozen inspection frame')).toBeNull();
  });
});

it('renders one early picture, keeps manual work across tab switches and revokes its URL on close',async()=>{
  const create=vi.fn().mockReturnValue('blob:picture');const revoke=vi.fn();
  vi.stubGlobal('URL',class extends URL { static override createObjectURL=create; static override revokeObjectURL=revoke; });
  const visibility=vi.spyOn(document,'hidden','get').mockReturnValue(true);
  try {
    const blob=new Blob(['pixels']);
    let finish!: (result:Inspection)=>void;
    vi.mocked(inspect).mockImplementationOnce((_source,_labels,_save,_signal,_fields,_language,show)=>{
      show?.(blob);return new Promise(resolve=>{finish=resolve;});
    });
    const view=renderWithProviders(<Inspector source="cam1" onLock={vi.fn()} />);
    fireEvent.click(screen.getByRole('button',{name:'Inspect in depth · slow'}));
    const img=screen.getByAltText('Frozen inspection frame');
    expect(img).toHaveAttribute('src','blob:picture');
    expect(screen.queryByRole('button',{name:'Save metadata'})).toBeNull();
    fireEvent(document,new Event('visibilitychange'));
    await act(async()=>{finish({...frame,jpeg:blob});await Promise.resolve();});
    expect(screen.getByAltText('Frozen inspection frame')).toBe(img);
    expect(screen.getByRole('button',{name:'Save metadata'})).toBeEnabled();
    expect(create).toHaveBeenCalledTimes(1);
    view.unmount();expect(revoke).toHaveBeenCalledWith('blob:picture');
  } finally {visibility.mockRestore();vi.unstubAllGlobals();}
});

it('unlocks a stalled inspection and never displays a late result',async()=>{
  vi.useFakeTimers();
  try {
    let finish!: (result:Inspection)=>void;
    vi.mocked(inspect).mockImplementationOnce(()=>new Promise(resolve=>{finish=resolve;}));
    renderWithProviders(<Inspector source="cam1" onLock={vi.fn()} />);
    fireEvent.click(screen.getByRole('button',{name:'Inspect in depth · slow'}));
    await act(async()=>{await vi.advanceTimersByTimeAsync(60000);});
    expect(screen.getByRole('button',{name:'Retry'})).toBeEnabled();
    await act(async()=>{finish(frame);await Promise.resolve();});
    expect(screen.queryByAltText('Frozen inspection frame')).toBeNull();
  } finally {vi.useRealTimers();}
});

it('opts out of OCR for a manual frame only, never for Watch',async()=>{
  vi.mocked(inspect).mockResolvedValue(frame);
  const view=renderWithProviders(<Inspector source="cam1" onLock={vi.fn()} />);
  fireEvent.click(screen.getByLabelText('Skip text for faster manual inspection'));
  await act(async()=>{fireEvent.click(screen.getByRole('button',{name:'Inspect in depth · slow'}));await Promise.resolve();});
  expect(inspect).toHaveBeenLastCalledWith('cam1',[],false,expect.any(AbortSignal),false,'en',expect.any(Function),true);
  await act(async()=>{fireEvent.click(screen.getByRole('button',{name:'Start watch'}));await Promise.resolve();});
  expect(inspect).toHaveBeenLastCalledWith('cam1',[],true,expect.any(AbortSignal),false,'en',expect.any(Function),false);
  view.unmount();
});
