import workerUrl from './tesseract-worker?worker&url';
export interface Reader {
  read(jpeg: Blob, top: number, height: number): Promise<string>;
  close(): void;
}

/** Single-flight, no queue. Abort also terminates a worker stuck in native code. */
export async function createReader(signal: AbortSignal): Promise<Reader> {
  signal.throwIfAborted();
  const worker = new Worker(workerUrl);
  let closed = false;
  let pending: { resolve: (text: string) => void; reject: (error: Error) => void } | undefined;
  let timer: number | undefined;
  const close = (): void => {
    if (closed) return;
    closed = true;
    signal.removeEventListener('abort', close);
    window.clearTimeout(timer);
    worker.terminate();
    pending?.reject(new DOMException('OCR reader closed or aborted', 'AbortError'));
    pending = undefined;
  };
  const receive = (timeout: number): Promise<string> => new Promise((resolve, reject) => {
    pending = { resolve, reject };
    timer = window.setTimeout(close, timeout);
  });
  worker.onmessage = ({ data }: MessageEvent<unknown>) => {
    if (typeof data !== 'string' || !pending) { close(); return; }
    window.clearTimeout(timer);
    pending.resolve(data);
    pending = undefined;
  };
  worker.onerror = worker.onmessageerror = close;
  signal.addEventListener('abort', close, { once: true });
  if (await receive(20000) !== 'ready') { close(); throw new Error('OCR unavailable'); }
  return {
    close,
    read(jpeg, top, height) {
      if (closed || pending) return Promise.reject(new Error('OCR reader closed or busy'));
      worker.postMessage({ jpeg, top, height });
      return receive(4000);
    },
  };
}
