// Test 5 (#418): audio and subtitle tracks through the REAL CAF receiver SDK + our receiver app + the fake platform.
// Self-contained: its own harness server (HTTPS, CSP) and its own stream (gen-tracks-stream.mjs: video, AAC
// "Program"/en 440 Hz + "Commentary"/de 880 Hz, WebVTT "Captions"/en with one known cue per 2 s segment).
//   node test-receiver-tracks.mjs [--cases a,b,c,d,e,f] [--offset 100000] [--size 1280x720]
//  a  MEDIA_STATUS lists 2 AUDIO + 1 TEXT track with the manifest's names/languages; Program active, text off
//  b  EDIT_TRACKS_INFO [Commentary, Captions]: the active Shaka variant's audio becomes de, no BUFFERING > 1 s and
//     the picture keeps moving (no stall > 1 s); the text track is shown and the expected cue is active at the
//     right media time (+-0.5 s); the report carries tracks with the new active flags
//  c  LOAD with customData.audioLanguage 'de' starts on Commentary (and text stays off)
//  d  after an EDIT_TRACKS_INFO choice a forced self-reload (the receiver's own retry path) keeps the choice
//  e  LOAD with activeTrackIds (ids from a previous MEDIA_STATUS, with media.tracks as a sender sends them) is
//     honoured; a sender text track URL is never fetched; unknown ids in EDIT_TRACKS_INFO are ignored
//  g  on-TV remote panel (P1): synthetic key events (DOM keys and Android TV keyCodes) open the panel, it lists the
//     manifest's audio + subtitles (with Off), selecting applies through CAF and reaches the report, Back closes it,
//     it auto-hides, and no key opens it before a load
//  f  customData.textLanguage 'en' starts with subtitles on; textLanguage null keeps them off
// --offset: the media timeline (tfdt) starts there; the default 100000 s is past the 33-bit MPEG-TS wrap at
// 95443.7 s, as an engine that has run for a day (cue timing then proves the X-TIMESTAMP-MAP mapping).
import path from 'node:path';
import { spawn, execFileSync } from 'node:child_process';
import { startServer } from './server.mjs';
import { startFakePlatform, NS_CONSPECT, NS_MEDIA } from './fake-cast-platform.mjs';
import { parseArgs, openReceiver, waitForSegments, senderMedia, check, finish, save, sleep, waitUntil, outDir, here } from './lib.mjs';

const args = parseArgs(process.argv.slice(2), { cases: 'a,b,c,d,e,f,g,h,i', offset: 100000, size: '1280x720' });
const wanted = String(args.cases).split(',');
const TOKEN = 'tracksAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA';
const streamDir = path.join(outDir, 'streams', 'tracks');
const hardStop = setTimeout(() => { console.error('hard timeout'); process.exit(3); }, 12 * 60 * 1000);
let server; let generator;

/** In-page: CAF's track managers, the Shaka variants and text cues. */
function inPage() {
  const pm = cast.framework.CastReceiverContext.getInstance().getPlayerManager();
  const r = { audio: [], text: [], audioActive: null, textActive: [] };
  try { r.audio = pm.getAudioTracksManager().getTracks(); r.audioActive = pm.getAudioTracksManager().getActiveId(); r.text = pm.getTextTracksManager().getTracks(); r.textActive = pm.getTextTracksManager().getActiveIds(); } catch (e) { r.err = String(e); }
  const sp = pm.getShakaPlayer && pm.getShakaPlayer();
  const v = window.__probe && window.__probe.video;
  r.ct = v ? v.currentTime : null;
  if (sp) {
    const act = sp.getVariantTracks().find((t) => t.active);
    r.variantLanguage = act ? act.language : null; r.variantLabel = act ? act.label : null;
    r.textVisible = sp.isTextTrackVisible();
    try { const d = sp.getPlayheadTimeAsDate(); r.date = d ? d.getTime() : null; } catch (e) { r.date = null; }
  }
  r.cues = []; r.activeCues = [];
  if (v) for (const t of v.textTracks) {
    if (t.mode !== 'showing') continue;
    if (t.cues) for (const c of t.cues) r.cues.push([c.startTime, c.endTime, c.text]);
    if (t.activeCues) for (const c of t.activeCues) r.activeCues.push(c.text);
  }
  return r;
}
const state = (ctx) => ctx.page.evaluate(inPage);
const lastStatusMedia = (ctx, since) => { const s = ctx.platform.mediaStatuses(since).filter((x) => x.media && x.media.tracks); return s.length ? s[s.length - 1].media : null; };
const lastActive = (ctx, since) => { const s = ctx.platform.mediaStatuses(since).filter((x) => Array.isArray(x.activeTrackIds)); return s.length ? s[s.length - 1].activeTrackIds : null; };
const byName = (tracks, name) => (tracks || []).find((t) => t.name === name);
const reportsSince = (ctx, t) => ctx.platform.custom(NS_CONSPECT, t).map((e) => ({ at: e.at, ...e.data }));
const masterUrl = () => `${server.secureOrigin}/cast/${TOKEN}/master.m3u8`;

/** Open the receiver and LOAD (media/extra overrides), wait for PLAYING. */
async function loaded(media = {}, extra = {}) {
  const ctx = await openReceiver(server.secureOrigin + '/cast/receiver/', startFakePlatform);
  try {
    ctx.loadAt = Date.now();
    ctx.platform.load(senderMedia(masterUrl(), media), extra);
    await ctx.platform.waitForMediaStatus((s) => s.playerState === 'PLAYING', 15000, ctx.loadAt);
    await waitUntil(async () => (await state(ctx)).audio.length > 0, 10000, 'the track managers');
    return ctx;
  } catch (e) { await ctx.close(); throw e; }
}

