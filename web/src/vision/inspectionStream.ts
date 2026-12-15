export const inspectionFormat = 'application/vnd.conspect.inspection.v1';

/** Two length-prefixed records. Network chunks need not align with either record. */
export async function readInspection(body: ReadableStream<Uint8Array>, onFrame: (picture: Blob) => void) {
  const reader = body.getReader();
  let chunk: Uint8Array = new Uint8Array();
  let offset = 0;
  const read = async (length: number) => {
    const bytes = new Uint8Array(length);
    let filled = 0;
    while (filled < length) {
      if (offset === chunk.length) {
        const next = await reader.read();
        if (next.done) throw new Error('Incomplete inspection');
        chunk = next.value;
        offset = 0;
      }
      const n = Math.min(chunk.length - offset, length - filled);
      bytes.set(chunk.subarray(offset, offset + n), filled);
      filled += n;
      offset += n;
    }
    if (offset === chunk.length) {
      chunk = new Uint8Array();
      offset = 0;
    }
    return bytes;
  };
  const record = async (limit: number) => {
    const length = new DataView((await read(4)).buffer).getUint32(0);
    if (!length || length > limit) throw new Error('Invalid record size');
    return read(length);
  };
  try {
    const jpeg = new Blob([await record(4 * 1024 * 1024)], { type: 'image/jpeg' });
    onFrame(jpeg);
    const metadata = await record(2 * 1024 * 1024);
    if (offset !== chunk.length || !(await reader.read()).done) throw new Error('Unexpected inspection data');
    const result: unknown = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(metadata));
    return { jpeg, result };
  } catch (error) {
    void reader.cancel().catch(() => undefined);
    throw error;
  } finally {
    reader.releaseLock();
  }
}
