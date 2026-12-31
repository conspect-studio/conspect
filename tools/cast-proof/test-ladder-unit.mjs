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
  // A MoQ failure is reported with what the player saw (cause, lease codec, its own figures), taken before the
  // player is closed, and steps down to the next rung: the codec is not blamed without evidence.
  {
    const before = calls.length;
    sb.moqOpts = null; sb.rtcOpts = null;
    begin();
    const hevcLease = { ...lease, video: { codec: 'hvc1.1.6.L120.90', coded_width: 1920, coded_height: 1080 } };
    const savedOpen = sb.ConspectMoq.open;
    sb.ConspectMoq.open = (l, opts) => { const p = savedOpen(l, opts); p.snapshot = () => ({ vin: 31, vapp: 30, ct: 1.2, rs: 2, vb: '0.4-1.25' }); return p; };
    L.onAnswer({ v: 1, attach: hevcLease, then: ['webrtc', 'hls'] });
    probe.next.push({ v: 1, attach: { rung: 'webrtc', whep: 'whep' }, then: ['hls'] });
    sb.moqOpts.onFail('stall', 'no frame for 2 s');
    const report = calls[calls.length - 1];
    check('a MoQ stall is reported as MoQ with the codec and the player snapshot', calls.length === before + 1 && report.rung === 'moq' && report.stage === 'stall' && /no frame for 2 s codec=hvc1\.1\.6\.L120\.90 \{"vin":31,"vapp":30,"ct":1\.2,"rs":2,"vb":"0\.4-1\.25"\}/.test(report.detail) && report.detail.length <= 240, JSON.stringify(report));
    check('it steps down to WebRTC', !!sb.rtcOpts);
    L.stop();
    // A failure cause that carries a lease URL never leaks its ticket or the cast token into the report.
    begin();
    sb.ConspectMoq.open = (l, opts) => { const p = savedOpen(l, opts); p.snapshot = () => ({ vin: 1, u: 'https://h/cast/abcdefSECRET/x?ticket=topsecret' }); return p; };
    sb.rtcOpts = null;
    L.onAnswer({ v: 1, attach: hevcLease, then: ['webrtc', 'hls'] });
    probe.next.push({ v: 1, attach: { rung: 'hls' }, then: [] });
    sb.moqOpts.onFail('connect', 'refused https://h/moq/?ticket=abc123&x=1 /cast/zzzzzzTOKEN/ladder');
    const leaked = calls[calls.length - 1].detail;
    check('no ticket or cast token reaches failed.detail', !/topsecret|abc123|SECRET|zzzzzzTOKEN/.test(leaked) && /ticket=/.test(leaked), leaked);
    L.stop();
    sb.ConspectMoq.open = savedOpen;
  }
  // An HEVC lease (the engine chose hvc1 for a receiver that decodes it) is accepted and played, never refused.
  sb.moqOpts = null;
  begin();
  L.onAnswer({ v: 1, attach: { ...lease, video: { codec: 'hvc1.1.6.L120.90', coded_width: 1920, coded_height: 1080 } }, then: ['webrtc', 'hls'] });
  check('an hvc1 lease opens the MoQ player', !!sb.moqOpts);
  L.stop();
  // The engine ends an HEVC session (its rendition stopped following the output's bus) and re-attaches with
  // H.264: the player is rebuilt with a new MediaSource on the same rung, not adopted, and nothing is reported failed.
  {
    sb.moqOpts = null;
    const closedBefore = sb.moqClosed || 0;
    const callsBefore = calls.length;
    const opened = [];
    const savedOpen = sb.ConspectMoq.open;
    sb.ConspectMoq.open = (l, opts) => { opened.push(l.video.codec); const p = savedOpen(l, opts); p.adopt = () => { sb.adopted = true; }; return p; };
    begin();
    L.onAnswer({ v: 1, attach: { ...lease, video: { codec: 'hvc1.1.6.L120.90', coded_width: 1920, coded_height: 1080 } }, then: ['webrtc', 'hls'] });
    probe.next.push({ v: 1, attach: lease, then: ['webrtc', 'hls'] });
    sb.adopted = false;
    sb.moqOpts.onClosed();
    check('a codec change on re-attach rebuilds the player on MoQ', opened.join(',') === 'hvc1.1.6.L120.90,avc1.64001F' && (sb.moqClosed || 0) === closedBefore + 1 && !sb.adopted, opened.join(',') + ' closed=' + ((sb.moqClosed || 0) - closedBefore) + ' adopted=' + sb.adopted);
    check('a codec change is not reported as a failure', calls.length === callsBefore + 1 && !calls[calls.length - 1], JSON.stringify(calls.slice(callsBefore)));
    // The same codec again: the session is adopted, the player kept.
    probe.next.push({ v: 1, attach: lease, then: ['webrtc', 'hls'] });
    sb.moqOpts.onClosed();
    check('the same codec on re-attach adopts the lease', sb.adopted === true && opened.length === 2);
    L.stop();
    sb.ConspectMoq.open = savedOpen;
  }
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