async function caseA() {
  const ctx = await loaded();
  try {
    await sleep(2000);
    const checks = []; const m = {};
    const media = lastStatusMedia(ctx, ctx.loadAt); const tracks = (media && media.tracks) || [];
    const audio = tracks.filter((t) => t.type === 'AUDIO'); const text = tracks.filter((t) => t.type === 'TEXT');
    m.tracks = tracks.map((t) => [t.trackId, t.type, t.name, t.language, t.trackContentType]);
    m.activeTrackIds = lastActive(ctx, ctx.loadAt);
    const p = byName(audio, 'Program'); const c = byName(audio, 'Commentary'); const cap = byName(text, 'Captions');
    checks.push(check('MEDIA_STATUS: 2 AUDIO + 1 TEXT track', audio.length === 2 && text.length === 1, `${audio.length} audio, ${text.length} text`, '2 + 1'));
    checks.push(check('names and languages from the manifest', p && p.language === 'en' && c && c.language === 'de' && cap && cap.language === 'en', JSON.stringify(m.tracks), 'Program/en, Commentary/de, Captions/en'));
    checks.push(check('Program active, subtitles off', p && JSON.stringify(m.activeTrackIds) === JSON.stringify([p.trackId]), JSON.stringify(m.activeTrackIds), `[${p && p.trackId}]`));
    const s = await state(ctx);
    checks.push(check('Shaka plays the en audio variant', s.variantLanguage === 'en', s.variantLanguage, 'en'));
    return { name: 'a-tracks-published', checks, metrics: m };
  } finally { await ctx.close(); }
}

async function caseB() {
  const ctx = await loaded();
  try {
    await sleep(3000);
    const checks = []; const m = {};
    const media = lastStatusMedia(ctx, ctx.loadAt);
    const c = byName(media.tracks, 'Commentary'); const cap = byName(media.tracks, 'Captions');
    const t0 = Date.now();
    ctx.platform.media({ type: 'EDIT_TRACKS_INFO', mediaSessionId: ctx.platform.mediaSessionId(), activeTrackIds: [c.trackId, cap.trackId] });
    let switched = null;
    try { switched = await waitUntil(async () => { const s = await state(ctx); return s.variantLanguage === 'de' ? { at: Date.now(), s } : null; }, 8000, 'the de variant'); } catch { /* reported */ }
    m.audio_switch_ms = switched ? switched.at - t0 : null;
    checks.push(check('EDIT_TRACKS_INFO: the active Shaka variant becomes de', !!switched, switched ? `${m.audio_switch_ms} ms` : 'still ' + (await state(ctx)).variantLanguage, 'de within 8 s'));
    await sleep(8000);
    const end = Date.now();
    // No stall: no BUFFERING spell > 1 s, and the video clock advanced at least wall - 1 s.
    const st = ctx.platform.mediaStatuses(t0); let maxBuf = 0;
    for (let i = 0; i < st.length; i++) if (st[i].playerState === 'BUFFERING' && (i === 0 || st[i - 1].playerState !== 'BUFFERING')) { const next = st.slice(i + 1).find((x) => x.playerState !== 'BUFFERING'); maxBuf = Math.max(maxBuf, (next ? next.at : end) - st[i].at); }
    const probe = await ctx.probe(); const samples = probe.samples.filter((x) => x.at >= t0);
    let worstStall = 0; for (let i = 1; i < samples.length; i++) { const wall = (samples[i].at - samples[i - 1].at) / 1000; const adv = samples[i].ct - samples[i - 1].ct; worstStall = Math.max(worstStall, wall - adv); }
    const totalAdv = samples.length > 1 ? samples[samples.length - 1].ct - samples[0].ct : 0; const totalWall = samples.length > 1 ? (samples[samples.length - 1].at - samples[0].at) / 1000 : 0;
    m.max_buffering_ms = maxBuf; m.worst_sample_stall_s = Math.round(worstStall * 100) / 100; m.advance_s = Math.round(totalAdv * 10) / 10; m.wall_s = Math.round(totalWall * 10) / 10;
    checks.push(check('no BUFFERING > 1 s across the switch', maxBuf <= 1000, `${maxBuf} ms`, '<= 1000 ms'));
    checks.push(check('picture keeps moving (no stall > 1 s)', samples.length > 5 && totalWall - totalAdv <= 1, `advanced ${m.advance_s} s in ${m.wall_s} s, worst 1 s sample ${m.worst_sample_stall_s} s`, 'lag <= 1 s'));
    const active = lastActive(ctx, t0);
    checks.push(check('MEDIA_STATUS activeTrackIds = [Commentary, Captions]', active && active.length === 2 && active.includes(c.trackId) && active.includes(cap.trackId), JSON.stringify(active), JSON.stringify([c.trackId, cap.trackId])));
    // Cue timing, independent of X-TIMESTAMP-MAP: each cue "CUE <seq> ... PDT=<ms>" belongs at the media time
    // where the playhead's program date (Shaka, from EXT-X-PROGRAM-DATE-TIME) equals that PDT. With the playhead at
    // (ct, date): expected start = ct - (date - PDT) / 1000. Every cue must start there (+-0.5 s).
    const parse = (q) => q.cues.map(([a, b, text]) => { const mm = /^CUE (\d+) T=([0-9.]+) PDT=(\d+)$/.exec(text); return mm ? { start: a, end: b, seq: Number(mm[1]), tfdt: Number(mm[2]), pdt: Number(mm[3]) } : null; }).filter(Boolean);
    const s = await state(ctx); const cues = parse(s);
    let worst = null;
    if (typeof s.date === 'number') for (const x of cues) { const err = Math.abs(x.start - (s.ct - (s.date - x.pdt) / 1000)); worst = worst === null ? err : Math.max(worst, err); }
    m.cues = cues.slice(-3).map((x) => [Math.round(x.start * 1000) / 1000, x.seq, x.tfdt]); m.ct = s.ct; m.cue_timing_worst_s = worst === null ? null : Math.round(worst * 1000) / 1000;
    checks.push(check('text track shown with cues', s.textVisible && cues.length >= 2, `visible ${s.textVisible}, ${cues.length} cue(s)`, 'visible, >= 2 cues'));
    checks.push(check(`cue start = its segment's media time (+-0.5 s; tfdt from ${args.offset} s)`, worst !== null && worst <= 0.5, worst === null ? 'no playhead date' : `worst ${m.cue_timing_worst_s} s over ${cues.length} cues, e.g. ${JSON.stringify(m.cues[m.cues.length - 1])}`, '<= 0.5 s'));
    // A known cue becomes active at its time: the active cue's PDT window holds the playhead date (+-0.5 s).
    let hit = null;
    try {
      hit = await waitUntil(async () => {
        const q = await state(ctx); const a = q.activeCues.map((x) => /^CUE (\d+)/.exec(x)).filter(Boolean);
        if (!a.length || typeof q.date !== 'number') return null;
        const cue = parse(q).find((x) => x.seq === Number(a[0][1]));
        return cue ? { seq: cue.seq, ct: q.ct, start: cue.start, end: cue.end, late_s: (q.date - cue.pdt) / 1000 } : null;
      }, 6000, 'an active cue');
    } catch { /* reported */ }
    m.active_cue = hit;
    checks.push(check('a known cue is active at its time (+-0.5 s)', hit && hit.late_s >= -0.5 && hit.late_s <= 1.5 + 0.5, hit ? `CUE ${hit.seq} active ${hit.late_s.toFixed(2)} s after its PDT (window 0-1.5 s), media [${hit.start.toFixed(2)}, ${hit.end.toFixed(2)}] at ct ${hit.ct.toFixed(2)}` : 'none', '-0.5 .. 2.0 s'))
    // Reports carry the tracks.
    await sleep(5500);
    const reps = reportsSince(ctx, t0).filter((r) => r.tracks);
    const r = reps[reps.length - 1];
    const posted = server.reports.filter((x) => x.token === TOKEN && x.at >= t0 && x.report.tracks);
    const pr = posted.length ? posted[posted.length - 1].report.tracks : null;
    const okShape = (tr) => tr && tr.audio.length === 2 && tr.text.length === 1 && tr.audio.some((x) => x.name === 'Commentary' && x.language === 'de' && x.active) && tr.audio.some((x) => x.name === 'Program' && !x.active) && tr.text[0].name === 'Captions' && tr.text[0].active;
    m.report_tracks = r ? r.tracks : null;
    checks.push(check('custom-namespace report: tracks with active flags', okShape(r && r.tracks), JSON.stringify(r && r.tracks).slice(0, 300), 'Commentary active, Captions active'));
    checks.push(check('POSTed report: tracks, body < 2 KiB', okShape(pr) && posted.every((x) => x.bytes < 2048), pr ? `${posted.length} report(s), max ${Math.max(...posted.map((x) => x.bytes))} bytes` : 'none', 'tracks, < 2048'));
    checks.push(check('zero console errors', ctx.log.errors.length === 0, ctx.log.errors.slice(0, 2).join(' | ').slice(0, 300) || 0, '0'));
    checks.push(check('zero CSP violations', (await ctx.log.csp()).length === 0, (await ctx.log.csp()).length, '0'));
    return { name: 'b-edit-tracks', checks, metrics: m };
  } finally { await ctx.close(); }
}

