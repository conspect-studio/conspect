// A/V presentation skew at the renderer: Shaka 4.15.56 (receiver or CAF-default config) in headless Chrome plays an
// HLS stream whose video flashes white for 100 ms and whose audio beeps (1 kHz) for 100 ms at the start of every
// second (see gen-avsync-stream.sh / the engine source avsync.mkv). The page detects
//   video onset: requestVideoFrameCallback, an 8x8 canvas readback of the presented frame, luma crossing 128;
//                time = metadata.expectedDisplayTime (performance.now domain) and mediaTime;
//   audio onset: AudioWorklet on createMediaElementSource(video), RMS crossing 0.03 after silence; frame time is
//                mapped to performance.now with AudioContext.getOutputTimestamp().
// skew = audio onset - video onset for the same second (+ = audio late). Reported per onset with the media-time
// view too (audio onset media time = video.currentTime read in the worklet message handler is NOT used: too coarse).
//   node test-avsync.mjs <masterUrl> [--seconds 60] [--config receiver|caf-default|fast] [--label x]
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { RECEIVER_DIR } from './server.mjs';
import { parseArgs, launchBrowser, watchPage, sleep, waitUntil, save, here } from './lib.mjs';

const args = parseArgs(process.argv.slice(2), { seconds: 60, config: 'fast', label: 'avsync' });
const masterUrl = args._[0];
if (!masterUrl) { console.error('usage: test-avsync.mjs <masterUrl> [--seconds 60] [--config fast|receiver|caf-default]'); process.exit(2); }
const seconds = Number(args.seconds);
const hardStop = setTimeout(() => { console.error('hard timeout'); process.exit(3); }, (seconds + 90) * 1000);

function receiverConfig(which) {
  const src = fs.readFileSync(path.join(RECEIVER_DIR, 'receiver.js'), 'utf8');
  const grab = (name) => { const s = src.indexOf(`var ${name} = {`); const e = src.indexOf('\n  };', s) + 5; return s < 0 ? null : src.slice(s, e); };
  const consts = [/var PRESENTATION_DELAY_S = [0-9.]+;/, /var FAST_PRESENTATION_DELAY_S = [0-9.]+;/, /var RETRY = \{[^}]*\};/].map((r) => (r.exec(src) || [''])[0]).join('\n');
  const body = `${consts}\n${grab('SHAKA_CONFIG')}\n${grab('FAST_SHAKA_CONFIG')}\nreturn { SHAKA_CONFIG, FAST_SHAKA_CONFIG };`;
  const c = new Function(body)();
  return which === 'fast' ? c.FAST_SHAKA_CONFIG : c.SHAKA_CONFIG;
}
const retry = { maxAttempts: 4, baseDelay: 400, backoffFactor: 2, timeout: 30000 };
const CONFIGS = {
  fast: () => receiverConfig('fast'), receiver: () => receiverConfig('slow'),
  'caf-default': () => ({ streaming: { rebufferingGoal: 10, retryParameters: retry, stallThreshold: 5 }, manifest: { retryParameters: retry } })
};

const shakaJs = fs.readFileSync(path.join(here, 'node_modules', 'shaka-player', 'dist', 'shaka-player.compiled.js'));
const workletJs = `class D extends AudioWorkletProcessor { constructor() { super(); this.quiet = 0; this.on = false; this.n = 0; }
  process(inputs) { this.cnt=(this.cnt||0)+1; if(this.cnt%375===0) this.port.postMessage({dbg:1}); const ch = inputs[0] && inputs[0][0]; if (!ch) return true;
    let s = 0; for (let i = 0; i < ch.length; i++) s += ch[i] * ch[i]; const rms = Math.sqrt(s / ch.length);
    // onset: first 128-frame block above 0.1 after >= 0.3 s of silence; sub-block position from the first sample > 0.05
    if (rms > 0.03) { if (!this.on && this.quiet >= 0.3 * sampleRate) { let k = 0; while (k < ch.length && Math.abs(ch[k]) < 0.02) k++; this.port.postMessage({ frame: currentFrame + k }); } this.on = true; this.quiet = 0; }
    else { this.quiet += ch.length; if (this.quiet > 0.05 * sampleRate) this.on = false; }
    return true; } }
registerProcessor('det', D);`;
const html = '<!doctype html><meta charset="utf-8"><body style="margin:0;background:#000"><video id="v" autoplay crossorigin="anonymous" style="width:640px;height:360px"></video><script src="/shaka.js"></script><script src="/run.js"></script>';
const runJs = `(${async function run() {
  const cfg = await (await fetch('/config' + location.search)).json();
  const R = window.__R = { v: [], a: [], errors: [], buffering: [], discont: [], loaded: false, version: shaka.Player.version, ctxRate: 0, outLat: 0, baseLat: 0 };
  shaka.polyfill.installAll();
  const v = document.getElementById('v');
  const p = new shaka.Player(); await p.attach(v); p.configure(cfg.config);
  p.addEventListener('error', (e) => R.errors.push({ code: e.detail && e.detail.code, data: String(e.detail && e.detail.data).slice(0, 160) }));
  p.addEventListener('buffering', (e) => R.buffering.push({ at: performance.now(), on: e.buffering }));
  const ctx = new AudioContext(); await ctx.resume(); R.ctxRate = ctx.sampleRate; R.baseLat = ctx.baseLatency; R.outLat = ctx.outputLatency || 0;
  await ctx.audioWorklet.addModule('/worklet.js');
  const src = ctx.createMediaElementSource(v); const node = new AudioWorkletNode(ctx, 'det'); src.connect(node); node.connect(ctx.destination);
  node.port.onmessage = (e) => { if (e.data.dbg) { R.dbg = (R.dbg||0)+1; R.lastCt = v.currentTime; R.vpaused = v.paused; R.vmuted = v.muted; R.vol=v.volume; return; } const ts = ctx.getOutputTimestamp(); const t = ts.performanceTime + (e.data.frame / ctx.sampleRate - ts.contextTime) * 1000; R.a.push({ t, ct: v.currentTime }); };
  const cv = document.createElement('canvas'); cv.width = 8; cv.height = 8; const g = cv.getContext('2d', { willReadFrequently: true });
  let was = false;
  const cb = (now, m) => { g.drawImage(v, 0, 0, 8, 8); const d = g.getImageData(0, 0, 8, 8).data; let s = 0; for (let i = 0; i < d.length; i += 4) s += d[i]; const hi = s / 64 > 128;
    if (hi && !was) R.v.push({ t: m.expectedDisplayTime, now, mt: m.mediaTime }); was = hi; v.requestVideoFrameCallback(cb); };
  v.requestVideoFrameCallback(cb);
  R.t0 = performance.now();
  try { await p.load(cfg.url, null, 'application/vnd.apple.mpegurl'); R.loaded = true; v.play().catch(() => {}); }
  catch (e) { R.errors.push({ code: e && e.code, data: String(e && e.data || e).slice(0, 200), load: true }); }
  window.__stats = () => { const s = p.getStats(); return { stalls: s.stallsDetected, gaps: s.gapsJumped, latency: s.liveLatency, buffered: v.buffered.length ? [...Array(v.buffered.length).keys()].map((i) => [v.buffered.start(i), v.buffered.end(i)]) : [], ct: v.currentTime }; };
}.toString()})();`;