// ---- a slow display (#1020): its timers run late and HLS needs long to start. Every rung must still get its own time
// on the screen, and when both pushed rungs fail, HLS is restored once and stays.
function slowDisplay({ late, hlsPlaysAt, attachAfter = 0 }) {
  let now = 0; let seq = 0; const queue = [];
  const at = (f, ms, every) => { const id = ++seq; queue.push({ id, f, due: now + (ms || 0) + late, every }); return id; };
  const clear = (id) => { const i = queue.findIndex((t) => t.id === id); if (i >= 0) queue.splice(i, 1); };
  const events = []; const frames = { n: 0 }; const hooks = {};
  const sb = ctx({
    setTimeout: (f, ms) => at(f, ms), clearTimeout: clear, setInterval: (f, ms) => at(f, ms, ms), clearInterval: clear,
    performance: { now: () => now, timeOrigin: 0 }, localStorage: { getItem: () => null, setItem() {} }, location: { origin: 'https://h' }, MoqVendor: {},
    cast: { framework: { messages: { Track: function () {}, TrackType: {}, MediaInformation: function () {}, StreamType: {}, LoadRequestData: function () {} } } },
    ConspectMoq: { open: (l, o) => (hooks.moq = o, { url: 'blob:x', counts: () => ({}), close() { events.push(['moq closed', now]); }, engineTime: () => null }) },
    ConspectRtc: { open: (o) => { at(() => o.onTracks(), 200); return { hooked: () => true, close() {}, wallUs: () => null }; } }
  });
  const answers = [{ v: 1, attach: { rung: 'webrtc', whep: 'whep' }, then: ['hls'] }, { v: 1, attach: { rung: 'hls' }, then: [] }];
  sb.ConspectProbe = { ctx: () => ({}), rearm() { frames.n = 0; }, attemptFrames: () => frames.n, countFromHere() { frames.n = 0; }, call(f, cb) { events.push([`${f.rung} ${f.stage}`, now, f.detail]); at(() => cb(answers.shift() || null), 100); }, setRung() {}, setMapper() {}, setResets() {}, latencyFrom() {}, monoUs: () => 1 };
  load('ladder.js', sb);
  const video = { currentSrc: '', currentTime: 0, buffered: { length: 0 } };
  const L = sb.ConspectLadder;
  L.begin({ base: 'https://h/cast/t/', master: '', video: () => video, url: 'https://h/cast/t/master.m3u8', need: () => ({ subtitles: false, audio: null }), reloadHls: () => events.push(['hls restored', now]),
    playerManager: { getPlayerState: () => (now >= hlsPlaysAt ? 'PLAYING' : 'BUFFERING'), load(r) { events.push([`swap ${r.media.contentUrl.startsWith('blob:') ? 'moq' : 'webrtc'}`, now]); const src = r.media.contentUrl; if (attachAfter !== null) at(() => { video.currentSrc = src; events.push([`attached ${src.startsWith('blob:') ? 'moq' : 'webrtc'}`, now]); }, attachAfter); return null; } } });
  const run = (until) => { for (;;) { const next = queue.filter((t) => t.due <= until).sort((a, b) => a.due - b.due || a.id - b.id)[0]; if (!next) break; now = next.due; if (next.every) next.due = now + next.every + late; else clear(next.id); next.f(); } now = until; };
  const lease = { rung: 'moq', url: 'https://h/moq/', broadcast: 'media', video: { codec: 'avc1.64001F', coded_width: 1280, coded_height: 720 }, audio: [], expires_in_ms: 60000 };
  L.onAnswer({ v: 1, attach: lease, then: ['webrtc', 'hls'] });
  return { L, run, events, frames, hooks, when: (n) => (events.find((e) => e[0] === n) || [])[1], detail: (n) => (events.find((e) => e[0] === n) || [])[2] };
}
{
  const slow = slowDisplay({ late: 20, hlsPlaysAt: Infinity });
  slow.run(20000);
  const { when, events } = slow; const seen = JSON.stringify(events);
  check('slow display: MoQ is put on the screen before it can fail', when('swap moq') !== undefined && when('swap moq') < when('moq first-frame'), seen);
  check('slow display: MoQ gets 3 s on the screen', when('moq first-frame') - when('swap moq') >= 3000, seen);
  check('slow display: WebRTC is put on the screen and gets 3 s too', when('webrtc first-frame') - when('swap webrtc') >= 3000, seen);
  check('slow display: the report tells when the rung reached the screen', /on screen after \d+ ms/.test(slow.detail('moq first-frame')), slow.detail('moq first-frame'));
  check('both pushed rungs fail: HLS is restored once and is never replaced again', events.filter((e) => e[0] === 'hls restored').length === 1 && events[events.length - 1][0] === 'hls restored' && slow.L.rung() === 'hls', seen);
  // CAF holds the old item while it cancels a load in flight (seen with the real SDK behind a slow HLS start).
  const held = slowDisplay({ late: 20, hlsPlaysAt: Infinity, attachAfter: 2800 });
  held.run(5250); const early = held.L.consume('finished', 'END_OF_STREAM') && held.when('attached moq') === undefined && 5250 - held.when('swap moq') > 2500; held.run(20000);
  check('slow attachment: the replaced item ending is not the new rung failing', early === true, JSON.stringify(held.events));
  check('slow attachment: MoQ gets 3 s from the attachment', held.when('moq first-frame') - held.when('attached moq') >= 3000, JSON.stringify(held.events));
  const left = slowDisplay({ late: 20, hlsPlaysAt: Infinity, attachAfter: 2800 });
  left.run(3500); left.L.setMode('lock', 'hls'); left.run(8500);
  check('HLS chosen before the attachment: its later errors reach the page again', left.when('swap moq') < 3500 && left.L.rung() === 'hls' && left.L.consume('error') === false, JSON.stringify(left.events));
  const never = slowDisplay({ late: 20, hlsPlaysAt: Infinity, attachAfter: null });
  never.run(30000);
  check('a picture that is never attached is given up after 5 s, and HLS comes back', never.when('moq first-frame') - never.when('swap moq') >= 5000 && never.when('moq first-frame') - never.when('swap moq') < 5500 && never.when('hls restored') < 25000, JSON.stringify(never.events));
  check('... within the 30 s the engine gives a start', when('hls restored') < 15000, seen);
  check('slow display: WebRTC does not wait again behind a closed MoQ picture', when('swap webrtc') - when('moq first-frame') < 1000, seen);
  const reset = slowDisplay({ late: 20, hlsPlaysAt: Infinity });
  reset.run(500); reset.hooks.moq.onHard(); reset.run(3000);
  check('a hard reset during the wait loads once, not again when the old wait ends', reset.events.filter((e) => e[0] === 'swap moq').length === 1, JSON.stringify(reset.events));
  const good = slowDisplay({ late: 20, hlsPlaysAt: Infinity });
  good.run(4000); good.frames.n = 1; good.run(20000);
  check('slow display: a MoQ frame within its 3 s keeps MoQ', good.L.rung() === 'moq' && good.when('moq first-frame') === undefined, JSON.stringify(good.events));
}

