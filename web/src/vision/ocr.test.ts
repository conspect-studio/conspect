import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { createReader } from './ocr';

class FakeWorker {
  static latest: FakeWorker;
  constructor(readonly url: string) { FakeWorker.latest = this; }
  terminate = vi.fn();
  postMessage = vi.fn();
  onmessage?: (event: { data: string | null }) => void;
}

describe('createReader', () => {
  beforeEach(() => { vi.stubGlobal('Worker', FakeWorker); });
  afterEach(() => { vi.unstubAllGlobals(); vi.useRealTimers(); });
  it('uses one local worker and sends the original compressed picture, not a re-encoded canvas', async () => {
    const ready = createReader(new AbortController().signal);
    const worker = FakeWorker.latest;
    expect(worker.url).toMatch(/^\/.*tesseract-worker/u);
    worker.onmessage?.({ data: 'ready' });
    const reader = await ready;
    const jpeg = new Blob();
    const reading = reader.read(jpeg, 60, 25);
    expect(worker.postMessage).toHaveBeenCalledWith({ jpeg, top: 60, height: 25 });
    worker.onmessage?.({ data: 'BREAKING NEWS' });
    await expect(reading).resolves.toBe('BREAKING NEWS');
    reader.close(); reader.close();
    expect(worker.terminate).toHaveBeenCalledOnce();
  });
  it('terminates an initialising worker immediately on abort', async () => {
    const controller = new AbortController();
    const ready = createReader(controller.signal);
    controller.abort();
    await expect(ready).rejects.toThrow(/abort/iu);
    expect(FakeWorker.latest.terminate).toHaveBeenCalledOnce();
  });
  it('refuses concurrent reads and rejects the active read on close', async () => {
    const ready = createReader(new AbortController().signal);
    const worker = FakeWorker.latest;
    worker.onmessage?.({ data: 'ready' });
    const reader = await ready;
    const reading = reader.read(new Blob(), 0, 100);
    await expect(reader.read(new Blob(), 0, 100)).rejects.toThrow(/busy/u);
    reader.close();
    await expect(reading).rejects.toThrow(/closed/u);
    expect(worker.postMessage).toHaveBeenCalledOnce();
    expect(worker.terminate).toHaveBeenCalledOnce();
  });
  it('rejects a null result instead of passing a failed read to matching', async () => {
    const ready = createReader(new AbortController().signal);
    FakeWorker.latest.onmessage?.({ data: 'ready' });
    const reader = await ready;
    const result = reader.read(new Blob(), 0, 100);
    FakeWorker.latest.onmessage?.({ data: null });
    await expect(result).rejects.toThrow(/closed/u);
    expect(FakeWorker.latest.terminate).toHaveBeenCalledOnce();
  });
  it('terminates an unresponsive recogniser', async () => {
    vi.useFakeTimers();
    const ready = createReader(new AbortController().signal);
    FakeWorker.latest.onmessage?.({ data: 'ready' });
    const reader = await ready;
    const reading = reader.read(new Blob(), 0, 100);
    vi.advanceTimersByTime(4000);
    await expect(reading).rejects.toThrow(/closed/u);
    expect(FakeWorker.latest.terminate).toHaveBeenCalledOnce();
  });
});
