import { afterEach, describe, expect, it, vi } from "vitest";

const { createWorker } = vi.hoisted(() => ({ createWorker: vi.fn() }));
vi.mock("tesseract.js", () => ({ createWorker, PSM: { SINGLE_LINE: "7" } }));

const languageDirectory = "/ocr";
const core = "tesseract-core.wasm.js";
const workerScript = "http://localhost:3000/worker.js";

import { createReader } from "./ocr";

describe("createReader", () => {
  afterEach(() => { createWorker.mockReset(); });

  it("starts one self-hosted English worker, configures fast line OCR, and reads sequentially", async () => {
    const recognize = vi.fn().mockResolvedValue({ data: { text: "BREAKING NEWS" } });
    const terminate = vi.fn();
    const setParameters = vi.fn().mockResolvedValue(undefined);
    createWorker.mockResolvedValue({ recognize, terminate, setParameters });

    const reader = await createReader(new AbortController().signal);
    expect(createWorker).toHaveBeenCalledTimes(1);
    expect(createWorker).toHaveBeenCalledWith("eng", 1, expect.objectContaining({
      workerPath: workerScript, corePath: expect.stringContaining(core), langPath: expect.stringContaining(languageDirectory),
      workerBlobURL: false, gzip: true,
    }));
    expect(setParameters).toHaveBeenCalledWith(expect.objectContaining({
      tessedit_pageseg_mode: "7", preserve_interword_spaces: "1",
    }));
    const canvas = document.createElement("canvas");
    await expect(reader.read(canvas)).resolves.toBe("BREAKING NEWS");
    expect(recognize).toHaveBeenCalledWith(canvas);
    reader.close();
    expect(terminate).toHaveBeenCalledOnce();
  });

  it("rejects aborted creation and terminates worker", async () => {
    const terminate = vi.fn();
    createWorker.mockResolvedValue({ terminate, setParameters: vi.fn().mockResolvedValue(undefined) });
    const controller = new AbortController();
    const creation = createReader(controller.signal);
    controller.abort();
    await expect(creation).rejects.toThrow(/abort/i);
    expect(terminate).toHaveBeenCalledOnce();
  });

  it("rejects queued reads after close", async () => {
    const recognize = vi.fn().mockResolvedValue({ data: { text: "NEWS" } });
    const terminate = vi.fn();
    createWorker.mockResolvedValue({ recognize, terminate, setParameters: vi.fn().mockResolvedValue(undefined) });
    const reader = await createReader(new AbortController().signal);
    const canvas = document.createElement("canvas");
    const first = reader.read(canvas);
    await Promise.resolve();
    const second = reader.read(canvas);
    reader.close();
    await expect(second).rejects.toThrow(/closed/i);
    expect(recognize).toHaveBeenCalledOnce();
    await expect(first).rejects.toThrow(/closed/i);
    // The active worker call is bounded by Tesseract's own termination on close.
    void first;
  });
});
