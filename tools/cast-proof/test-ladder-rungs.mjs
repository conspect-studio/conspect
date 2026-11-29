// ADR-0114 slices 4 and 5 in the harness: the real CAF SDK + the engine-served receiver, against the REAL engine with
// `[cast] ladder = ["moq","webrtc","hls"]`. The receiver must reach the expected rung, show frames (counted by
// requestVideoFrameCallback), keep the CAF media session correct, report the rung and a latency, and step down.
//   node test-ladder-rungs.mjs --origin <https receiver origin> --api <engine api base> --token <cast token> --stream <id>
//        --expect moq|webrtc|hls [--seconds 20] [--moq-spki <base64 sha256 of the listener's SPKI>] [--label name]
// Chrome flags for WebTransport to a self-signed listener come from CAST_PROOF_CHROME_ARGS (see run-rungs.sh).
import { startFakePlatform, NS_CONSPECT } from './fake-cast-platform.mjs';
import { parseArgs, launchBrowser, watchPage, installSampler, check, finish, sleep, getJson, senderMedia, redactUrl } from './lib.mjs';

const args = parseArgs(process.argv.slice(2), { seconds: 20, label: 'ladder-rungs', expect: 'moq' });
const origin = args.origin; const token = args.token; const seconds = Number(args.seconds);
const master = `${origin}/cast/${token}/master.m3u8`;
const auth = { authorization: `Bearer ${process.env.CAST_PROOF_BEARER || 'admin.castproof'}` };
const hardStop = setTimeout(() => { console.error('hard timeout'); process.exit(3); }, (seconds + 90) * 1000);
let platform; let browser; let failures = 1;
try {
  platform = await startFakePlatform();
  browser = await launchBrowser();
  const page = await browser.newPage();
  const log = await watchPage(page);
  await page.evaluateOnNewDocument(installSampler);
  await page.goto(`${origin}/cast/receiver/`, { waitUntil: 'load', timeout: 30000 });
  await platform.waitForReceiver(20000);
  await sleep(500);
  const loadAt = Date.now();
  platform.load(senderMedia(master));
  let playing = null;
  try { playing = await platform.waitForMediaStatus((s) => s.playerState === 'PLAYING', 20000, loadAt); } catch { /* checked */ }
  const toPlaying = playing ? playing.at - loadAt : null;
  // Count frames over the run, on the element the receiver plays in.
  const frames = [];
  const end = Date.now() + seconds * 1000;
  while (Date.now() < end) {
    frames.push(await page.evaluate(() => { const v = document.querySelector('video') || document.getElementById('player').shadowRoot.querySelector('video'); const q = v ? v.getVideoPlaybackQuality() : null;
      return { at: Date.now(), t: v ? v.currentTime : null, total: q ? q.totalVideoFrames - q.droppedVideoFrames : null, tot: q ? q.totalVideoFrames : null, drop: q ? q.droppedVideoFrames : null, ct2: v ? v.currentTime : null, src: v ? String(v.currentSrc).slice(0, 9) : null, obj: !!(v && v.srcObject), w: v ? v.videoWidth : 0 }; }));
    await sleep(1000);
  }
  const doc = await getJson(`${args.api}/api/v1/cast/streams/${args.stream}`, 'GET', null, auth);
  const tr = doc.transport || {}; const rx = doc.receiver || {}; const rep = doc.last_report && doc.last_report.report;
  const statuses = platform.mediaStatuses(loadAt);
  const last = frames[frames.length - 1]; const mid = frames[Math.floor(frames.length / 2)];
  const fps = last && mid && last.at > mid.at ? (last.total - mid.total) / ((last.at - mid.at) / 1000) : 0;
  const idle = statuses.filter((s) => s.playerState === 'IDLE' && s.idleReason && s.idleReason !== 'INTERRUPTED' && s.idleReason !== undefined);
  const lm = tr.latency_ms || null;
  const checks = [
    check('MEDIA_STATUS PLAYING within 20 s', toPlaying !== null, toPlaying, '<= 20000'),
    check(`the receiver REPORTS the ${args.expect} rung (its own report, not the engine's offer)`, rep && rep.transport && rep.transport.rung === args.expect, rep && rep.transport && rep.transport.rung, args.expect),
    check(`the element plays the ${args.expect} picture (blob: URL / srcObject, not the HLS manifest)`, args.expect === 'moq' ? last.src === 'blob:http' : args.expect === 'webrtc' ? last.obj : !last.obj, JSON.stringify([last.src, last.obj]), args.expect),
    check('frames presented at 25..31 fps over the second half', fps >= 25 && fps <= 31, fps.toFixed(1), '25..31'),
    check('picture size', last && last.w === Number(args.width || 1280), last && last.w, '1280'),
    check('no final IDLE status in the run', idle.length === 0, idle.length ? JSON.stringify(idle[0]) : 0, '0'),
    check('engine stored the probe (wt, mse, frames)', rx.caps && rx.caps.mse === true && rx.caps.frames === 'rvfc', JSON.stringify(rx.caps || null).slice(0, 120), 'caps'),
    check('first_frame_ms reported', typeof tr.first_frame_ms === 'number' && tr.first_frame_ms > 0 && tr.first_frame_ms < 15000, tr.first_frame_ms, '1..15000'),
    check('latency reported by frame (or unavailable on WebRTC without rtp metadata)', args.expect === 'hls' ? true : (!!lm || tr.latency_method === 'unavailable'), JSON.stringify([tr.latency_method, lm]), 'figure'),
    check('zero page errors', log.pageErrors.length === 0, log.pageErrors[0], '0'),
    check('zero CSP violations', (await log.csp()).length === 0, JSON.stringify(await log.csp()).slice(0, 300), '0'),
    check('token never logged', log.console.filter((l) => l.includes('[conspect-cast]') && l.includes(token)).length === 0, '', '0')
  ];
  console.log('FPS ' + frames.slice(1).map((f, i) => f.total - frames[i].total).join(',') + ' TOT ' + frames.slice(1).map((f, i) => f.tot - frames[i].tot).join(',') + ' DROP ' + frames.slice(1).map((f, i) => f.drop - frames[i].drop).join(',') + ' CT ' + frames.slice(1).map((f, i) => (f.ct2 - frames[i].ct2).toFixed(1)).join(','));
  console.log('TRANSPORT ' + JSON.stringify(tr));
  console.log('CONSOLE ' + log.console.filter((l) => l.includes('[conspect-cast]')).slice(-400).join('\n'));
  failures = finish('test-ladder-rungs', [{ name: args.label, checks, metrics: { to_playing_ms: toPlaying, fps, transport: tr } }], { master: redactUrl(master), expect: args.expect });
} catch (e) {
  console.error('failed:', e && e.stack || e);
  console.log('RESULT ' + JSON.stringify({ test: 'test-ladder-rungs', pass: false, failed: [String(e && e.message || e)] }));
  failures = 1;
} finally {
  clearTimeout(hardStop);
  if (browser) await browser.close().catch(() => {});
  if (platform) await platform.close().catch(() => {});
}
process.exit(failures ? 1 : 0);