// ---- pre-roll: while the element has not opened the MediaSource, the player keeps the newest keyframe and what follows
{
  const sb = ctx(); load('moq.js', sb);
  const F = 33366; const kept = [];
  sb.MoqVendor = { encodeDataSegment: (o) => { kept.push(o); return new Uint8Array(10); } };
  const M = sb.ConspectMoq;
  const p = Object.create(M.Player.prototype);
  Object.assign(p, { closed: false, failed: false, needKey: true, B: null, lastVTs: null, aTs: null, aNext: null, aq: [], audioFloor: null, seq: 0, ready: true, lease: { audio: [] }, opts: {}, soft_n: [], hard_n: [], softTotal: 0, hardTotal: 0, at: null });
  p.vt = new M.Track('video', 'video/mp4', new Uint8Array(1), p);
  for (let i = 0; i < 100; i += 1) p.accept('video', i * F, new Uint8Array(4), i % 60 === 0);
  check('pre-roll holds the newest group from its keyframe', p.vt.queue.length === 40 && p.vt.firstTs === 60 * F && p.needKey === false, `${p.vt.queue.length} ${p.vt.firstTs / F}`);
  check('pre-roll replacement is not a reset', p.softTotal === 0 && p.hardTotal === 0);
  for (let i = 100; i < 400; i += 1) p.accept('video', i * F, new Uint8Array(4), false);
  check('pre-roll stays bounded without a keyframe', p.vt.queue.length <= 120, String(p.vt.queue.length));
}

// ---- the first-frame figure belongs to the picture on the screen: HLS restored after MoQ has none until it shows one
{
  let frame = null; let now = 1000;
  const video = { paused: false, readyState: 4, currentTime: 0, srcObject: null, currentSrc: 'https://h/a', buffered: { length: 0 }, requestVideoFrameCallback(f) { frame = f; return 1; }, getVideoPlaybackQuality: () => ({ totalVideoFrames: 0, droppedVideoFrames: 0 }) };
  const sb = ctx({ performance: { now: () => now, timeOrigin: 0 }, navigator: { userAgent: 'x' }, XMLHttpRequest: function () { return { open() {}, setRequestHeader() {}, send() {} }; } });
  load('probe.js', sb); const P = sb.ConspectProbe;
  P.start({ base: 'https://h/cast/t/', master: '', video: () => video, playerManager: { getShakaPlayer: () => null }, storage: null });
  const show = (ms) => { now += ms; const f = frame; f(now, { mediaTime: 0, expectedDisplayTime: now }); };
  const figure = () => P.transport().first_frame_ms;
  show(500); check('first frame: HLS counts from the LOAD', figure() === 500, String(figure()));
  P.rearm(); P.holdFirstFrame(); video.currentSrc = 'blob:moq'; show(100); P.ctx().firstFrameMs = 1200; P.setRung('moq');
  P.rearm(); P.restartFirstFrame(); P.setRung('hls');
  check('first frame: none for a restored HLS that shows nothing', figure() === null, String(figure()));
  show(50); check('first frame: a late frame of the old picture does not count', figure() === null, String(figure()));
  video.currentSrc = 'https://h/b'; show(700);
  check('first frame: the restored HLS gets its own figure', figure() === 750, String(figure()));
}

