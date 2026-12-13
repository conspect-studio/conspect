interface Tess {
  FS: { writeFile(path: string, bytes: Uint8Array): void; unlink(path: string): void };
  _malloc(bytes: number): number;
  _free(pointer: number): void;
  TessBaseAPI: new () => {
    Init(path: null, language: string, mode: number): number;
    SetPageSegMode(mode: number): void;
    SetImage(ptr: number, width: number, height: number, channels: number, stride: number): void;
    GetUTF8Text(): string;
    Clear(): void;
  };
}
interface Crop { jpeg: Blob; top: number; height: number }
declare function TesseractCore(options: {
  instantiateWasm(imports: WebAssembly.Imports, ready: (instance: WebAssembly.Instance, module: WebAssembly.Module) => void): WebAssembly.Exports;
}): Promise<Tess>;
declare function importScripts(url: string): void;
const base = '/assets/ocr-7.0.0-eng-1.0.0/';
importScripts(base + 'tesseract-core-simd-lstm.js');

async function prepare(): Promise<(crop: Crop) => Promise<string>> {
  let memory: WebAssembly.Memory | undefined;
  const wasm = WebAssembly.compileStreaming(fetch(base + 'tesseract-core-simd-lstm.wasm'));
  const language = fetch(base + 'eng.traineddata.bin').then(response => {
    if (!response.ok || !response.body) throw new Error('Missing OCR language');
    return new Response(response.body.pipeThrough(new DecompressionStream('gzip'))).arrayBuffer();
  });
  const [module, model] = await Promise.all([wasm, language]);
  const core = await TesseractCore({
    instantiateWasm(imports, ready) {
      const instance = new WebAssembly.Instance(module, imports);
      memory = Object.values(instance.exports).find(value => value instanceof WebAssembly.Memory);
      ready(instance, module);
      return instance.exports;
    },
  });
  core.FS.writeFile('eng.traineddata', new Uint8Array(model));
  const api = new core.TessBaseAPI();
  if (api.Init(null, 'eng', 1) !== 0 || !memory) throw new Error('OCR unavailable');
  const heap = memory;
  core.FS.unlink('eng.traineddata');
  api.SetPageSegMode(7); // Single banner line, LSTM only.
  const canvas = new OffscreenCanvas(1, 1);
  const context = canvas.getContext('2d', { willReadFrequently: true });
  if (!context) throw new Error('Canvas unavailable');
  let capacity = 0;
  let ptr = 0;
  return async ({ jpeg, top, height }) => {
    const picture = await createImageBitmap(jpeg);
    try {
      const band = Math.max(1, Math.floor(picture.height * height / 100));
      const scale = Math.min(1, 1600 / picture.width, 480 / band);
      const w = Math.max(1, Math.round(picture.width * scale));
      const h = Math.max(1, Math.round(band * scale));
      if (canvas.width !== w) canvas.width = w;
      if (canvas.height !== h) canvas.height = h;
      context.drawImage(picture, 0, Math.floor(picture.height * top / 100), picture.width, band, 0, 0, w, h);
      const pixels = context.getImageData(0, 0, w, h).data;
      if (capacity < pixels.length) {
        if (ptr) core._free(ptr);
        ptr = core._malloc(pixels.length);
        if (!ptr) throw new Error('OCR buffer unavailable');
        capacity = pixels.length;
      }
      // No base64 conversion, second compression, filesystem round trip or network upload.
      new Uint8Array(heap.buffer, ptr, pixels.length).set(pixels);
      api.SetImage(ptr, w, h, 4, 4 * w);
      return api.GetUTF8Text().trim();
    } finally {
      picture.close();
      api.Clear();
    }
  };
}

void prepare().then(read => {
  self.onmessage = ({ data }: MessageEvent<Crop>) => {
    void read(data).then(text => { self.postMessage(text); }, () => { self.postMessage(null); });
  };
  self.postMessage('ready');
}).catch(() => { self.postMessage(null); });