async function caseC() {
  const ctx = await loaded({ customData: { title: 'Program', audioLanguage: 'de' } });
  try {
    await sleep(2000);
    const checks = []; const m = {};
    const media = lastStatusMedia(ctx, ctx.loadAt); const c = byName(media.tracks, 'Commentary');
    const s = await state(ctx); const active = lastActive(ctx, ctx.loadAt);
    // Which audio did Shaka fetch first? (A start on de, not a switch after an en start.)
    const firstAudio = server.requestsSince(TOKEN, ctx.loadAt).find((r) => /^seg-audio1?-/.test(r.file));
    m.first_audio_segment = firstAudio ? firstAudio.file.replace(/-\d+-/, '-<gen>-') : null; m.active = active; m.variant = s.variantLanguage;
    checks.push(check('LOAD customData.audioLanguage de: Commentary active', active && active.length === 1 && active[0] === c.trackId && s.variantLanguage === 'de', `${JSON.stringify(active)}, variant ${s.variantLanguage}`, `[${c.trackId}], de`));
    checks.push(check('starts on de (first audio segment fetched is Commentary)', firstAudio && /^seg-audio1-/.test(firstAudio.file), m.first_audio_segment, 'seg-audio1-*'));
    return { name: 'c-load-audio-language', checks, metrics: m };
  } finally { await ctx.close(); }
}

async function caseD() {
  // The receiver's own self-reload (reload(), shared by the retry and the BUFFERING watchdog): segments held for
  // 36 s -> one watchdog reload after 20 s of BUFFERING (case h of the fault test), a new LOAD with new track ids.
  const ctx = await loaded();
  try {
    await sleep(3000);
    const checks = []; const m = {};
    const media = lastStatusMedia(ctx, ctx.loadAt); const c = byName(media.tracks, 'Commentary'); const cap = byName(media.tracks, 'Captions');
    ctx.platform.media({ type: 'EDIT_TRACKS_INFO', mediaSessionId: ctx.platform.mediaSessionId(), activeTrackIds: [c.trackId, cap.trackId] });
    await waitUntil(async () => (await state(ctx)).variantLanguage === 'de', 8000, 'the de variant');
    await sleep(3000);
    const sessionBefore = ctx.platform.mediaSessionId();
    const faultAt = Date.now();
    server.setFault({ mode: 'stall', seconds: 36, token: TOKEN });
    let reload = null;
    try { reload = await waitUntil(() => ctx.log.console.find((l) => /\[conspect-cast\] reload: /.test(l)), 40000, 'the self-reload'); } catch { /* reported */ }
    m.reload_ms = reload ? Date.now() - faultAt : null;
    checks.push(check('the receiver reloaded itself', !!reload, reload ? `${m.reload_ms} ms after the fault: ${reload.replace(/^.*reload: /, '').slice(0, 60)}` : 'no reload', 'reload'));
    let back = null;
    try { back = await waitUntil(async () => { const x = await state(ctx); return Date.now() > faultAt + 36000 && x.variantLanguage && x.audio.length ? x : null; }, 40000, 'the reloaded stream'); } catch { /* reported */ }
    try { await ctx.platform.waitForMediaStatus((s) => s.playerState === 'PLAYING', 20000, faultAt + 36000); } catch { /* reported below */ }
    await sleep(4000);
    server.setFault({ mode: 'none' });
    const s = await state(ctx);
    const media2 = lastStatusMedia(ctx, faultAt); const active = lastActive(ctx, faultAt + 36000);
    const c2 = media2 && byName(media2.tracks, 'Commentary'); const cap2 = media2 && byName(media2.tracks, 'Captions');
    m.session_before = sessionBefore; m.session_after = ctx.platform.mediaSessionId(); m.active_after = active; m.variant_after = s.variantLanguage; m.text_after = s.textActive;
    checks.push(check('a new media session (a real reload)', m.session_after !== sessionBefore, `${sessionBefore} -> ${m.session_after}`, 'changed'));
    checks.push(check('after the reload: Commentary (de) still plays', !!back && s.variantLanguage === 'de' && c2 && active && active.includes(c2.trackId), `variant ${s.variantLanguage}, active ${JSON.stringify(active)}`, `de, includes ${c2 && c2.trackId}`));
    checks.push(check('after the reload: Captions still on', cap2 && active && active.includes(cap2.trackId) && s.textVisible, `active ${JSON.stringify(active)}, visible ${s.textVisible}`, `includes ${cap2 && cap2.trackId}`));
    return { name: 'd-self-reload-keeps-choice', checks, metrics: m };
  } finally { server.setFault({ mode: 'none' }); await ctx.close(); }
}