// ---- ladder.js with the real probe.js: the replaced picture stays on the screen for a while, its frames count for nobody
function realProbe({ oldStays, newShowsAfter, callbacks = true }) {
  let now = 1000; let seq = 0; const queue = []; const swaps = []; const failures = []; let frame = null; let moq = null; let urls = 0; let hls = 0;
  const at = (f, ms, every) => { const id = ++seq; queue.push({ id, f, due: now + (ms || 0), every }); return id; };
  const clear = (id) => { const i = queue.findIndex((t) => t.id === id); if (i >= 0) queue.splice(i, 1); };
  const video = { paused: false, readyState: 4, currentTime: 0, srcObject: null, currentSrc: 'blob:hls-0', buffered: { length: 0 }, shows: true, count: 0, requestVideoFrameCallback(f) { frame = f; return 1; }, getVideoPlaybackQuality: () => ({ totalVideoFrames: video.count, droppedVideoFrames: 0 }) };
  const replace = (src) => { swaps.push([src, now]); at(() => { video.currentSrc = src; video.shows = false; if (newShowsAfter !== null) at(() => { if (video.currentSrc === src) video.shows = true; }, newShowsAfter); }, oldStays); };
  const sb = ctx({
    setTimeout: (f, ms) => at(f, ms), clearTimeout: clear, setInterval: (f, ms) => at(f, ms, ms), clearInterval: clear,
    performance: { now: () => now, timeOrigin: 0 }, navigator: { userAgent: 'x' }, localStorage: null, location: { origin: 'https://h' }, MoqVendor: {}, ConspectRtc: {},
    XMLHttpRequest: function () { return { open() {}, setRequestHeader() {}, send() {} }; },
    cast: { framework: { messages: { Track: function () {}, TrackType: {}, MediaInformation: function () {}, StreamType: {}, LoadRequestData: function () {} } } },
    ConspectMoq: { open: (l, o) => { moq = { url: `blob:moq-${++urls}`, counts: () => ({}), close() {}, engineTime: () => null, renew() {}, adopt() {} }; moq.opts = o; return moq; } }
  });
  load('probe.js', sb); load('ladder.js', sb); const P = sb.ConspectProbe; const L = sb.ConspectLadder;
  const call = P.call; P.call = (f, cb) => { if (f) failures.push([f.rung, f.stage, now]); return call(f, cb); };
  const pm = { getPlayerState: () => 'PLAYING', getShakaPlayer: () => null, load(r) { replace(r.media.contentUrl); return null; } };
  P.start({ base: 'https://h/cast/t/', master: '', video: () => video, playerManager: pm, storage: null });
  L.begin({ base: 'https://h/cast/t/', master: '', video: () => video, playerManager: pm, url: 'https://h/cast/t/master.m3u8', need: () => ({ subtitles: false, audio: null }), reloadHls: () => replace(`blob:hls-${++hls}`) });
  at(() => { if (video.shows) video.count += 1; if (video.shows && frame && (callbacks || video.currentSrc === 'blob:hls-0')) { const f = frame; f(now, { mediaTime: 0, expectedDisplayTime: now }); } }, 10, 10);
  const run = (ms) => { const until = now + ms; for (;;) { const next = queue.filter((t) => t.due <= until).sort((a, b) => a.due - b.due || a.id - b.id)[0]; if (!next) break; now = next.due; if (next.every) next.due = now + next.every; else clear(next.id); next.f(); } now = until; };
  const lease = (codec) => ({ rung: 'moq', url: 'https://h/moq/', broadcast: 'media', video: { codec, coded_width: 1280, coded_height: 720 }, audio: [], expires_in_ms: 600000 });
  run(500); P.ctx().caps = { wt: true, mse: true, rtc: true };      // this fake browser has no WebTransport to detect
  L.onAnswer({ v: 1, attach: lease('avc1.64001F'), then: ['hls'] });
  return { L, P, run, swaps, failures, video, slow: (o, n) => { oldStays = o; newShowsAfter = n; }, moq: () => moq, transport: () => P.transport() };
}
{
  for (const oldStays of [0, 20, 150, 900]) {
    const none = realProbe({ oldStays, newShowsAfter: null });
    none.run(7900);
    check(`a picture that never appears is not a first frame (old one stays ${oldStays} ms)`, none.L.history().length === 0 && none.failures.length === 0, JSON.stringify([none.L.history(), none.failures]));
    none.run(oldStays + 600);
    const waited = none.failures.length === 1 ? none.failures[0][2] - none.swaps[0][1] - oldStays : -1;
    check(`... and fails 8 s after it is attached (${oldStays} ms)`, none.failures.length === 1 && none.failures[0][1] === 'first-frame' && waited >= 8000 && waited < 8400, JSON.stringify(none.failures));
  }
  const good = realProbe({ oldStays: 150, newShowsAfter: 400 });
  good.run(1500);
  const t = good.transport();
  check('the new picture\'s own frame is the first frame', t.rung === 'moq' && t.first_frame_ms >= 550 && t.first_frame_ms <= 700, JSON.stringify(t));
  // Firmware that stops the frame callbacks at the swap: the decoder's own count keeps a healthy picture.
  const silent = realProbe({ oldStays: 150, newShowsAfter: 400, callbacks: false });
  silent.run(5000);
  check('no frame callbacks, decoder presenting: the picture is kept', silent.failures.length === 0 && silent.transport().rung === 'moq' && silent.transport().first_frame_ms > 550 && silent.transport().first_frame_ms <= 1100, JSON.stringify([silent.failures, silent.transport()]));
  const silentNone = realProbe({ oldStays: 900, newShowsAfter: null, callbacks: false });
  silentNone.run(9500);
  check('... and frames of the old picture in that count are not the new one', silentNone.L.history().length === 0 && silentNone.failures.length === 1 && silentNone.failures[0][1] === 'first-frame', JSON.stringify([silentNone.L.history(), silentNone.failures]));
  // The decoder count can be sampled before the first callback of a picture: its latency is still measured.
  {
    const p = realProbe({ oldStays: 0, newShowsAfter: null }); const r = p.P.ctx();
    r.firstFrameUs = null; r.firstFrameMs = null; r.frames = 0; r.frameHeld = false; r.leaving = null; r.countBase = null; r.latency.reset(null);
    p.video.shows = false; p.video.count += 1; p.run(260); p.video.count += 3; p.run(260);
    check('a first frame proven by the decoder count starts the latency windows', r.firstFrameUs !== null && r.latency.startUs !== null, JSON.stringify([r.firstFrameUs, r.latency.startUs]));
  }
  // A hard reset after MoQ played: the slow new picture gets its own deadline, not the old one's stall rule.
  const later = realProbe({ oldStays: 0, newShowsAfter: 100 });
  later.run(2000); later.slow(150, 2700); later.moq().url = 'blob:moq-reset'; later.moq().opts.onHard(); later.run(4000);
  check('a slow picture after a hard reset is not a stall', later.failures.length === 0 && later.L.rung() === 'moq', JSON.stringify(later.failures));
  const early = realProbe({ oldStays: 150, newShowsAfter: 400 });
  early.run(200); early.moq().url = 'blob:moq-reset'; early.moq().opts.onHard(); early.run(1500);
  check('a hard reset before any frame still gets a figure', early.transport().rung === 'moq' && early.transport().first_frame_ms > 0, JSON.stringify(early.transport()));
}

