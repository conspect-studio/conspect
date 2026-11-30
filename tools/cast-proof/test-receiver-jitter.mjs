// Jitter proof of the fast preset's live margin: a 1 s / 10-segment stream whose media playlists are frozen for
// 2.5 to 3.5 s every ~30 s (late, then bursty publishing, like the cast HLS measured on a real host: p99 1.75 s, max
// 3.5 s). Plays the receiver (REAL CAF SDK, fake platform) and counts stalls (BUFFERING after the first PLAYING) and
// the steady-state latency. Run it against two receiver trees to compare before and after:
//   node test-receiver-jitter.mjs [--seconds 300] [--receiver <dir>] [--label after] [--gap-min 2500 --gap-max 3500 --every 30000]
//   before: git show origin/main:<path> into a dir and pass --receiver <dir>
import path from 'node:path';
import { execFileSync } from 'node:child_process';
import { startServer, RECEIVER_DIR } from './server.mjs';
import { startFakePlatform, NS_CONSPECT } from './fake-cast-platform.mjs';
import { parseArgs, openReceiver, startGenerator, waitForSegments, senderMedia, check, finish, save, sleep, outDir } from './lib.mjs';

const args = parseArgs(process.argv.slice(2), { seconds: 300, label: 'after', 'gap-min': 2500, 'gap-max': 3500, every: 30000 });
const seconds = Number(args.seconds);
const TOKEN = 'jitterAAAAAAAAAAAAAAAAAAAAAAAAAAAAA';
const streamDir = path.join(outDir, 'streams', 'jitter-' + args.label);
const hardStop = setTimeout(() => { console.error('hard timeout'); process.exit(3); }, (seconds + 180) * 1000);
const pct = (a, p) => { if (!a.length) return null; const s = [...a].sort((x, y) => x - y); return s[Math.min(s.length - 1, Math.floor(p * s.length))]; };
const r1 = (v) => (v === null ? null : Math.round(v * 10) / 10);

let generator; let server; let failures = 1;
try {
  execFileSync(path.join(path.dirname(new URL(import.meta.url).pathname), 'make-cert.sh'), [path.join(outDir, 'tls')]);
  const tag = `j${Date.now() % 100000}`;
  generator = startGenerator('reference', streamDir, seconds + 120, { GEN: tag, SEG: '1', WINDOW: '10' });
  await waitForSegments(streamDir, 10, 60000, tag);
  server = await startServer({ receiverDir: args.receiver ? path.resolve(String(args.receiver)) : RECEIVER_DIR, tokens: { [TOKEN]: streamDir },
    tls: { key: path.join(outDir, 'tls', 'key.pem'), cert: path.join(outDir, 'tls', 'cert.pem') } });
  const ctx = await openReceiver(server.secureOrigin + '/cast/receiver/', startFakePlatform);
  let part;
  try {
    const loadAt = Date.now();
    ctx.platform.load(senderMedia(`${server.secureOrigin}/cast/${TOKEN}/master.m3u8`));
    const first = await ctx.platform.waitForMediaStatus((s) => s.playerState === 'PLAYING', 20000, loadAt);
    const playAt = first.at;
    await sleep(20000);                                        // settle, then the jitter starts
    const jitterAt = Date.now();
    server.setJitter({ everyMs: Number(args.every), minMs: Number(args['gap-min']), maxMs: Number(args['gap-max']), firstMs: 5000 });
    await sleep(seconds * 1000);
    const end = Date.now();
    const p = await ctx.probe();
    const gaps = server.jitterGaps();
    const st = ctx.platform.mediaStatuses(jitterAt).map((s) => [s.at, s.playerState]).filter((x, i, a) => i === 0 || x[1] !== a[i - 1][1]);
    const buffering = st.filter((x, i) => x[1] === 'BUFFERING' && i > 0).length;
    // The receiver's own stall counter and margin (reports on the custom namespace).
    const reports = ctx.platform.custom(NS_CONSPECT, jitterAt).map((e) => e.data).filter((r) => r && r.stats);
    const last = reports[reports.length - 1] || {};
    const samples = p.samples.filter((x) => x.at >= jitterAt && x.at <= end);
    const lat = samples.map((x) => x.extra && x.extra.latency).filter((v) => typeof v === 'number' && v > 0);
    const buf = samples.map((x) => x.ahead).filter((v) => typeof v === 'number');
    const waiting = p.events.filter((e) => e.at >= jitterAt && e.type === 'waiting').length;
    const frozenMs = samples.filter((x, i, a) => i > 0 && x.ct === a[i - 1].ct).length * 1000;
    const m = {
      label: args.label, receiver: args.receiver || 'engine copy', seconds, gaps: gaps.length, gap_ms: gaps.map((g) => g.ms),
      stalls_receiver: last.stats ? last.stats.stalls : null, buffering_status_transitions: buffering, waiting_events: waiting, frozen_s_approx: frozenMs / 1000,
      latency_s: { median: r1(pct(lat, 0.5)), p95: r1(pct(lat, 0.95)), min: r1(Math.min(...lat)), max: r1(Math.max(...lat)) },
      buffer_ahead_s: { median: r1(pct(buf, 0.5)), p05: r1(pct(buf, 0.05)) },
      margin_s: last.nerd ? last.nerd.margin_s : null, final_state: last.state || null
    };
    console.log('JITTER ' + JSON.stringify(m));
    part = { name: `jitter-${args.label}`, informational: true, metrics: m,
      checks: [check('played through the jitter', samples.length > seconds * 0.8, samples.length, `> ${seconds * 0.8}`), check('jitter gaps injected', gaps.length >= Math.floor(seconds / (Number(args.every) / 1000)) - 1, gaps.length, '>= expected')] };
    save(`jitter-${args.label}.json`, { m, st });
  } finally { await ctx.close(); }
  failures = finish('test-receiver-jitter', [part], {});
} catch (e) {
  console.error('test-receiver-jitter failed:', e && e.stack || e);
} finally {
  clearTimeout(hardStop);
  if (generator) await generator.stop().catch(() => {});
  if (server) await server.close().catch(() => {});
}
process.exit(failures ? 1 : 0);