async function caseE() {
  // A sender LOADs with media.tracks (its own list, including a side-loaded text URL) and activeTrackIds.
  const evil = `${server.secureOrigin}/cast/${TOKEN}/evil.vtt`;
  const tracks = [
    { trackId: 1, type: 'AUDIO', name: 'Program', language: 'en' },
    { trackId: 2, type: 'AUDIO', name: 'Commentary', language: 'de' },
    { trackId: 3, type: 'TEXT', subtype: 'SUBTITLES', name: 'Captions', language: 'en', trackContentType: 'text/vtt' },
    { trackId: 9, type: 'TEXT', subtype: 'SUBTITLES', name: 'Injected', language: 'xx', trackContentId: evil, trackContentType: 'text/vtt' }
  ];
  const ctx = await loaded({ tracks }, { activeTrackIds: [2, 9] });
  try {
    await sleep(3000);
    const checks = []; const m = {};
    const s = await state(ctx); const media = lastStatusMedia(ctx, ctx.loadAt); const active = lastActive(ctx, ctx.loadAt);
    const c = byName(media.tracks, 'Commentary');
    m.tracks = media.tracks.map((t) => [t.trackId, t.type, t.name, t.trackContentId ? 'URL' : '']); m.active = active;
    checks.push(check('LOAD activeTrackIds: the manifest track it names plays (Commentary)', s.variantLanguage === 'de' && active && active.includes(c.trackId), `variant ${s.variantLanguage}, active ${JSON.stringify(active)}`, 'de'));
    const fetched = server.requestsSince(TOKEN, ctx.loadAt).filter((r) => r.file === 'evil.vtt').length + ctx.log.httpErrors.filter((l) => /evil\.vtt/.test(l)).length;
    checks.push(check('a sender text track URL is never fetched', fetched === 0, fetched, '0'));
    checks.push(check('MEDIA_STATUS lists only the manifest tracks', media.tracks.length === 3 && !media.tracks.some((t) => t.trackContentId || t.name === 'Injected'), JSON.stringify(m.tracks), '3, no URL'));
    // Unknown ids in EDIT_TRACKS_INFO change nothing: CAF refuses the request (INVALID_REQUEST, its own check
    // against media.tracks) and playback and the choice stay; a following valid request applies.
    const p = byName(media.tracks, 'Program');
    const t0 = Date.now();
    ctx.platform.media({ type: 'EDIT_TRACKS_INFO', mediaSessionId: ctx.platform.mediaSessionId(), activeTrackIds: [p.trackId, 999] });
    await sleep(2500);
    const after = await state(ctx);
    const answers = ctx.platform.events.filter((e) => e.at >= t0 && e.namespace === NS_MEDIA && e.data && e.data.type && e.data.type !== 'MEDIA_STATUS').map((e) => e.data.type + (e.data.reason ? ':' + e.data.reason : ''));
    checks.push(check('EDIT_TRACKS_INFO with an unknown id: ignored (refused), audio unchanged, still PLAYING', after.variantLanguage === 'de' && ctx.platform.lastPlayerState() === 'PLAYING', `answers ${JSON.stringify(answers)}, variant ${after.variantLanguage}, ${ctx.platform.lastPlayerState()}`, 'de, PLAYING'));
    ctx.platform.media({ type: 'EDIT_TRACKS_INFO', mediaSessionId: ctx.platform.mediaSessionId(), activeTrackIds: [p.trackId] });
    let en = null; try { en = await waitUntil(async () => ((await state(ctx)).variantLanguage === 'en' ? true : null), 8000, 'en'); } catch { /* reported */ }
    checks.push(check('then a valid EDIT_TRACKS_INFO [Program] applies', !!en, en ? 'en' : 'not en', 'en'));
    checks.push(check('zero CSP violations / sender URL requests in the page', (await ctx.log.csp()).length === 0 && !ctx.log.httpErrors.some((l) => /evil/.test(l)), (await ctx.log.csp()).length, '0'));
    m.edit_unknown_answers = answers;
    return { name: 'e-load-track-ids-no-sender-urls', checks, metrics: m };
  } finally { await ctx.close(); }
}

async function caseF() {
  const parts = [];
  for (const [label, custom, want] of [['textLanguage en', { textLanguage: 'en' }, true], ['textLanguage null', { textLanguage: null, textName: 'Captions' }, false]]) {
    const ctx = await loaded({ customData: { title: 'Program', ...custom } });
    try {
      await sleep(3000);
      const s = await state(ctx); const media = lastStatusMedia(ctx, ctx.loadAt); const active = lastActive(ctx, ctx.loadAt);
      const cap = byName(media.tracks, 'Captions'); const on = !!(active && active.includes(cap.trackId)) && s.textVisible;
      parts.push(check(`LOAD customData.${label}: subtitles ${want ? 'on' : 'off'}`, on === want && s.variantLanguage === 'en', `active ${JSON.stringify(active)}, visible ${s.textVisible}, variant ${s.variantLanguage}`, want ? `includes ${cap.trackId}` : 'no text'));
    } finally { await ctx.close(); }
  }
  return { name: 'f-load-text-language', checks: parts, metrics: {} };
}