// ---- pre-roll with audio: an overflow drops both tracks, so the next keyframe is kept
{
  const sb = ctx(); load('moq.js', sb);
  sb.MoqVendor = { encodeDataSegment: () => new Uint8Array(10) };
  const M = sb.ConspectMoq; const F = 33366; const A = 21333;
  const p = Object.create(M.Player.prototype);
  Object.assign(p, { closed: false, failed: false, needKey: true, B: null, lastVTs: null, aTs: null, aNext: null, aq: [], audioFloor: null, audioIndex: 0, seq: 0, ready: true, lease: { audio: [{ sample_rate: 48000 }] }, opts: {}, soft_n: [], hard_n: [], softTotal: 0, hardTotal: 0 });
  p.vt = new M.Track('video', 'video/mp4', new Uint8Array(1), p); p.at = new M.Track('audio', 'audio/mp4', new Uint8Array(1), p);
  let a = 0;
  for (let i = 0; i < 120; i += 1) { p.accept('video', i * F, new Uint8Array(4), i % 90 === 0); for (; a * A <= i * F; a += 1) p.accept('audio', a * A, new Uint8Array(4), true); }
  check('pre-roll with a 3 s keyframe interval holds the second group with its audio', p.needKey === false && p.vt.firstTs === 90 * F && p.vt.queue.length === 30 && p.at.firstTs >= 90 * F - 2 * A && p.at.queue.length > 20, `${p.needKey} ${p.vt.firstTs / F} ${p.vt.queue.length} ${p.at.firstTs} ${p.at.queue.length}`);
}

// ---- an audio track change on MoQ keeps the MediaSource and its SourceBuffers (Cast firmware refuses
// addSourceBuffer on a playing MediaSource: every change was a full reload, "audio switch attach").
{
  const sb = ctx(); load('moq.js', sb);
  const ops = [];
  const fakeSb = (kind) => ({ kind, updating: false, buffered: { length: 0 }, mode: 'segments',
    appendBuffer(b) { ops.push([kind, 'append', b.length]); },
    changeType(t) { ops.push([kind, 'changeType', t]); }, addEventListener() {}, remove() {} });
  const audioSb = fakeSb('audio');
  const ms = { readyState: 'open', removeSourceBuffer() { ops.push(['ms', 'remove']); }, addSourceBuffer() { ops.push(['ms', 'add']); return fakeSb('x'); } };
  const p = Object.create(sb.ConspectMoq.Player.prototype);
  let hard = null;
  Object.assign(p, { closed: false, failed: false, ms, sessions: [], lastVTs: 5000000, audioIndex: 0,
    lease: { audio: [{ track: 'main', codec: 'mp4a.40.2', sample_rate: 48000 }, { track: 'au-abc', codec: 'mp4a.40.2', sample_rate: 48000 }, { track: 'opus', codec: 'opus', sample_rate: 48000 }] },
    aInits: [{ mime: 'audio/mp4; codecs="mp4a.40.2"', init: new Uint8Array(11) }, { mime: 'audio/mp4; codecs="mp4a.40.2"', init: new Uint8Array(12) }, { mime: 'audio/mp4; codecs="opus"', init: new Uint8Array(13) }] });
  p.hard = (cause) => { hard = cause; };
  const T = sb.ConspectMoq.Track || null;
  check('moq.js exposes Track for the test', T !== null);
  if (T) {
    p.at = new T('audio', 'audio/mp4; codecs="mp4a.40.2"', new Uint8Array(11), p);
    p.at.sb = audioSb; p.at.queue = [new Uint8Array(3)]; p.at.bytes = 3;
    p.aTs = 4990000; p.aNext = 5011333; p.aq = [{ ts: 5000000, data: new Uint8Array(5) }];
    const laid = [];
    p.layAudio = (f) => { laid.push(f.ts); p.aTs = f.ts; };
    check('setAudio answers handled', p.setAudio(1) === true);
    check('same codec: no SourceBuffer is removed or added, nothing reset', !ops.some(([k]) => k === 'ms') && hard === null, JSON.stringify(ops) + ' ' + hard);
    check('the old track\'s reorder window is laid down before the switch', JSON.stringify(laid) === '[5000000]' && p.aq.length === 0, JSON.stringify(laid));
    check('queued old audio is appended first, then the new init, on the same SourceBuffer', ops.length === 1 && ops[0][1] === 'append' && ops[0][2] === 3 + 12, JSON.stringify(ops));
    check('the audio timeline continues (aTs/aNext kept: no gap, no overlap)', p.aTs === 5000000 && p.aNext === 5011333, `${p.aTs} ${p.aNext}`);
    // A codec change behind queued audio: the old-codec bytes go first, then changeType, then the new init.
    ops.length = 0; p.at.inflight = new Uint8Array(1); p.at.queue = [new Uint8Array(4)]; p.at.bytes = 4;
    check('a codec change switches type in place, after the queued old-codec audio', p.setAudio(2) === true && ops.length === 0 && hard === null, JSON.stringify(ops));
    p.at.inflight = null; p.at.pump();
    p.at.inflight = null; p.at.pump();
    check('... old audio, then changeType, then the new init', JSON.stringify(ops) === JSON.stringify([['audio', 'append', 4], ['audio', 'changeType', 'audio/mp4; codecs="opus"'], ['audio', 'append', 13]]), JSON.stringify(ops));
    // Review CR1: new-codec media arriving while the old codec drains (including a quota retry) waits behind it.
    ops.length = 0; p.at.inflight = null; p.at.queue = []; p.at.bytes = 0; p.at.mime = 'audio/mp4; codecs="opus"';
    p.at.inflight = new Uint8Array(1); p.at.queue = [new Uint8Array(6)]; p.at.bytes = 6;
    p.audioIndex = 2; p.setAudio(1);                 // opus -> aac behind queued opus audio
    p.at.push(new Uint8Array(21), 1); p.at.push(new Uint8Array(22), 2);   // new aac media arrives early
    p.at.retry = new Uint8Array(7);                  // and a quota retry of old audio is pending
    p.at.inflight = null; p.at.pump();               // the retry goes first
    p.at.inflight = null; p.at.pump();               // then the queued old audio
    p.at.inflight = null; p.at.pump();               // then changeType + new init + the waiting media
    check('new-codec media never appends before changeType (queue, retry and early frames)', JSON.stringify(ops) === JSON.stringify([['audio', 'append', 7], ['audio', 'append', 6], ['audio', 'changeType', 'audio/mp4; codecs="mp4a.40.2"'], ['audio', 'append', 12 + 21 + 22]]), JSON.stringify(ops));
    ops.length = 0; p.at.inflight = null; p.at.queue = []; p.at.bytes = 0; delete audioSb.changeType;
    p.setAudio(2);                                   // aac -> opus with no changeType
    check('a codec change without changeType resets (the only case that reloads)', /changeType/.test(String(hard)), String(hard));
  }
}