const median = (a) => { const s = [...a].sort((x, y) => x - y); return s.length ? s[Math.floor(s.length / 2)] : null; };
const server = http.createServer((req, res) => {
  const u = new URL(req.url, 'http://x');
  const send = (type, body) => { res.writeHead(200, { 'content-type': type }); res.end(body); };
  if (u.pathname === '/') return send('text/html', html);
  if (u.pathname === '/shaka.js') return send('text/javascript', shakaJs);
  if (u.pathname === '/run.js') return send('text/javascript', runJs);
  if (u.pathname === '/worklet.js') return send('text/javascript', workletJs);
  if (u.pathname === '/config') return send('application/json', JSON.stringify({ url: masterUrl, config: CONFIGS[args.config]() }));
  res.writeHead(404); res.end();
});
await new Promise((r) => server.listen(0, '::', r));
const browser = await launchBrowser();
let out = { pass: false };
try {
  const page = await browser.newPage();
  const log = await watchPage(page);
  await page.goto(`http://localhost:${server.address().port}/`, { waitUntil: 'load', timeout: 30000 });
  await waitUntil(() => page.evaluate(() => window.__R && window.__R.loaded), 30000, 'Shaka load');
  const samples = [];
  const end = Date.now() + seconds * 1000;
  while (Date.now() < end) { await sleep(1000); samples.push(await page.evaluate(() => window.__stats && window.__stats()).catch(() => null)); }
  const R = await page.evaluate(() => window.__R);
  // pair every audio onset with the video onset nearest in time (|d| < 0.5 s); the sources are 1 s periodic so a
  // skew beyond +-0.5 s would alias: that is reported as unpaired
  const rows = [];
  for (const a of R.a) {
    let best = null; for (const v of R.v) { const d = a.t - v.t; if (best === null || Math.abs(d) < Math.abs(best.d)) best = { d, v }; }
    if (best && Math.abs(best.d) < 500) rows.push({ at: Math.round(a.t - R.t0), skew_ms: Math.round(best.d * 10) / 10, mt: best.v.mt });
  }
  const sk = rows.slice(3).map((r) => r.skew_ms);        // drop the start-up pairs
  const stalls = samples.length ? samples[samples.length - 1] : null;
  out = { config: args.config, onsets: { video: R.v.length, audio: R.a.length, paired: rows.length }, skew_ms: { median: median(sk), min: Math.min(...sk), max: Math.max(...sk), p95abs: median(sk.map(Math.abs).sort((x, y) => y - x).slice(0, Math.max(1, Math.floor(sk.length * 0.05)))) },
    errors: R.errors, rebuffer_events: R.buffering.length, stats: stalls, outputLatency_s: R.outLat, dbg: R.dbg, lastCt: R.lastCt, vpaused: R.vpaused, vmuted: R.vmuted, vol: R.vol, rows, pass: sk.length >= 5 };
  console.log('AVSYNC ' + JSON.stringify({ ...out, rows: undefined }));
  save(`${args.label}.json`, out);
} catch (e) { console.error(e && e.stack || e); } finally { await browser.close().catch(() => {}); server.closeAllConnections(); server.close(); clearTimeout(hardStop); }
process.exit(out.pass ? 0 : 1);
