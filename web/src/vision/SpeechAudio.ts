// Accept only bounded uncompressed PCM: do not let a short compressed file
// inflate into arbitrarily long audio before checking the consented duration.
function checkWave(bytes: ArrayBuffer): void {
  const v = new DataView(bytes);
  if (v.getUint32(0) !== 0x52494646 || v.getUint32(8) !== 0x57415645 || v.getUint32(4, true) + 8 !== v.byteLength) throw Error('RIFF');
  let rate = 0;
  let width = 0;
  let frames = 0;
  let offset = 12;
  while (offset < bytes.byteLength) {
    const tag = v.getUint32(offset);
    const size = v.getUint32(offset + 4, true);
    offset += 8;
    if (offset + size > bytes.byteLength) throw Error('size');
    if (tag === 0x666d7420) { // fmt
      if (rate || size < 16 || v.getUint16(offset, true) !== 1) throw Error('PCM');
      const channels = v.getUint16(offset + 2, true);
      rate = v.getUint32(offset + 4, true);
      width = v.getUint16(offset + 12, true);
      const bits = v.getUint16(offset + 14, true);
      if (![1, 2].includes(channels) || ![8, 16, 24, 32].includes(bits) || rate < 8000 || rate > 96000 ||
          width * 8 !== channels * bits || v.getUint32(offset + 8, true) !== rate * width) throw Error('format');
    } else if (tag === 0x64617461) { // data
      if (!width || frames || !size || size % width) throw Error('data');
      frames = size / width;
    }
    offset += size + size % 2;
  }
  if (!frames || frames < 5 * rate || frames > 15 * rate) throw Error('duration');
}

export async function speakerPcm(file: File): Promise<string> {
  if (file.size < 44 || file.size > 12 * 1024 * 1024) throw Error('size');
  const bytes = await file.arrayBuffer();
  checkWave(bytes);
  // Offline only. decodeAudioData resamples to the context's sample rate.
  const audio = await new OfflineAudioContext(1, 1, 16000).decodeAudioData(bytes);
  if (audio.sampleRate !== 16000 || audio.length < 80000 || audio.length > 240000 || ![1, 2].includes(audio.numberOfChannels)) throw Error('audio');
  const left = audio.getChannelData(0);
  const right = audio.numberOfChannels === 2 ? audio.getChannelData(1) : left;
  const pcm = new Uint8Array(audio.length * 2);
  const view = new DataView(pcm.buffer);
  for (let i = 0; i < audio.length; i++) {
    const scaled = Math.round(((left[i] ?? 0) + (right[i] ?? 0)) * 16384);
    view.setInt16(2 * i, Math.min(32767, Math.max(-32768, scaled)), true);
  }
  let binary = '';
  for (let i = 0; i < pcm.length; i += 8192) binary += String.fromCharCode(...pcm.subarray(i, i + 8192));
  return btoa(binary);
}