// ---- allow a cold WebTransport plus SETUP to complete after 2 seconds
{
  const sb = ctx();
  let elapsed = 0, deadline, onTimeout, resolve;
  const results = [];
  Object.assign(sb, { URL, setTimeout(fn, ms) { deadline = elapsed + ms; onTimeout = fn; return 1; }, clearTimeout() { onTimeout = null; },
    MoqVendor: { Origin: { Producer: function () {} }, Connection: { connect: () => new Promise((r) => { resolve = r; }) } } });
  load('moq.js', sb);
  const session = Object.assign(Object.create(sb.ConspectMoq.Session.prototype), { closed: false, lease: { url: 'https://test.invalid/moq' } });
  session.open((error) => results.push(error));
  elapsed = 2500;
  if (onTimeout && elapsed >= deadline) onTimeout();
  resolve({ closed: new Promise(() => {}) });
  await Promise.resolve();
  check('a cold MoQ handshake can finish after 2.5s', JSON.stringify(results) === '[null]', JSON.stringify(results));
}

// ---- after an audio track change, reads of the old subscription that already resolved never deliver
{
  const sb = ctx();
  // Timestamps encode the track: a0 frames are 1000.., a1 frames are 9000..
  sb.MoqVendor = { Varint: { decode: (b) => [Number(b[0]) * 1000, b.slice(1)] } };
  load('moq.js', sb);
  const delivered = [];
  const player = { onFrame: (s, kind, ts) => delivered.push(ts), hard() {}, sessionClosed() {} };
  check('moq.js exposes Session for the test', !!sb.ConspectMoq.Session);
  if (sb.ConspectMoq.Session) {
    const s = Object.create(sb.ConspectMoq.Session.prototype);
    Object.assign(s, { player, closed: false, lease: { audio: [{ track: 'a0' }, { track: 'a1' }] } });
    let release; const gate = new Promise((r) => { release = r; });
    const base = { a0: 1, a1: 9 };
    const track = (name) => ({ subscribe: () => {
      let groups = 0;
      const sub = { name, close() { sub.closed = true; },
        recvGroup: () => Promise.resolve(groups++ < 2 ? (() => { let i = 0; return { readFrame: () => gate.then(() => (i < 2 ? { payload: new Uint8Array([base[name] + i++, 7]) } : null)) }; })() : null) };
      return sub;
    } });
    s.readTrack('audio', track('a0'));
    s.req = { active: { peek: () => ({ track: (n) => track(n) }) } };
    await new Promise((r) => setTimeout(r, 0));   // a0's first group is resolved, its frame read is pending
    s.setAudio(1);
    release();
    await new Promise((r) => setTimeout(r, 20));
    check('no frame of the old track is delivered after the switch', delivered.every((ts) => ts >= 9000), JSON.stringify(delivered));
    check('the new track is delivered', delivered.filter((ts) => ts >= 9000).length === 4, JSON.stringify(delivered));
  }
}

