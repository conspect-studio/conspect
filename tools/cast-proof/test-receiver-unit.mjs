// Unit checks of receiver.js helpers that need no browser (#418 review ABUSE-3): the report size limit is counted in
// UTF-8 bytes, as the engine counts it, so non-ASCII track names cannot push every report over the limit.
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { check as mk, finish } from './lib.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
const src = readFileSync(path.join(here, '../../crates/multiview-control/src/cast_receiver/receiver.js'), 'utf8');
const def = src.match(/function utf8Length\(text\) \{[\s\S]*?\n {2}\}/);
const checks = [];
const check = (name, pass, got) => checks.push(mk(name, !!pass, String(got), 'pass'));
check('utf8Length is defined in receiver.js', def, def ? 'found' : 'missing');
if (def) {
  const utf8Length = new Function(`${def[0]}; return utf8Length;`)();
  const samples = ['', 'abc', 'é', '中文', '😀', '\uD800x', 'x\uDC00', '中'.repeat(64), JSON.stringify({ name: '音声'.repeat(40) })];
  for (let i = 0; i < 200; i++) {
    let s = '';
    for (let j = 0; j < 40; j++) s += String.fromCharCode(Math.floor(Math.random() * 0xffff));
    samples.push(s);
  }
  const bad = samples.filter((s) => utf8Length(s) !== Buffer.byteLength(s, 'utf8'));
  check('utf8Length equals Buffer.byteLength on ASCII, BMP, astral, lone surrogates and random strings', bad.length === 0, `${bad.length} mismatch(es) of ${samples.length}`);
  check('the size checks use utf8Length, never body.length', !/body\.length\s*>/.test(src) && /utf8Length\(body\) > limit/.test(src), 'source scan');
  const fit = src.match(/function fitReport\(report, limit\) \{[\s\S]*?\n {2}\}/);
  const shrink = src.match(/function shrinkNerd\(n\) \{[\s\S]*?\n {2}\}/);
  check('fitReport and shrinkNerd found', fit && shrink, 'found');
  if (fit && shrink) {
    const api = new Function(`${def[0]} ${shrink[0]} ${fit[0]} return fitReport;`)();
    const mkReport = () => ({ v: 1, state: 'playing', error: { message: '音'.repeat(300) }, tracks: { audio: Array.from({ length: 16 }, (_, i) => ({ id: i, name: '音声'.repeat(20), language: 'ja', active: false })), text: [] },
      keys: Array.from({ length: 6 }, () => ({ k: 'ArrowUp', c: 'ArrowUp', kc: 38, w: 38, a: 'up', t: 1 })), device: 'Mozilla/5.0 '.repeat(20),
      nerd: { v: 1, at_ms: 1, rung: 'moq', rung_mode: 'locked', rtt_ms: 9, latency_ms: { median: 1, p95: 2 }, buffer_s: { video: 1, audio: 1 }, res: { w: 1, h: 1, fps: 1 }, frames: { decoded: 1, dropped: 0, stalls: 0 },
        steps: Array.from({ length: 8 }, () => ({ at_ms: 1, from: 'webrtc', to: 'hls', reason: 'stall' })), env: { chrome: '1', build: 'ui2' }, codec: { video: 'x'.repeat(24), audio: 'y'.repeat(24) }, sub: { fmt: 'WebVTT', cues: 1 } }, at_ms: 1 });
    const r = mkReport(); const body = api(r, 2048);
    check('fitReport: a large multibyte report fits 2048 UTF-8 bytes, or is refused', body === null || Buffer.byteLength(body, 'utf8') <= 2048, body ? Buffer.byteLength(body, 'utf8') : 'null');
    check('fitReport: the result is the same document that was mutated (valid JSON)', body === null || JSON.stringify(JSON.parse(body)) === JSON.stringify(r), 'ok');
    const small = { v: 1, state: 'idle', error: null, nerd: null, keys: null, tracks: null, device: 'x' };
    check('fitReport: a small report is untouched', api(small, 2048) === JSON.stringify({ v: 1, state: 'idle', error: null, nerd: null, keys: null, tracks: null, device: 'x' }), 'ok');
    check('fitReport: an unfittable report returns null', api({ v: 1, error: null, junk: 'x'.repeat(5000) }, 2048) === null, 'ok');
  }
}
process.exit(finish('receiver-unit', [{ name: 'utf8', checks, metrics: {} }]) ? 1 : 0);