/** A synthetic key event as Android TV / Google TV remotes deliver it: keyCode only, key often empty. */
const press = (ctx, key, keyCode) => ctx.page.evaluate((k, c) => {
  const e = new KeyboardEvent('keydown', { key: k, bubbles: true, cancelable: true });
  Object.defineProperty(e, 'keyCode', { get: () => c });
  (document.activeElement || document.body).dispatchEvent(e);
  const u = new KeyboardEvent('keyup', { key: k, bubbles: true, cancelable: true });
  Object.defineProperty(u, 'keyCode', { get: () => c });
  (document.activeElement || document.body).dispatchEvent(u);
  window.__lastKeyupPrevented = u.defaultPrevented;
  return e.defaultPrevented;
}, key, keyCode);
/** Is any CAF-native control (bar, CC button, LIVE badge) visible? Looks through CAF's shadow roots. */
const native = (ctx) => ctx.page.evaluate(() => {
  const vis = (el) => { const r = el.getBoundingClientRect(); const cs = getComputedStyle(el); return r.width > 0 && r.height > 0 && cs.display !== 'none' && cs.visibility !== 'hidden' && cs.opacity !== '0'; };
  const hits = [];
  const walk = (root) => { for (const el of root.querySelectorAll('*')) {
    const id = (el.id || '') + ' ' + (typeof el.className === 'string' ? el.className : '') + ' ' + el.localName;
    if (/control|cast-media-controls|progress|live|caption|subtitle-button/i.test(id) && !/^video$/i.test(el.localName) && !el.closest('#remote') && vis(el)) hits.push(el.localName + '#' + el.id + '.' + el.className);
    if (el.shadowRoot) walk(el.shadowRoot); } };
  walk(document); const p = document.getElementById('player'); if (p && p.shadowRoot) walk(p.shadowRoot);
  return { visible: hits.length > 0, hits: hits.slice(0, 6) };
});
/** Walk the whole DOM (and shadow roots): anything visible that is not the video / its player host? Text, paint or border count. */
const chrome = (ctx) => ctx.page.evaluate(() => {
  const hits = [];
  const seen = (el) => { const cs = getComputedStyle(el); const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0 || cs.display === 'none' || cs.visibility === 'hidden' || cs.opacity === '0') return false;
    const own = [...el.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim());
    const bg = cs.backgroundColor; const painted = bg && !/^rgba\(0, 0, 0, 0\)$|^transparent$/.test(bg) && !/^rgb\(0, 0, 0\)$/.test(bg);
    const border = parseFloat(cs.borderTopWidth) > 0 && cs.borderTopStyle !== 'none';
    return own || painted || border || cs.backgroundImage !== 'none' || /^(img|svg|canvas|button|input)$/i.test(el.localName); };
  const walk = (root) => { for (const el of root.querySelectorAll('*')) {
    if (!/^(video|cast-media-player|script|style|link|meta|title|head|html|body)$/i.test(el.localName) && !el.closest('video') && !el.querySelector('video') && !(el.shadowRoot && el.shadowRoot.querySelector('video')) && seen(el)) hits.push(el.localName + '#' + el.id + '.' + (typeof el.className === 'string' ? el.className : ''));
    if (el.shadowRoot) walk(el.shadowRoot); } };
  walk(document);
  return hits.slice(0, 8);
});
const panel = (ctx) => ctx.page.evaluate(() => {
  const el = document.getElementById('remote'); const cs = getComputedStyle(el);
  const rows = (id) => [...document.querySelectorAll('#' + id + ' .remote-row')].map((r) => ({ text: r.querySelector('.remote-label').textContent, checked: r.getAttribute('aria-checked') === 'true', focus: r.classList.contains('is-focus') }));
  return { visible: !el.hidden && cs.display !== 'none', audio: rows('remote-audio'), text: rows('remote-text'), status: document.getElementById('remote-status').textContent,
    focusIsRow: document.activeElement && document.activeElement.classList.contains('remote-row') };
});

