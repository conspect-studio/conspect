import { createWorker, PSM, type Worker } from "tesseract.js";

export interface Reader {
  read(image: HTMLCanvasElement): Promise<string>;
  close(): void;
}

const assetRoot = new URL("../../ocr/", import.meta.url);
const options = {
  workerPath: new URL("worker.js", assetRoot).href,
  corePath: new URL("tesseract-core.wasm.js", assetRoot).href,
  langPath: assetRoot.href.replace(/\/$/, ""),
  workerBlobURL: false,
  gzip: true,
  cacheMethod: "none",
};

/** One offline English worker for serial OCR of small, banner-like crops. */
export async function createReader(signal: AbortSignal): Promise<Reader> {
  if (signal.aborted) throw new DOMException("OCR reader creation aborted", "AbortError");
  let worker: Worker | undefined;
  const state: { closed: boolean } = { closed: false };
  let tail: Promise<void> = Promise.resolve();
  try {
    worker = await createWorker("eng", 1, options);
    if (signal.aborted) throw new DOMException("OCR reader creation aborted", "AbortError");
    await worker.setParameters({ tessedit_pageseg_mode: PSM.SINGLE_LINE, preserve_interword_spaces: "1", user_defined_dpi: "150" });
  } catch (error) {
    await worker?.terminate();
    throw error;
  }
  const activeWorker = worker;
  const close = () => {
    if (state.closed) return;
    state.closed = true;
    signal.removeEventListener("abort", close);
    void activeWorker.terminate();
  };
  signal.addEventListener("abort", close, { once: true });
  const read = (image: HTMLCanvasElement): Promise<string> => {
    if (state.closed || signal.aborted) return Promise.reject(new DOMException("OCR reader is closed", "AbortError"));
    const result = tail.then(async () => {
      if (state.closed || signal.aborted) throw new DOMException("OCR reader is closed", "AbortError");
      const { data } = await activeWorker.recognize(image);
      if (state.closed || signal.aborted) throw new DOMException("OCR reader is closed", "AbortError");
      return data.text.trim().replace(/\s+/g, " ");
    });
    tail = result.then(() => undefined, () => undefined);
    return result;
  };
  return { read, close };
}