// ---- review CR2: a switch during a lease renewal drops the successor's held frames of the old audio track
{
  const sb = ctx(); load('moq.js', sb);
  const p = Object.create(sb.ConspectMoq.Player.prototype);
  const switched = [];
  const succ = { closed: false, lease: {}, held: [{ kind: 'video', ts: 1, data: new Uint8Array(5) }, { kind: 'audio', ts: 2, data: new Uint8Array(3) }, { kind: 'video', ts: 3, data: new Uint8Array(4) }], heldBytes: 12, setAudio(i) { switched.push(i); } };
  Object.assign(p, { closed: false, failed: false, audioIndex: 0, aq: [], lastVTs: 1, sessions: [succ], at: null,
    lease: { audio: [{ track: 'a0' }, { track: 'a1' }] }, aInits: [{ mime: 'm', init: new Uint8Array(1) }, { mime: 'm', init: new Uint8Array(1) }] });
  p.setAudio(1);
  check('the successor keeps its held video and drops its held old audio', JSON.stringify(succ.held.map((h) => h.kind + h.ts)) === '["video1","video3"]' && succ.heldBytes === 9 && JSON.stringify(switched) === '[1]', JSON.stringify(succ));
}

// ---- review: rapid switches while a codec change drains; held media is bounded like any pending queue
{
  const sb = ctx(); load('moq.js', sb);
  const T = sb.ConspectMoq.Track;
  const mk = () => {
    const ops = []; let hard = null;
    const p = { ms: { readyState: 'open' }, hard: (c) => { hard = c; }, soft() {}, currentTime: () => 0 };
    const t = new T('audio', 'A', new Uint8Array(1), p);
    t.sb = { updating: false, buffered: { length: 0 }, appendBuffer: (b) => ops.push(['append', b.length]), changeType: (m) => ops.push(['ct', m]), addEventListener() {}, remove() {} };
    return { t, ops, hard: () => hard };
  };
  // A -> B (codec change behind queued A audio) -> C (same mime as B): C's init must not append before changeType(B).
  {
    const { t, ops } = mk();
    t.inflight = new Uint8Array(1); t.queue = [new Uint8Array(6)]; t.bytes = 6;
    t.reinit(new Uint8Array(12), 'B');
    t.push(new Uint8Array(21), 1);                    // B media, superseded by the next switch
    t.reinit(new Uint8Array(13), 'B');                // C: same codec string as B
    t.push(new Uint8Array(31), 2);                    // C media
    for (let i = 0; i < 3; i++) { t.inflight = null; t.pump(); }
    check('A->B->C: old audio, then one changeType, then C init + C media only', JSON.stringify(ops) === JSON.stringify([['append', 6], ['ct', 'B'], ['append', 13 + 31]]), JSON.stringify(ops));
  }
  // A -> B -> A (back to the old codec while it drains): the transition retargets to A's init (changeType to A is harmless).
  {
    const { t, ops } = mk();
    t.inflight = new Uint8Array(1); t.queue = [new Uint8Array(6)]; t.bytes = 6;
    t.reinit(new Uint8Array(12), 'B');
    t.reinit(new Uint8Array(14), 'A');
    t.push(new Uint8Array(41), 3);
    for (let i = 0; i < 3; i++) { t.inflight = null; t.pump(); }
    check('A->B->A: old audio, then the latest init and media, never B', JSON.stringify(ops) === JSON.stringify([['append', 6], ['ct', 'A'], ['append', 14 + 41]]), JSON.stringify(ops));
  }
  // Held media is bounded by bytes, not only by count.
  {
    const { t, hard } = mk();
    t.inflight = new Uint8Array(1); t.queue = [new Uint8Array(6)]; t.bytes = 6;
    t.reinit(new Uint8Array(12), 'B');
    t.push(new Uint8Array(3 * 1024 * 1024), 1);
    const early = hard();
    t.push(new Uint8Array(2 * 1024 * 1024), 2);
    check('held media over the pending byte bound resets, not grows', early === null && /did not drain/.test(String(hard())), String(hard()));
  }
}

// ---- review: the old track's reorder window is laid at the OLD rate; held media is bounded by span too
{
  const sb = ctx(); sb.MoqVendor = { encodeDataSegment: (o) => ({ length: 1, dur: o.duration }) }; load('moq.js', sb);
  const p = Object.create(sb.ConspectMoq.Player.prototype);
  const durs = [];
  Object.assign(p, { closed: false, failed: false, audioIndex: 0, sessions: [], lastVTs: 2000000, B: 0, seq: 0, aTs: null, aNext: null,
    aq: [{ ts: 1000000, data: new Uint8Array(2) }, { ts: 1023220, data: new Uint8Array(2) }],
    lease: { audio: [{ track: 'a44', codec: 'mp4a.40.2', sample_rate: 44100 }, { track: 'a48', codec: 'mp4a.40.2', sample_rate: 48000 }] },
    aInits: [{ mime: 'm', init: new Uint8Array(1) }, { mime: 'm', init: new Uint8Array(1) }] });
  p.at = { push: (seg) => durs.push(seg.dur), sb: null, dropPending() {}, init: null, mime: 'm' };
  p.setAudio(1);
  check('the old reorder window is laid at the old track\'s rate (44.1 kHz: 23219 us frames)', JSON.stringify(durs) === '[23219,23220]' && p.audioIndex === 1, JSON.stringify(durs));
  const T = sb.ConspectMoq.Track; let hard = null;
  const t = new T('audio', 'A', new Uint8Array(1), { ms: { readyState: 'open' }, hard: (c) => { hard = c; }, soft() {}, currentTime: () => 0 });
  t.sb = { updating: false, buffered: { length: 0 }, appendBuffer() {}, changeType() {}, addEventListener() {}, remove() {} };
  t.inflight = new Uint8Array(1); t.queue = [new Uint8Array(6)]; t.bytes = 6;
  t.reinit(new Uint8Array(12), 'B');
  t.push(new Uint8Array(10), 0); t.push(new Uint8Array(10), 900000);
  const early = hard;
  t.push(new Uint8Array(10), 1200000);
  check('held media spanning more than 1 s resets, not grows', early === null && /did not drain/.test(String(hard)), String(hard));
}