async function caseG() {
  const checks = []; const m = {};
  // no load yet: a key does nothing
  const early = await openReceiver(server.secureOrigin + '/cast/receiver/', startFakePlatform);
  try {
    await press(early, 'Enter', 13);
    checks.push(check('no key opens the panel before a load', !(await panel(early)).visible, 'hidden', 'hidden'));
  } finally { await early.close(); }
  const ctx = await loaded();
  try {
    await sleep(2500);
    checks.push(check('panel closed while playing', !(await panel(ctx)).visible, 'hidden', 'hidden'));
    const nat0 = await native(ctx);
    checks.push(check('CAF native bar/CC is not visible while playing', !nat0.visible, JSON.stringify(nat0), 'none visible'));
    const ch0 = await chrome(ctx);
    checks.push(check('nothing at all is displayed during playback with no key pressed (DOM + computed style)', ch0.length === 0, JSON.stringify(ch0), 'no visible element'));
    await sleep(7000);
    checks.push(check('still nothing after the old hint window', (await chrome(ctx)).length === 0, 'none', 'none'));
    const prevented = await press(ctx, '', 19);          // DPAD_UP, as Google TV delivers it (key empty)
    let p = await panel(ctx);
    checks.push(check('D-pad Up (keyCode 19) opens OUR panel at once and is consumed', p.visible && prevented, `visible ${p.visible}, prevented ${prevented}`, 'visible, prevented'));
    const ch1 = await chrome(ctx);
    checks.push(check('our panel is the only thing displayed after a key (and the walker does see it)', ch1.length > 0 && ch1.every((h) => /remote/.test(h)), JSON.stringify(ch1), 'only #remote*'));
    const nat1 = await native(ctx);
    checks.push(check('no native bar is visible with our panel open', !nat1.visible, JSON.stringify(nat1), 'none visible'));
    await sleep(1500);
    const keysRep = reportsSince(ctx, 0).reverse().find((r) => Array.isArray(r.keys) && r.keys.length);
    checks.push(check('the key probe reports the key event (key, keyCode, which)', !!keysRep && keysRep.keys.some((x) => x.kc === 19), JSON.stringify(keysRep && keysRep.keys), 'keys[] with kc 19'));
    await press(ctx, '', 4);
    checks.push(check('Back closes it', !(await panel(ctx)).visible, 'hidden', 'hidden'));
    const left = await press(ctx, '', 4);
    const upPrev = await ctx.page.evaluate(() => window.__lastKeyupPrevented);
    checks.push(check('a second Back right after is left to the platform (keydown and keyup not consumed)', !left && !upPrev && !(await panel(ctx)).visible, `prevented ${left}/${upPrev}`, 'not prevented'));
    await press(ctx, '', 85);                            // MEDIA_PLAY_PAUSE keyCode, panel closed
    checks.push(check('media key keyup is never consumed', !(await ctx.page.evaluate(() => window.__lastKeyupPrevented)), 'not prevented', 'not prevented'));
    const vis = await ctx.page.evaluate(() => { const v = window.__probe && window.__probe.video; const r = v && v.getBoundingClientRect(); return r ? r.width * r.height : 0; });
    checks.push(check('the video still has a visible box', vis > 10000, String(vis), '> 10000'));
    await sleep(4200);
    await press(ctx, '', 20);                            // DPAD_DOWN opens too
    checks.push(check('D-pad Down also opens it', (await panel(ctx)).visible, 'visible', 'visible'));
    await press(ctx, '', 4);
    await sleep(4200);
    await press(ctx, '', 23);                            // DPAD_CENTER
    p = await panel(ctx);
    checks.push(check('DPAD_CENTER (keyCode 23) opens it', p.visible, `visible ${p.visible}`, 'visible'));
    checks.push(check('lists Program, Commentary; Off, Captions', p.audio.map((r) => r.text).join() === 'Program,Commentary' && p.text.map((r) => r.text).join() === 'Off,Captions', JSON.stringify([p.audio, p.text].map((l) => l.map((r) => r.text))), 'Program,Commentary / Off,Captions'));
    checks.push(check('Program and Off are the selected rows (aria-checked); focus is on a real element', p.audio[0].checked && p.text[0].checked && p.focusIsRow, JSON.stringify([p.audio.map((r) => r.checked), p.text.map((r) => r.checked)]), 'program, off'));
    checks.push(check('shows a status line (state, latency, size)', /Playing/.test(p.status) && /behind live/.test(p.status), p.status, 'Playing, behind live'));
    m.status = p.status;
    await press(ctx, '', 20);                              // DPAD_DOWN -> Commentary
    p = await panel(ctx);
    checks.push(check('DPAD_DOWN moves the focus to Commentary', p.audio[1].focus && !p.audio[0].focus, JSON.stringify(p.audio), 'row 2 focused'));
    const t0 = Date.now();
    await press(ctx, 'Enter', 13);
    let de = null; try { de = await waitUntil(async () => ((await state(ctx)).variantLanguage === 'de' ? true : null), 8000, 'de'); } catch { /* reported */ }
    checks.push(check('OK on Commentary: the Shaka variant becomes de through CAF', !!de, de ? `${Date.now() - t0} ms` : 'not de', 'de within 8 s'));
    let rep = null; try { rep = await waitUntil(async () => reportsSince(ctx, t0).find((r) => r.tracks && r.tracks.audio.some((t) => t.name === 'Commentary' && t.active)), 8000, 'report'); } catch { /* reported */ }
    checks.push(check('the report path tells the senders (Commentary active)', !!rep, rep ? 'reported' : 'no report', 'reported'));
    await press(ctx, 'ArrowRight', 39);                    // to subtitles, row 0 (Off)
    await press(ctx, 'ArrowDown', 40);                     // Captions
    await press(ctx, 'Enter', 13);
    let on = null; try { on = await waitUntil(async () => { const s = await state(ctx); return s.textVisible ? s : null; }, 8000, 'captions'); } catch { /* reported */ }
    checks.push(check('OK on Captions turns the subtitles on', !!on, on ? 'visible' : 'off', 'visible'));
    await sleep(1200);
    p = await panel(ctx);
    checks.push(check('the panel re-reads CAF: Commentary and Captions selected', p.audio[1].checked && p.text[1].checked && !p.text[0].checked, JSON.stringify([p.audio.map((r) => r.checked), p.text.map((r) => r.checked)]), 'Commentary, Captions'));
    await press(ctx, 'ArrowUp', 38); await press(ctx, 'Enter', 13);   // Off
    let off = null; try { off = await waitUntil(async () => ((await state(ctx)).textVisible ? null : true), 8000, 'off'); } catch { /* reported */ }
    checks.push(check('OK on Off turns the subtitles off', !!off, off ? 'off' : 'still on', 'off'));
    await press(ctx, '', 4);                               // Android Back
    checks.push(check('Back (keyCode 4) closes the panel', !(await panel(ctx)).visible, 'hidden', 'hidden'));
    await sleep(4200);
    await press(ctx, '', 82);                              // MENU
    checks.push(check('MENU (keyCode 82) opens it again', (await panel(ctx)).visible, 'visible', 'visible'));
    await press(ctx, 'Escape', 27);
    await press(ctx, 'ContextMenu', 93);
    await sleep(30600);
    checks.push(check('the panel auto-hides after 30 s without a key', !(await panel(ctx)).visible, 'hidden', 'hidden'));
    checks.push(check('zero CSP violations', (await ctx.log.csp()).length === 0, (await ctx.log.csp()).length, '0'));
    return { name: 'g-remote-panel', checks, metrics: m };
  } finally { await ctx.close(); }
}


/** Screenshots of the redesigned UI (set SHOTS=dir to keep them) and the stats / override channel (h). */
const shotDir = process.env.SHOTS ? path.resolve(process.env.SHOTS) : null;
const shot = async (ctx, name) => { if (shotDir) { const fs = await import('node:fs'); fs.mkdirSync(shotDir, { recursive: true }); await ctx.page.screenshot({ path: path.join(shotDir, `${name}.png`) }); } };
const sheetState = (ctx) => ctx.page.evaluate(() => { const sh = document.querySelector('.remote-sheet'); const r = document.getElementById('remote');
  return { open: !r.hidden, tab: sh && sh.getAttribute('data-tab'), hint: document.getElementById('remote-hint').textContent,
    stats: [...document.querySelectorAll('#remote-stats .remote-st-row')].map((x) => x.textContent), badge: document.getElementById('remote-badge').textContent,
    rows: [...document.querySelectorAll('.remote-pane:not([style*="none"]) .remote-row')].length,
    focus: (document.querySelector('.is-focus') || {}).textContent || '' }; });
