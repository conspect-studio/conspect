import { act, fireEvent, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { renderWithProviders } from '../test/render';
import { SpeechPanel } from './SpeechPanel';
import { speakerPcm } from './SpeechAudio';

const post = vi.hoisted(() => vi.fn());
vi.mock('../api/client', () => ({ createApiClient: () => ({ POST: post }) }));
const segment = { utc_ms: 1700000000000, end_ns: '52', text: 'Morning', speaker: 'Anna', identified: true, ms: 135, score: 0.84 };
const status = { source: 'cam1', active: true, model: 'asr', provider: 'CUDA', dropped: 1, names: ['Anna'], segments: [segment, { ...segment, speaker: 'Speaker 2', text: 'Hello', identified: false, end_ns: '53' }] };
const reply = (data = status) => ({ response: { ok: true, status: 200 }, data });
async function open() {
  const view = renderWithProviders(<SpeechPanel source="cam1" />);
  expect(post).not.toHaveBeenCalled();
  fireEvent.click(screen.getByText('Speech to text'));
  // A POST invocation precedes the status response and React's render commit.
  await screen.findByRole('searchbox', { name: 'Search recent speech by speaker or text' });
  expect(post).toHaveBeenCalled();
  return view;
}
function wav(frames = 80000) {
  const bytes = new ArrayBuffer(44 + frames * 2);
  const v = new DataView(bytes);
  v.setUint32(0, 0x52494646); v.setUint32(4, bytes.byteLength - 8, true); v.setUint32(8, 0x57415645);
  v.setUint32(12, 0x666d7420); v.setUint32(16, 16, true); v.setUint16(20, 1, true); v.setUint16(22, 1, true);
  v.setUint32(24, 16000, true); v.setUint32(28, 32000, true); v.setUint16(32, 2, true); v.setUint16(34, 16, true);
  v.setUint32(36, 0x64617461); v.setUint32(40, frames * 2, true);
  const file = new File([bytes], 'sample.wav', { type: 'audio/wav' });
  Object.defineProperty(file, 'arrayBuffer', { value: () => Promise.resolve(bytes) });
  return file;
}
beforeEach(() => { post.mockReset().mockResolvedValue(reply()); });
afterEach(() => { vi.unstubAllGlobals(); vi.restoreAllMocks(); });
describe('SpeechPanel', () => {
  it('discovers server state, distinguishes speaker matches, searches and stops explicitly', async () => {
    await open();
    expect(post).toHaveBeenCalledWith('/api/v1/speech/{id}', expect.objectContaining({ params: { path: { id: 'cam1' } }, body: { op: 'status' }, cache: 'no-store' }));
    expect(screen.getByText(/Enrolled match/)).toBeTruthy();
    expect(screen.getByText(/Anonymous/)).toBeTruthy();
    expect(document.querySelectorAll('time')).toHaveLength(2);
    expect(screen.getByText(/135 ms/)).toBeTruthy();
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'ANNA' } });
    expect(screen.queryByText('Hello')).toBeNull();
    expect(screen.getByText('Morning')).toBeTruthy();
    post.mockResolvedValue(reply({ ...status, active: false }));
    fireEvent.click(screen.getByRole('button', { name: 'Stop transcription' }));
    await screen.findByRole('button', { name: 'Start transcription' });
    expect(post.mock.lastCall?.[1].body).toEqual({ op: 'stop' });
  });
  it('does not poll while hidden and discards old source data', async () => {
    const view = await open();
    const hidden = vi.spyOn(document, 'hidden', 'get').mockReturnValue(true);
    fireEvent(document, new Event('visibilitychange'));
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 1150)); });
    expect(post).toHaveBeenCalledTimes(1);
    hidden.mockReturnValue(false);
    fireEvent(document, new Event('visibilitychange'));
    await waitFor(() => { expect(post).toHaveBeenCalledTimes(2); });
    view.rerender(<SpeechPanel source="cam2" />);
    await screen.findByRole('alert');
    expect(screen.queryByText('Morning')).toBeNull();
    expect(post.mock.calls.every(call => call[1].body.op === 'status')).toBe(true);
  });
  it('requires explicit start, reports capacity and recovers through refresh', async () => {
    post.mockResolvedValue(reply({ ...status, active: false, segments: [] }));
    await open();
    post.mockResolvedValueOnce({ response: { ok: false, status: 429 } });
    fireEvent.click(screen.getByRole('button', { name: 'Start transcription' }));
    expect((await screen.findByRole('alert')).textContent).toMatch(/busy/i);
    expect(post.mock.lastCall?.[1].body).toEqual({ op: 'start' });
    fireEvent.click(screen.getByRole('button', { name: 'Refresh speech' }));
    await waitFor(() => { expect(screen.queryByRole('alert')).toBeNull(); });
    expect(post.mock.lastCall?.[1].body).toEqual({ op: 'status' });
  });
  it('clears sensitive data after loss of authorization', async () => {
    await open();
    post.mockResolvedValue({ response: { ok: false, status: 403 } });
    fireEvent.click(screen.getByRole('button', { name: 'Stop transcription' }));
    expect((await screen.findByRole('alert')).textContent).toMatch(/access/i);
    expect(screen.queryByText('Morning')).toBeNull();
  });
  it('requires current consent, encodes local audio only on submit and confirms forgetting', async () => {
    await open();
    fireEvent.click(screen.getByText('Speaker enrollment'));
    await waitFor(() => { expect(post.mock.lastCall?.[1].body.op).toBe('list'); });
    const sample = new Float32Array(80000); sample[0] = -1; sample[1] = 1;
    const decode = vi.fn().mockResolvedValue({ length: sample.length, numberOfChannels: 1, sampleRate: 16000, getChannelData: () => sample });
    vi.stubGlobal('OfflineAudioContext', class { decodeAudioData = decode; });
    const enroll = screen.getByRole<HTMLButtonElement>('button', { name: 'Enroll speaker' });
    fireEvent.change(screen.getByLabelText('Speaker name'), { target: { value: 'Dana' } });
    fireEvent.change(screen.getByLabelText(/Single-speaker WAV/), { target: { files: [wav()] } });
    expect(enroll.disabled).toBe(true);
    expect(decode).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole('checkbox'));
    fireEvent.click(enroll);
    await waitFor(() => { expect(post.mock.lastCall?.[1].body.op).toBe('enroll'); });
    const body = post.mock.lastCall?.[1].body;
    expect(body).toMatchObject({ name: 'Dana', consent: true });
    expect(atob(body.pcm).slice(0, 4)).toBe('\x00\x80\xff\x7f');
    expect(atob(body.pcm)).toHaveLength(160000);
    expect(enroll.disabled).toBe(true);
    fireEvent.click(screen.getByRole('button', { name: 'Forget Anna' }));
    expect(post.mock.lastCall?.[1].body.op).toBe('enroll');
    fireEvent.click(screen.getByRole('button', { name: 'Confirm forgetting Anna' }));
    await waitFor(() => { expect(post.mock.lastCall?.[1].body).toEqual({ op: 'forget', name: 'Anna' }); });
  });
  it('rejects short, long or invalid WAV before decoding or uploading', async () => {
    const decode = vi.fn();
    vi.stubGlobal('OfflineAudioContext', class { decodeAudioData = decode; });
    for (const file of [wav(79999), wav(240001), new File(['not audio'], 'test.wav')]) await expect(speakerPcm(file)).rejects.toThrow();
    expect(decode).not.toHaveBeenCalled();
    expect(post).not.toHaveBeenCalled();
  });
});