// ---- a codec change without changeType resets, and the sessions still move to the new audio track
{
  const sb = ctx(); load('moq.js', sb);
  const p = Object.create(sb.ConspectMoq.Player.prototype);
  const switched = []; let hard = null;
  const active = { closed: false, lease: {}, held: [{ kind: 'audio', ts: 1, data: new Uint8Array(2) }, { kind: 'video', ts: 2, data: new Uint8Array(3) }], heldBytes: 5, setAudio(i) { switched.push(['active', i]); } };
  const succ = { closed: false, lease: {}, held: [], heldBytes: 0, setAudio(i) { switched.push(['succ', i]); } };
  const audioSb = { updating: false, buffered: { length: 0 }, appendBuffer() {}, addEventListener() {}, remove() {} };   // no changeType
  Object.assign(p, { closed: false, failed: false, audioIndex: 0, aq: [], lastVTs: 1, sessions: [active, succ], ms: { readyState: 'open' },
    lease: { audio: [{ track: 'aac', codec: 'mp4a.40.2' }, { track: 'opus', codec: 'opus' }] },
    aInits: [{ mime: 'audio/mp4; codecs="mp4a.40.2"', init: new Uint8Array(1) }, { mime: 'audio/mp4; codecs="opus"', init: new Uint8Array(2) }] });
  p.hard = (c) => { hard = c; };
  p.at = new sb.ConspectMoq.Track('audio', 'audio/mp4; codecs="mp4a.40.2"', new Uint8Array(1), p); p.at.sb = audioSb;
  p.setAudio(1);
  check('no changeType: a reset with the new track selected', /changeType/.test(String(hard)) && p.audioIndex === 1, `${hard} ${p.audioIndex}`);
  check('... and every session moves to the new audio track', JSON.stringify(switched) === '[["active",1],["succ",1]]', JSON.stringify(switched));
  check('... with held old audio dropped and video kept', active.held.length === 1 && active.held[0].kind === 'video' && active.heldBytes === 3, JSON.stringify(active.held));
}

// ---- the same switch over the reset budget (real hard(), real close()): the rung fails and every session, with the
// subscription it was just moved to, is closed; no new MediaSource is made and nothing is delivered afterwards.
{
  const sb = ctx(); load('moq.js', sb);
  const p = Object.create(sb.ConspectMoq.Player.prototype);
  const S = sb.ConspectMoq.Session.prototype;
  let made = 0; const fails = []; const closedConns = [];
  const mk = (name) => { const s = Object.create(S); Object.assign(s, { player: p, closed: false, lease: { audio: [] }, held: [], heldBytes: 0, abort: null, origin: null, conn: { close() { closedConns.push(name); } }, req: { active: { peek: () => null } } }); return s; };
  const a = mk('active'); const b = mk('successor');
  const t0 = Date.now();
  Object.assign(p, { closed: false, failed: false, audioIndex: 0, aq: [], lastVTs: 1, sessions: [a, b], active: a, successor: b, ms: { readyState: 'open' }, hardTotal: 3, hard_n: [t0, t0, t0],
    lease: { audio: [{ track: 'aac', codec: 'mp4a.40.2' }, { track: 'opus', codec: 'opus' }] },
    aInits: [{ mime: 'audio/mp4; codecs="mp4a.40.2"', init: new Uint8Array(1) }, { mime: 'audio/mp4; codecs="opus"', init: new Uint8Array(2) }],
    opts: { onFail: (stage, why) => { fails.push(stage + ': ' + why); p.close(); }, onHard() { made += 100; } } });
  p.newMediaSource = () => { made += 1; };
  p.vt = { clearTimer() {} };
  p.at = new sb.ConspectMoq.Track('audio', 'audio/mp4; codecs="mp4a.40.2"', new Uint8Array(1), p);
  p.at.sb = { updating: false, buffered: { length: 0 }, appendBuffer() {}, addEventListener() {}, remove() {} };
  p.setAudio(1);
  check('over the reset budget the switch fails the rung once, with no new MediaSource', fails.length === 1 && /hard resets/.test(fails[0]) && made === 0, JSON.stringify({ fails, made }));
  check('... and every session is closed with it', a.closed && b.closed && closedConns.length === 2 && p.sessions.length === 0, JSON.stringify({ a: a.closed, b: b.closed, closedConns }));
}

console.log(`RESULT ${JSON.stringify({ test: 'ladder-unit', pass: failed === 0, passed, failed: failedNames, parts: [] })}`);
process.exit(failed);