async function caseH() {
  const checks = []; const m = {};
  // idle + error screens (screenshots + copy)
  const early = await openReceiver(server.secureOrigin + '/cast/receiver/', startFakePlatform);
  try {
    await shot(early, '01-idle');
    const idle = await early.page.evaluate(() => document.querySelector('.pane-idle').innerText.replace(/\s+/g, ' '));
    checks.push(check('idle screen: wordmark, ready line and how-to hint', /Conspect/.test(idle) && /Ready to cast/.test(idle) && /Cast menu/.test(idle), idle, 'brand + hint'));
    early.platform.load(senderMedia('https://example.com/not-conspect.m3u8'));
    await waitUntil(async () => (await early.page.evaluate(() => document.getElementById('overlay').getAttribute('data-state'))) === 'error' ? true : null, 8000, 'error');
    await shot(early, '02-error-foreign');
    const err = await early.page.evaluate(() => document.querySelector('.pane-error').innerText.replace(/\s+/g, ' '));
    checks.push(check('error screen: title, cause, next step and code', /Not a Conspect stream/.test(err) && /only plays Conspect/.test(err) && /Start the cast again/.test(err) && /905/.test(err), err, 'title+cause+next+code'));
  } finally { await early.close(); }
  const ctx = await loaded();
  try {
    await sleep(2500);
    await press(ctx, '', 23);
    await sleep(600);
    await shot(ctx, '03-sheet-audio');
    let s = await sheetState(ctx);
    checks.push(check('sheet opens on the Audio tab with a live badge and the hint line', s.open && s.tab === 'audio' && /LIVE/.test(s.badge) && /Left\/Right: tabs/.test(s.hint), JSON.stringify(s).slice(0, 200), 'audio + LIVE + hint'));
    await press(ctx, 'ArrowUp', 38); await press(ctx, 'ArrowRight', 39);
    s = await sheetState(ctx); await sleep(300); await shot(ctx, '04-sheet-subtitles');
    checks.push(check('Up then Right moves to the Subtitles tab', s.tab === 'text', s.tab, 'text'));
    await press(ctx, 'ArrowRight', 39); await sleep(300); await shot(ctx, '05-sheet-quality');
    s = await sheetState(ctx);
    checks.push(check('Right again: Quality tab', s.tab === 'quality', s.tab, 'quality'));
    await press(ctx, 'Info', 457); await sleep(1300); await shot(ctx, '06-sheet-stats');
    s = await sheetState(ctx);
    const text = s.stats.join(' | ');
    m.stats = text.slice(0, 600);
    checks.push(check('Info opens the stats tab with the nerd figures', s.tab === 'stats' && /rung/.test(text) && /RTT/.test(text) && /CAF/.test(text) && /Shaka/.test(text) && /size/.test(text), text.slice(0, 160), 'stats rows'));
    checks.push(check('stats tab hint documents Info to return', /Info/.test(s.hint), s.hint, 'hint'));
    await press(ctx, 'Info', 457); await sleep(300);
    s = await sheetState(ctx);
    checks.push(check('Info again returns to the previous tab', s.tab === 'quality', s.tab, 'quality'));
    // manual rung override over the sender channel, and the nerd block in the report
    const t0 = Date.now();
    ctx.platform.sendCustom(NS_CONSPECT, { v: 1, cmd: 'stats', on: true });
    let rep = null; try { rep = await waitUntil(async () => reportsSince(ctx, t0).find((r) => r.nerd && r.nerd.v === 1), 6000, 'nerd'); } catch { /* reported */ }
    checks.push(check('a sender stats request makes reports carry nerd (v1, rung, buffer, env)', !!rep && rep.nerd.rung && rep.nerd.buffer_s && rep.nerd.env && rep.nerd.env.build, rep ? JSON.stringify(rep.nerd).slice(0, 200) : 'none', 'nerd'));
    checks.push(check('the report with nerd fits the engine\'s 2 KiB limit', !rep || Buffer.byteLength(JSON.stringify(rep)) <= 2048, rep ? Buffer.byteLength(JSON.stringify(rep)) : 0, '<= 2048'));
    const t1 = Date.now();
    ctx.platform.sendCustom(NS_CONSPECT, { v: 1, cmd: 'rung', mode: 'lock', rung: 'hls' });
    let lk = null; try { lk = await waitUntil(async () => reportsSince(ctx, t1).find((r) => r.nerd && r.nerd.rung_mode === 'locked'), 6000, 'locked'); } catch { /* reported */ }
    checks.push(check('inbound {cmd:rung, mode:lock, rung:hls} is echoed as rung_mode locked', !!lk, lk ? lk.nerd.rung_mode : 'no echo (the ladder needs the engine; informational on the harness server)', 'locked'));
    await press(ctx, '', 4);
    await sleep(500);
    checks.push(check('Back closes the sheet and nothing remains visible', !(await sheetState(ctx)).open && (await chrome(ctx)).length === 0, 'closed', 'closed'));
    // reduced motion: no animation on the sheet
    await ctx.page.emulateMediaFeatures([{ name: 'prefers-reduced-motion', value: 'reduce' }]);
    await press(ctx, '', 23); await sleep(100);
    const anim = await ctx.page.evaluate(() => getComputedStyle(document.querySelector('.remote-sheet')).animationName);
    checks.push(check('prefers-reduced-motion: the sheet has no animation', anim === 'none', anim, 'none'));
    await press(ctx, '', 4);
    checks.push(check('zero CSP violations', (await ctx.log.csp()).length === 0, (await ctx.log.csp()).length, '0'));
    return { name: 'h-ui-tour', checks, metrics: m };
  } finally { await ctx.close(); }
}

