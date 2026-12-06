// Unit tests of the receiver's push-rung client files (ADR-0114 slices 4 and 5): ladder.js, rtc.js and the
// ConspectProbe hooks they use. No browser, no network:  node test-ladder-unit.mjs
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const dir = path.resolve(here, '..', '..', 'crates', 'multiview-control', 'src', 'cast_receiver');
let failed = 0; let passed = 0; const failedNames = [];
function check(name, ok, detail = '') {
  if (ok) passed += 1; else { failed += 1; failedNames.push(name); }
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${ok ? '' : `  ${detail}`}`);
}
function load(file, sandbox) { vm.runInContext(fs.readFileSync(path.join(dir, file), 'utf8'), sandbox, { filename: file }); }
function ctx(extra = {}) {
  const timers = [];
  const sandbox = { console: { info() {} }, setInterval: (f, ms) => { timers.push([f, ms]); return timers.length; }, clearInterval() {}, setTimeout, clearTimeout, Date, Math, JSON, performance: { now: () => 1000, timeOrigin: 0 }, document: { createElement: () => ({}), head: { appendChild() {} } }, ...extra };
  sandbox.window = sandbox; vm.createContext(sandbox); sandbox.timers = timers; return sandbox;
}

// ---- audio rows of the master playlist, in slot order
{
  const sb = ctx(); load('probe.js', sb); load('ladder.js', sb);
  const rows = sb.ConspectLadder.audioRows('#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Program",LANGUAGE="en",URI="a.m3u8"\n#EXT-X-MEDIA:TYPE=SUBTITLES,NAME="English",LANGUAGE="en"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="Commentary",LANGUAGE="de"\n');
  check('audioRows lists the AUDIO renditions in order and skips SUBTITLES', rows.length === 2 && rows[0].name === 'Program' && rows[1].language === 'de', JSON.stringify(rows));
  check('audioRows bounds a long name', sb.ConspectLadder.audioRows('#EXT-X-MEDIA:TYPE=AUDIO,NAME="' + 'x'.repeat(500) + '"')[0].name.length === 64);
  check('ladder.js does nothing until begin(): no rung, no history', sb.ConspectLadder.rung() === null && sb.ConspectLadder.history().length === 0);
}

// ---- RTP unwrap across 2^32 (decision 2: nearest congruent value to the expected engine time)
{
  const sb = ctx({ RTCPeerConnection: function () {}, MediaStream: function () {} }); load('rtc.js', sb);
  const unwrap = sb.ConspectRtc.unwrap;
  const PERIOD_US = 4294967296 * 1e6 / 90000;
  const near = (a, b) => Math.abs(a - b) < 20;
  const e = 5 * PERIOD_US + 1234567;               // engine time in the sixth RTP cycle
  const rtp = Math.floor(e * 90000 / 1e6) % 4294967296;
  check('unwrap recovers the engine time in a later RTP cycle', near(unwrap(rtp, e + 150000), e), `${unwrap(rtp, e + 150000)} vs ${e}`);
  const eb = 3 * PERIOD_US - 1000;                 // just before a wrap; the frame is 40 ms behind the expected time
  const rtpb = Math.floor(eb * 90000 / 1e6) % 4294967296;
  check('unwrap on the low side of the wrap', near(unwrap(rtpb, eb + 40000), eb), '');
  const ea = 3 * PERIOD_US + 1000;                 // just after the wrap, expected time just before it
  const rtpa = Math.floor(ea * 90000 / 1e6) % 4294967296;
  check('unwrap across the wrap (expected before, frame after)', near(unwrap(rtpa, 3 * PERIOD_US - 5000), ea), '');
}

// ---- probe hooks: mapper, epoch pair, frame mapping unavailable without rtpTimestamp
{
  const sb = ctx({ XMLHttpRequest: function () {}, localStorage: null, navigator: { userAgent: 'x' } }); load('probe.js', sb);
  const P = sb.ConspectProbe;
  check('probe: no mapping before start', P.wallUsForEngineTime(1) === null && P.expectedEngineTimeUs(1) === null && P.ctx() === null);
  const video = { requestVideoFrameCallback() { return 1; }, paused: false, ended: false };
  P.start({ base: 'https://h/cast/t/', master: '', video: () => video, playerManager: {}, storage: null, need: () => ({ subtitles: true, audio: 'Program' }) });
  const r = P.ctx();
  check('probe: need() reaches the ladder body', JSON.stringify(P.needNow(r)) === '{"subtitles":true,"audio":"Program"}', JSON.stringify(P.needNow(r)));
  r.epoch = { media_us: 1000000, wall_unix_us: 5000000, generation: 1 };
  check('probe: engine wall time of an engine media time from the clock pair', P.wallUsForEngineTime(1500000) === 5500000);
  r.clock.add(0, 100, 110, 20, 1);                 // offset +95 us
  const exp = P.expectedEngineTimeUs(5400000 - 95);
  check('probe: the engine time expected now from the receiver clock', Math.abs(exp - 1400000) < 1, String(exp));
  P.setMapper(() => 123); P.setRung('moq'); P.setResets(() => ({ soft: 2, hard: 1, last: 'x' }));
  const t = P.transport();
  check('probe: rung and resets are reported', t.rung === 'moq' && t.resets.soft === 2 && t.resets.hard === 1, JSON.stringify(t));
  P.rearm();
  check('probe: rearm clears the attempt frames and the stall flag', P.attemptFrames() === 0 && P.ctx().stalled === false);
  P.stop();
  check('probe: stop clears the context', P.ctx() === null);
}

// ---- ladder state machine with a fake player: step-down chain, hook failure, memory, tracks
{
  const stored = {};
  const calls = []; const loads = []; let hlsReloads = 0;
  const sb = ctx({
    localStorage: { getItem: (k) => stored[k] || null, setItem: (k, v) => { stored[k] = v; } },
    cast: { framework: { messages: {
      Track: function () {}, TrackType: { AUDIO: 'AUDIO' }, MediaInformation: function () {}, StreamType: { LIVE: 'LIVE' },
      LoadRequestData: function () {} }, PlaybackConfig: function () {} } },
    ConspectMoq: { open(lease, opts) { sb.moqOpts = opts; return { url: 'blob:x', counts: () => ({ soft: 0, hard: 0, last: null }), close() { sb.moqClosed = (sb.moqClosed || 0) + 1; }, renew() {}, setAudio: () => true, engineTime: () => null }; } },
    location: { origin: 'https://h' }, MoqVendor: {}, ConspectRtc: { open(o) { sb.rtcOpts = o; return { hooked: () => true, close() { sb.rtcClosed = (sb.rtcClosed || 0) + 1; }, wallUs: () => null }; } }
  });
  // A minimal probe stand-in: only what ladder.js calls.
  const probe = {
    ctx: () => ({ firstFrameMs: null }), rearm() { probe.frames = 0; }, frames: 0, attemptFrames: () => probe.frames,
    call(failed, cb) { calls.push(failed); cb(probe.next.shift() || null); }, next: [],
    rememberFailure(st, rung) { st.setItem('r:' + rung, '1'); }, setRung(r) { probe.rung = r; }, setMapper() {}, setResets() {},
    latencyFrom() {}, monoUs: () => 1, readSkip: () => ({})
  };
  sb.ConspectProbe = probe; load('ladder.js', sb);
  const L = sb.ConspectLadder;
  const pm = { getPlayerState: () => 'PLAYING', load(r) { loads.push(r); return null; } };
  function begin() { L.begin({ base: 'https://h/cast/t/', master: '#EXT-X-MEDIA:TYPE=AUDIO,NAME="Program",LANGUAGE="en"\n#EXT-X-MEDIA:TYPE=AUDIO,NAME="Commentary",LANGUAGE="de"', video: () => ({ currentTime: 0, buffered: { length: 0 } }), playerManager: pm, url: 'https://h/cast/t/master.m3u8', customData: {}, metadata: {}, need: () => ({ subtitles: false, audio: null }), reloadHls: () => { hlsReloads += 1; } }); }
  const lease = { rung: 'moq', url: 'https://h/moq/?ticket=x', broadcast: 'media', video: { codec: 'avc1.64001F', coded_width: 640, coded_height: 360 }, audio: [{ track: 'main', codec: 'mp4a.40.2', sample_rate: 48000, number_of_channels: 2 }], expires_in_ms: 30000 };
  begin();
  L.onAnswer({ v: 1, attach: lease, then: ['webrtc', 'hls'] });
  check('onAnswer(moq) opens the MoQ player', !!sb.moqOpts);
  // Step down on a connect failure: reported with the stage, remembered, next rung from the engine's answer.
  probe.next.push({ v: 1, attach: { rung: 'webrtc', whep: 'whep' }, then: ['hls'] });
  check('MoQ swapped the original HLS item', loads.length === 1 && loads[0].media.contentUrl === 'blob:x');
  sb.moqOpts.onFail('connect', 'boom');
  check('failure is reported to the engine with rung and stage', calls[0] && calls[0].rung === 'moq' && calls[0].stage === 'connect', JSON.stringify(calls));
  check('failure is remembered for the device (15 minutes)', stored['r:moq'] === '1');
  check('the MoQ player is closed on step-down', sb.moqClosed === 1);
  check('the engine\'s next rung is tried (webrtc)', !!sb.rtcOpts && sb.rtcOpts.whep === 'whep');
  probe.next.push({ v: 1, attach: { rung: 'hls' }, then: [] });
  sb.rtcOpts.onFail('hook', 'element took no stream');
  check('a hook failure is reported with stage hook', calls[1] && calls[1].rung === 'webrtc' && calls[1].stage === 'hook', JSON.stringify(calls[1]));
  check('failed WebRTC hook restores HLS after the MoQ swap', hlsReloads === 1 && L.rung() === 'hls');
  check('a rung is never tried twice in one load (no step up)', (() => { L.onAnswer({ v: 1, attach: lease, then: [] }); return sb.moqClosed === 1; })());
  L.stop();
  // A rejected WebRTC offer never replaced the healthy HLS item.
  const reloadsBeforeRtc = hlsReloads;
  const loadsBeforeRtc = loads.length;
  begin();
  L.onAnswer({ v: 1, attach: { rung: 'webrtc', whep: 'whep' }, then: ['hls'] });
  probe.next.push({ v: 1, attach: { rung: 'hls' }, then: [] });
  sb.rtcOpts.onFail('connect', 'answer refused');
  check('connect failure before a swap does not restart HLS', hlsReloads === reloadsBeforeRtc && loads.length === loadsBeforeRtc && L.rung() === 'hls');
  L.stop();
  // Subtitles needed: stays on HLS from the start.
  begin(); L.stop();
  L.begin({ base: 'https://h/cast/t/', master: '', video: () => null, playerManager: pm, url: 'u', need: () => ({ subtitles: true }), reloadHls() {} });
  const before = sb.moqOpts; sb.moqOpts = null;
  L.onAnswer({ v: 1, attach: lease, then: [] });
  check('subtitles needed: the MoQ rung is not started', sb.moqOpts === null); sb.moqOpts = before;
  L.stop();
  check('stop closes everything and clears the state', L.rung() === null);
  // A failed HEVC MoQ attempt is the codec's failure: HEVC is remembered as unusable and dropped from the caps, MoQ
  // is tried once more (with the H.264 lease the engine now offers), and only a second failure steps down.
  {
    const ctxCaps = { mse_video: ['hevc', 'h264'] };
    const savedCtx = probe.ctx;
    probe.ctx = () => ({ firstFrameMs: null, caps: ctxCaps });
    probe.withoutHevc = (r) => { r.caps.mse_video = r.caps.mse_video.filter((f) => f !== 'hevc'); };
    let hevcRemembered = 0;
    probe.rememberHevcFailure = () => { hevcRemembered += 1; };
    const before = calls.length;
    sb.moqOpts = null;
    begin();
    const hevcLease = { ...lease, video: { codec: 'hvc1.1.6.L120.90', coded_width: 1920, coded_height: 1080 } };
    L.onAnswer({ v: 1, attach: hevcLease, then: ['webrtc', 'hls'] });
    const firstOpts = sb.moqOpts;
    probe.next.push({ v: 1, attach: lease, then: ['webrtc', 'hls'] });
    firstOpts.onFail('stall', 'no frame for 2 s');
    check('an HEVC MoQ failure retries MoQ with the H.264 lease', sb.moqOpts !== firstOpts && !!sb.moqOpts, '');
    check('the HEVC failure is remembered and HEVC is dropped from the caps', hevcRemembered === 1 && JSON.stringify(ctxCaps.mse_video) === '["h264"]', JSON.stringify(ctxCaps));
    check('the HEVC failure is reported as a codec failure (MoQ kept)', calls.length === before + 1 && calls[calls.length - 1] && calls[calls.length - 1].rung === 'moq' && calls[calls.length - 1].stage === 'codec' && /^hevc: /.test(calls[calls.length - 1].detail), JSON.stringify(calls.slice(before)));
    probe.next.push({ v: 1, attach: { rung: 'webrtc', whep: 'whep' }, then: ['hls'] });
    sb.rtcOpts = null;
    sb.moqOpts.onFail('stall', 'no frame for 2 s');
    check('a second MoQ failure (H.264) steps down to WebRTC', !!sb.rtcOpts && calls[calls.length - 1] && calls[calls.length - 1].rung === 'moq', JSON.stringify(calls.slice(before)));
    L.stop();
    // The engine answers the codec failure with WebRTC (MoQ not served now): when WebRTC then fails, the ladder
    // steps down to HLS, never back up to MoQ.
    sb.moqOpts = null; sb.rtcOpts = null;
    ctxCaps.mse_video = ['hevc', 'h264'];
    begin();
    L.onAnswer({ v: 1, attach: hevcLease, then: ['webrtc', 'hls'] });
    probe.next.push({ v: 1, attach: { rung: 'webrtc', whep: 'whep' }, then: ['hls'] });
    const hevcOpts = sb.moqOpts;
    hevcOpts.onFail('stall', 'no frame for 2 s');
    check('a codec failure answered with WebRTC starts WebRTC', !!sb.rtcOpts, '');
    probe.next.push({ v: 1, attach: lease, then: ['hls'] });
    sb.moqOpts = null;
    sb.rtcOpts.onFail('stall', 'peer connection closed');
    check('WebRTC failing after the codec failure never climbs back to MoQ', sb.moqOpts === null && L.rung() === 'hls', `moq=${!!sb.moqOpts} rung=${L.rung()}`);
    L.stop();
    probe.ctx = savedCtx;
  }
  // An HEVC lease (the engine chose hvc1 for a receiver that decodes it) is accepted and played, never refused.
  sb.moqOpts = null;
  begin();
  L.onAnswer({ v: 1, attach: { ...lease, video: { codec: 'hvc1.1.6.L120.90', coded_width: 1920, coded_height: 1080 } }, then: ['webrtc', 'hls'] });
  check('an hvc1 lease opens the MoQ player', !!sb.moqOpts);
  L.stop();
  for (const codec of ['hvc1.1.6', 'hev1.1.6.L120.90', 'vp09.00.10.08', 'hvc1.1.6.L120.90;x']) {
    sb.moqOpts = null;
    probe.next.push({ v: 1, attach: { rung: 'hls' }, then: [] });
    begin();
    L.onAnswer({ v: 1, attach: { ...lease, video: { codec, coded_width: 640, coded_height: 360 } }, then: ['hls'] });
    check(`a lease with codec ${codec} is refused`, sb.moqOpts === null);
    L.stop();
  }
}

// ---- review findings: a sender STOP is never consumed; a stale attempt cannot act; need.audio bounds; WebRTC only slot 0
{
  const loads = [];
  const sb = ctx({ localStorage: { getItem: () => null, setItem() {} },
    cast: { framework: { messages: { Track: function () {}, TrackType: { AUDIO: 'AUDIO', TEXT: 'TEXT' }, TextTrackType: { SUBTITLES: 'SUBTITLES' }, MediaInformation: function () {}, StreamType: { LIVE: 'LIVE' }, LoadRequestData: function () {} } } },
    location: { origin: 'https://h' }, MoqVendor: {}, ConspectMoq: { open() { return { url: 'blob:x', counts: () => ({}), close() {}, renew() {}, setAudio: () => true, engineTime: () => null }; } },
    ConspectRtc: { open(o) { sb.rtcOpened = true; return { hooked: () => true, close() {}, wallUs: () => null }; } } });
  const probe = { ctx: () => ({}), rearm() {}, attemptFrames: () => 0, call(f, cb) { cb(null); }, rememberFailure() {}, setRung() {}, setMapper() {}, setResets() {}, latencyFrom() {}, monoUs: () => 1 };
  sb.ConspectProbe = probe; load('ladder.js', sb);
  const L = sb.ConspectLadder;
  const pm = { getPlayerState: () => 'PLAYING', load(r) { loads.push(r); return null; } };
  const lease = { rung: 'moq', url: 'https://h/m', broadcast: 'media', video: { codec: 'avc1.64001F', coded_width: 640, coded_height: 360 }, audio: [{ track: 'a', codec: 'mp4a.40.2', sample_rate: 48000, number_of_channels: 2 }], expires_in_ms: 30000 };
  const master = '#EXT-X-MEDIA:TYPE=AUDIO,NAME="Program",LANGUAGE="en"\n#EXT-X-MEDIA:TYPE=AUDIO,NAME="Commentary",LANGUAGE="de"\n#EXT-X-MEDIA:TYPE=SUBTITLES,NAME="English",LANGUAGE="en"';
  check('textRows lists SUBTITLES renditions', L.textRows(master).length === 1 && L.textRows(master)[0].name === 'English');
  let need = { subtitles: false, audio: 'Commentary' };
  L.begin({ base: 'https://h/cast/t/', master, video: () => ({ currentSrc: '', buffered: { length: 0 } }), playerManager: pm, url: 'u', customData: {}, metadata: {}, need: () => need, reloadHls() {} });
  L.onAnswer({ v: 1, attach: { rung: 'webrtc', whep: 'whep' }, then: [] });
  check('a non-default audio need keeps WebRTC (one audio track) from starting', !sb.rtcOpened);
  check('stop of a sender is never consumed by the ladder', L.consume('finished', 'STOPPED') === false && L.consume('finished', 'CANCELLED') === false);
  check('an HLS error before the swap is HLS\'s (not consumed)', L.consume('error') === false);
  L.stop();
  check('after stop nothing is consumed', L.consume('error') === false && L.consume('finished', 'ERROR') === false);
  check('the probe bounds need.audio and resets.last to 32 characters', (() => {
    const p2 = ctx({ XMLHttpRequest: function () {}, localStorage: null, navigator: { userAgent: 'x' } }); load('probe.js', p2);
    const P2 = p2.ConspectProbe; const long = 'x'.repeat(80);
    return P2.needNow({ need: () => ({ audio: long }) }).audio.length === 32 && P2.boundResets({ soft: 1, hard: 2, last: long }).last.length === 32;
  })());
}


// ---- manual transport lock (setMode): races reviewed on PR 655
{
  const stored = {};
  let pending = null; const loads = []; let hlsReloads = 0;
  const timers = [];
  const sb = ctx({
    setTimeout: (f, ms) => { timers.push({ f, ms }); return timers.length; }, clearTimeout: (id) => { if (timers[id - 1]) timers[id - 1].f = null; },
    localStorage: { getItem: (k) => stored[k] || null, setItem: (k, v) => { stored[k] = v; } },
    cast: { framework: { messages: { Track: function () {}, TrackType: { AUDIO: 'AUDIO' }, MediaInformation: function () {}, StreamType: { LIVE: 'LIVE' }, LoadRequestData: function () {} }, PlaybackConfig: function () {} } },
    ConspectMoq: { open() { return { url: 'blob:x', counts: () => ({ soft: 0, hard: 0, last: null }), close() {}, renew() {}, setAudio: () => true, engineTime: () => null }; } },
    location: { origin: 'https://h' }, MoqVendor: {}, ConspectRtc: { open() { return { hooked: () => true, close() {}, wallUs: () => null }; } } });
  const probe = { ctx: () => ({ firstFrameMs: null }), rearm() {}, attemptFrames: () => 0, call(f, cb) { pending = cb; }, rememberFailure(st, r) { st.setItem('skip:' + r, '1'); },
    forgetFailure(st, r) { delete stored['skip:' + r]; }, setRung() {}, setMapper() {}, setResets() {}, latencyFrom() {}, monoUs: () => 1, readSkip: () => ({}) };
  sb.ConspectProbe = probe; load('ladder.js', sb);
  const L = sb.ConspectLadder;
  const pm = { getPlayerState: () => 'PLAYING', load(r) { loads.push(r); return null; } };
  L.begin({ base: 'https://h/cast/t/', master: '', video: () => ({ currentTime: 0, buffered: { length: 0 } }), playerManager: pm, url: 'u', customData: {}, metadata: {}, need: () => ({ subtitles: false, audio: null }), reloadHls: () => { hlsReloads += 1; } });
  const lease = { rung: 'moq', url: 'https://h/moq/?ticket=x', broadcast: 'media', video: { codec: 'avc1.64001F', coded_width: 640, coded_height: 360 }, audio: [{ track: 'main', codec: 'mp4a.40.2', sample_rate: 48000, number_of_channels: 2 }], expires_in_ms: 300000 };
  let r1 = null; L.setMode('lock', 'moq', (ok) => { r1 = ok; });
  L.setMode('lock', 'hls');
  const late = pending; pending = null;
  stored['skip:moq'] = '1';
  check('lock hls after a pending lock moq: the lock is hls', L.locked() === 'hls', L.locked());
  late({ v: 1, attach: lease, then: [] });
  check('the stale moq answer does not switch away from the hls lock', L.rung() === 'hls' && r1 === false, `${L.rung()} ${r1}`);
  L.setMode('lock', 'moq');
  check('a manual lock forgets that rung\'s failure memory', stored['skip:moq'] === undefined, JSON.stringify(stored));
  const t = timers.filter((x) => x.f && x.ms === 8000).pop(); let calls = 0;
  const L2 = L; let r2 = 'unset'; L2.setMode('lock', 'webrtc', (ok) => { calls += 1; r2 = ok; });
  const guard = timers.filter((x) => x.f && x.ms === 8000).pop();
  guard.f(); const answerAfter = pending; pending = null;
  check('a timed-out request completes once with false and restores the previous lock', calls === 1 && r2 === false && L.locked() === 'moq', `${calls} ${r2} ${L.locked()}`);
  answerAfter({ v: 1, attach: { rung: 'webrtc', whep: 'whep' }, then: [] });
  check('a late answer after the timeout is ignored (no second callback, no rung change)', calls === 1 && L.rung() === 'hls', `${calls} ${L.rung()}`);
  L.stop();
}

// ---- MoQ lease renewal: two sessions read the same track in lockstep, so the successor's keyframe usually arrives
// after the old session appended that very frame. The handover must still happen (else the old lease expires under
// the player) and the new session's duplicates must not count as reordered video.
{
  const sb = ctx(); load('moq.js', sb);
  const P = sb.ConspectMoq.Player.prototype;
  const accepted = []; let softs = 0;
  const p = Object.create(P);
  Object.assign(p, { closed: false, failed: false, lastVTs: null, aTs: null, sessions: [], successor: null });
  p.accept = (kind, ts) => { if (kind === 'video') { if (p.lastVTs !== null && ts <= p.lastVTs) { softs += 1; return; } p.lastVTs = ts; } accepted.push([kind, ts]); };
  p.soft = () => { softs += 1; };
  const closed = [];
  const session = (name) => ({ name, held: [], heldBytes: 0, firstKeyTs: null, close() { closed.push(name); } });
  const a = session('old'); const b = session('new');
  p.active = a; p.successor = b; p.sessions = [a, b];
  const F = 33366; const data = new Uint8Array(10);
  for (let i = 0; i < 30; i += 1) {
    // In lockstep the old session wins every frame by a hair; the successor sees each one just after it.
    p.onFrame(a, 'video', i * F, data, i % 15 === 0);
    if (p.active === a && p.successor === b) { p.onFrame(b, 'video', i * F, data, i % 15 === 0); }
    else { p.onFrame(p.active, 'video', i * F, data, i % 15 === 0); }
  }
  check('a lockstep successor takes over at its first keyframe', p.active === b && p.successor === null && closed.includes('old'), `active=${p.active && p.active.name} closed=${closed}`);
  check('the handover appends every frame exactly once, in order', accepted.length === 30 && accepted.every(([, ts], i) => ts === i * F), JSON.stringify(accepted.slice(0, 5)));
  check('duplicates after the handover are not soft resets', softs === 0, `softs=${softs}`);
}

// ---- HEVC init segment: the writer's AVC layout with hvc1/hvcC box types, record verbatim
{
  const sb = ctx(); load('moq.js', sb);
  const fourcc = (str) => Array.from(str).map((c) => c.charCodeAt(0));
  const box = (type, body) => { const size = 8 + body.length; return [size >>> 24, (size >> 16) & 255, (size >> 8) & 255, size & 255, ...fourcc(type), ...body]; };
  // A record whose bytes spell `avc1` and `avcC`: they must survive untouched.
  const record = [1, 1, 0x60, 0, 0, 0, ...fourcc('avc1'), ...fourcc('avcC')];
  const visual = new Array(78).fill(0);
  const stsd = box('stsd', [0, 0, 0, 0, 0, 0, 0, 1, ...box('avc1', [...visual, ...box('avcC', record)])]);
  const init = new Uint8Array([...box('ftyp', fourcc('isom')), ...box('moov', box('trak', box('mdia', box('minf', box('stbl', stsd)))))]);
  const hevc = sb.ConspectMoq.sampleEntry(init, 'hvc1.1.6.L123.90');
  const text = String.fromCharCode.apply(null, hevc);
  const tail = Array.from(hevc.slice(-record.length));
  check('an hvc1 lease gets hvc1/hvcC sample entry and child box', text.includes('hvc1') && text.includes('hvcC'), text);
  check('the record is copied verbatim even when it spells avc1/avcC', tail.every((b, i) => b === record[i]), JSON.stringify(tail));
  check('an avc1 lease is untouched', sb.ConspectMoq.sampleEntry(init, 'avc1.640028') === init);
  let threw = false;
  try { sb.ConspectMoq.sampleEntry(new Uint8Array(box('moov', box('trak', [1, 2, 3]))), 'hvc1.1.6.L123.90'); } catch (e) { threw = true; }
  check('an unexpected writer layout fails loudly instead of mislabelling', threw);
}

// ---- a renewal before the old session appended any video: the successor's keyframe starts playback at once
{
  const sb = ctx(); load('moq.js', sb);
  const p = Object.create(sb.ConspectMoq.Player.prototype);
  Object.assign(p, { closed: false, failed: false, lastVTs: null, aTs: null, sessions: [], successor: null });
  const accepted = [];
  p.accept = (kind, ts, data, key) => { if (kind === 'video') { if (p.lastVTs === null && !key) { return; } p.lastVTs = ts; } accepted.push([kind, ts]); };
  const closed = [];
  const session = (name) => ({ name, held: [], heldBytes: 0, firstKeyTs: null, close() { closed.push(name); } });
  const a = session('old'); const b = session('new');
  p.active = a; p.successor = b; p.sessions = [a, b];
  const data = new Uint8Array(4);
  p.onFrame(b, 'video', 1000, data, true);
  p.onFrame(p.active, 'video', 34366, data, false);
  check('a successor replaces an old session that never appended video', p.active === b && closed.includes('old'), `active=${p.active && p.active.name}`);
  check('its keyframe and the frame after it are appended', JSON.stringify(accepted) === JSON.stringify([['video', 1000], ['video', 34366]]), JSON.stringify(accepted));
}

console.log(`RESULT ${JSON.stringify({ test: 'ladder-unit', pass: failed === 0, passed, failed: failedNames, parts: [] })}`);
process.exit(failed);