/** Synthetic pointer gesture (touch pointerType) from (x0,y0) to (x1,y1) over `ms`, dispatched on the element under the start point. */
const gesture = (ctx, x0, y0, x1, y1, ms = 120) => ctx.page.evaluate(async (a) => {
  const fire = (type, x, y) => { const el = document.elementFromPoint(x, y) || document.body; el.dispatchEvent(new PointerEvent(type, { bubbles: true, cancelable: true, composed: true, pointerType: 'touch', pointerId: 7, isPrimary: true, clientX: x, clientY: y, button: 0 })); };
  fire('pointerdown', a.x0, a.y0);
  await new Promise((r) => setTimeout(r, a.ms));
  fire('pointerup', a.x1, a.y1);
}, { x0, y0, x1, y1, ms });
const center = (ctx, sel) => ctx.page.evaluate((q) => { const r = document.querySelector(q).getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }; }, sel);
async function caseI() {
  const checks = []; const m = {};
  const ctx = await loaded();
  try {
    await sleep(2500);
    const vp = await ctx.page.evaluate(() => ({ w: innerWidth, h: innerHeight }));
    checks.push(check('touch: nothing visible at rest', (await chrome(ctx)).length === 0 && !(await sheetState(ctx)).open, 'hidden', 'hidden'));
    await gesture(ctx, vp.w / 2, vp.h * 0.3, vp.w / 2, vp.h * 0.3);
    await sleep(500);
    checks.push(check('touch: a tap on the picture opens the sheet', (await sheetState(ctx)).open, 'open', 'open'));
    const tabs = await ctx.page.evaluate(() => [...document.querySelectorAll('.remote-tab')].map((t) => { const r = t.getBoundingClientRect(); return [Math.round(r.width), Math.round(r.height)]; }));
    const rows = await ctx.page.evaluate(() => [...document.querySelectorAll('#remote-audio .remote-row')].map((t) => { const r = t.getBoundingClientRect(); return [Math.round(r.width), Math.round(r.height)]; }));
    checks.push(check('touch: tabs and rows are at least 48 px tall (at this size)', tabs.concat(rows).every(([, h]) => h >= 36), JSON.stringify(tabs.concat(rows)), '>= 48 px at 1080p (36 at 720p: rem = vh/54)'));
    const t2 = await ctx.page.evaluate(() => { const r = document.querySelectorAll('.remote-tab')[1].getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; });
    await gesture(ctx, t2.x, t2.y, t2.x, t2.y);
    checks.push(check('touch: tapping the Subtitles tab selects it', (await sheetState(ctx)).tab === 'text', (await sheetState(ctx)).tab, 'text'));
    await gesture(ctx, vp.w * 0.7, vp.h * 0.7, vp.w * 0.3, vp.h * 0.7, 150);
    checks.push(check('touch: swipe left goes to the next tab (Transport)', (await sheetState(ctx)).tab === 'quality', (await sheetState(ctx)).tab, 'quality'));
    await gesture(ctx, vp.w * 0.3, vp.h * 0.7, vp.w * 0.7, vp.h * 0.7, 150);
    checks.push(check('touch: swipe right goes back (Subtitles)', (await sheetState(ctx)).tab === 'text', (await sheetState(ctx)).tab, 'text'));
    const t0 = await ctx.page.evaluate(() => { const r = document.querySelectorAll('.remote-tab')[0].getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; });
    await gesture(ctx, t0.x, t0.y, t0.x, t0.y);
    const row = await ctx.page.evaluate(() => { const r = document.querySelectorAll('#remote-audio .remote-row')[1].getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 }; });
    const t1 = Date.now();
    await gesture(ctx, row.x, row.y, row.x, row.y);
    let de = null; try { de = await waitUntil(async () => ((await state(ctx)).variantLanguage === 'de' ? true : null), 8000, 'de'); } catch { /* reported */ }
    checks.push(check('touch: tapping the Commentary row switches the audio through CAF', !!de, de ? `${Date.now() - t1} ms` : 'not de', 'de'));
    await gesture(ctx, vp.w / 2, vp.h * 0.55, vp.w / 2, vp.h * 0.55 + 120, 150);
    checks.push(check('touch: swipe down on the sheet closes it', !(await sheetState(ctx)).open, 'closed', 'closed'));
    await gesture(ctx, vp.w / 2, vp.h * 0.8, vp.w / 2, vp.h * 0.5, 150);
    checks.push(check('touch: swipe up on the picture opens it', (await sheetState(ctx)).open, 'open', 'open'));
    await gesture(ctx, vp.w / 2, vp.h * 0.05, vp.w / 2, vp.h * 0.05);
    checks.push(check('touch: a tap outside the sheet closes it', !(await sheetState(ctx)).open, 'closed', 'closed'));
    checks.push(check('touch: keyboard parity still works after gestures', (await press(ctx, '', 23), (await sheetState(ctx)).open), 'open', 'open'));
    await press(ctx, '', 4);
    await sleep(400);
    { const hits = await chrome(ctx); checks.push(check('touch: nothing visible after closing', hits.length === 0, JSON.stringify(hits), 'none')); }
    checks.push(check('zero CSP violations', (await ctx.log.csp()).length === 0, (await ctx.log.csp()).length, '0'));
    return { name: 'i-touch', checks, metrics: m };
  } finally { await ctx.close(); }
}
const CASES = { i: caseI, h: caseH, g: caseG, a: caseA, b: caseB, c: caseC, d: caseD, e: caseE, f: caseF };
let failures = 1;
try {
  execFileSync(path.join(here, 'make-cert.sh'), [path.join(outDir, 'tls')]);
  generator = spawn(process.execPath, [path.join(here, 'gen-tracks-stream.mjs'), streamDir, '1800', '--offset', String(args.offset), '--size', String(args.size)], { stdio: ['ignore', 'ignore', 'inherit'] });
  process.on('exit', () => { try { generator.kill('SIGTERM'); } catch { /* gone */ } });   // it kills its ffmpeg
  await waitForSegments(streamDir, 10, 60000, '', 'subs.m3u8');
  server = await startServer({ tokens: { [TOKEN]: streamDir }, tls: { key: path.join(outDir, 'tls', 'key.pem'), cert: path.join(outDir, 'tls', 'cert.pem') } });
  const parts = [];
  for (const id of wanted) {
    if (!CASES[id]) continue;
    try { const r = await CASES[id](); parts.push(...(Array.isArray(r) ? r : [r])); }
    catch (e) { parts.push({ name: `${id}-crashed`, checks: [check('case runs to completion', false, String(e && e.message || e).slice(0, 300), 'no exception')], metrics: {} }); }
  }
  save('tracks.detail.json', { parts });
  failures = finish('test-receiver-tracks', parts, { cases: wanted, offset: args.offset });
} catch (e) {
  console.error('test-receiver-tracks failed:', e && e.stack || e);
  console.log('RESULT ' + JSON.stringify({ test: 'test-receiver-tracks', pass: false, failed: [String(e && e.message || e)] }));
} finally {
  clearTimeout(hardStop);
  if (generator) { try { generator.kill('SIGTERM'); } catch { /* gone */ } }
  if (server) await server.close().catch(() => {});
}
process.exit(failures ? 1 : 0);
