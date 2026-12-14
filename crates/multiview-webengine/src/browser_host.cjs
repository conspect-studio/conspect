'use strict';
const movColor = (() => { const module = {exports:{}}; /*MOV_COLOR*/; return module.exports; })();
const windyTemplate = (() => { const module = {exports:{}}; /*WINDY_TEMPLATE*/; return module.exports; })();
const stepPlan = (() => { const module = {exports:{}}; /*STEP_PLAN*/; return module.exports; })();
// Internal producer host. stdout contains only encoded media; never protocol or
// credentials. The Rust owner supplies trusted job configuration over stdin.
const {spawn} = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const {once} = require('node:events');
const {finished} = require('node:stream/promises');
const crypto = require('node:crypto');
// Deployment-selected GL flags (never from HTTP). Never --disable-gpu.
const GL_FLAGS = {default: [], swiftshader: ['--use-angle=swiftshader', '--enable-unsafe-swiftshader'],
  egl: ['--use-gl=angle', '--use-angle=gl-egl']};
const HOST_START = Date.now();
const HOST_DEADLINE_MS = 120000;
const STEP_DEADLINE_MS = 15000;
const STEP_SETTLE_MS = 300;
const children = new Set();
let profile;
function launch(bin, args, options = {}) {
  const p = spawn(bin, args, options);
  children.add(p);
  p.on('error', () => {});
  if (p.stdin) p.stdin.on('error', () => {});
  return p;
}
async function cleanup() {
  for (const p of children) {
    if (p.exitCode === null && p.signalCode === null) { try { p.kill('SIGKILL'); } catch {} }
  }
  await Promise.all([...children].map(p => p.exitCode !== null || p.signalCode !== null
    ? Promise.resolve() : Promise.race([once(p, 'exit').catch(() => {}), new Promise(r => setTimeout(r, 1000))])));
  // The Rust owner removes the private directory only after process cleanup.
}
process.on('SIGTERM', () => { cleanup().finally(() => process.exit(143)); });
process.on('SIGINT', () => { cleanup().finally(() => process.exit(130)); });
function sleep(ms) { return new Promise(r => setTimeout(r, ms)); }
class Cdp {
  constructor(child) {
    this.child = child;
    this.pending = new Map();
    this.id = 0;
    this.listeners = new Set();
    this.parts = [];
    this.byteCount = 0;
    this.failed = false;
    child.stdio[4].on('data', chunk => {
      if (this.failed) return;
      let start = 0;
      while (start < chunk.length) {
        const end = chunk.indexOf(0, start);
        const piece = chunk.subarray(start, end === -1 ? chunk.length : end);
        this.byteCount += piece.length;
        if (this.byteCount > 16 * 1024 * 1024) return this.fail();
        if (piece.length) this.parts.push(piece);
        if (end === -1) break;
        let msg;
        try { msg = JSON.parse(Buffer.concat(this.parts, this.byteCount).toString('utf8')); }
        catch { return this.fail(); }
        this.parts = [];
        this.byteCount = 0;
        if (!msg || typeof msg !== 'object' || Array.isArray(msg)) return this.fail();
        if (msg.method) for (const listener of this.listeners) listener(msg);
        if (msg.id) {
          const waiter = this.pending.get(msg.id);
          if (waiter) {
            this.pending.delete(msg.id);
            clearTimeout(waiter.timer);
            msg.error ? waiter.reject(new Error('browser command rejected')) : waiter.resolve(msg.result);
          }
        }
        start = end + 1;
      }
    });
    child.on('exit', () => this.fail());
    child.on('error', () => this.fail());
  }
  fail() {
    this.failed = true;
    this.parts = [];
    this.byteCount = 0;
    for (const w of this.pending.values()) { clearTimeout(w.timer); w.reject(new Error('browser pipe failed')); }
    this.pending.clear();
  }
  send(method, params = {}, sessionId) {
    if (this.failed) return Promise.reject(new Error('browser session closed'));
    if (this.pending.size >= 8) return Promise.reject(new Error('browser pending command limit'));
    const id = ++this.id;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => { this.pending.delete(id); reject(new Error('browser command deadline')); }, 15000);
      this.pending.set(id, {resolve, reject, timer});
      this.child.stdio[3].write(JSON.stringify({id, method, params, ...(sessionId ? {sessionId} : {})}) + '\0', err => {
        if (err) { clearTimeout(timer); this.pending.delete(id); reject(new Error('browser pipe closed')); }
      });
    });
  }
}
async function readRequest() {
  let input = '';
  for await (const b of process.stdin) {
    input += b.toString('utf8');
    if (Buffer.byteLength(input) > 1024 * 1024) throw new Error('request limit');
  }
  return JSON.parse(input);
}
async function main() {
  const req = await readRequest();
  if (!req || !Number.isSafeInteger(req.width) || !Number.isSafeInteger(req.height)
      || req.width < 64 || req.width > 3840 || req.height < 64 || req.height > 2160
      || req.width % 2 || req.height % 2 || !Number.isSafeInteger(req.frames)
      || req.frames < 2 || req.frames > 600 || !Number.isSafeInteger(req.fps)
      || req.fps < 1 || req.fps > 30) throw new Error('invalid capture limits');
  if (!req.browser || !req.ffmpeg) throw new Error('tool missing');
  // Optional exact CFR output cadence (num/den, never a float): mirrors
  // OutputCadence::validate in capture.rs.
  const conform = req.output_cadence ?? null;
  if (conform !== null && (typeof conform !== 'object' || !Number.isSafeInteger(conform.num)
      || !Number.isSafeInteger(conform.den) || conform.num < 1 || conform.num > 240000
      || conform.den < 1 || conform.den > 1001 || conform.num < conform.den
      || conform.num > 120 * conform.den)) throw new Error('invalid capture limits');
  if (!Object.hasOwn(GL_FLAGS, req.gl ?? 'default')) throw new Error('invalid capture limits');
  if (req.capture !== 'steps' && req.capture !== 'realtime') throw new Error('invalid capture limits');
  const steps = req.capture === 'steps';
  if (steps) stepPlan.validateOptions(req, req.fps);
  if (steps && req.background !== 'opaque') throw new Error('invalid capture limits');
  if (req.background !== 'transparent' && req.background !== 'opaque') throw new Error('invalid capture limits');
  const alpha = req.background === 'transparent';
  const isWindy = req.source.kind === 'windy';
  if (!isWindy && req.source.kind !== 'html') throw new Error('template not implemented');
  if (isWindy && alpha) throw new Error('invalid capture limits');
  if (isWindy) {
    windyTemplate.validate(req.source.view);
    if (!req.source.view.terms_accepted || req.width < 1024) throw new Error('Windy acceptance or geometry missing');
    if (steps && !['observed', 'forecast'].includes(windyTemplate.layer(req.source.view.overlay).kind)) throw new Error('invalid capture limits');
    if (req.verify === true && (!req.source.view.require_premium || steps)) throw new Error('invalid capture limits');
  } else if (typeof req.source.document !== 'string' || Buffer.byteLength(req.source.document) > 128 * 1024)
    throw new Error('document limit');
  if (typeof req.profile !== 'string' || !path.isAbsolute(req.profile)) throw new Error('private profile required');
  profile = req.profile;
  fs.chmodSync(profile, 0o700);
  const args = [...GL_FLAGS[req.gl ?? 'default'], '--remote-debugging-pipe', '--user-data-dir=' + profile,
    '--disable-dev-shm-usage', '--no-first-run', '--no-default-browser-check',
    '--disable-background-networking', '--disable-component-update',
    ...(!isWindy ? ['--host-resolver-rules=MAP * ~NOTFOUND'] : []),
    '--password-store=basic', '--disable-save-password-bubble',
    '--window-size=' + req.width + ',' + req.height, 'about:blank'];
  // Sandbox stays ON. GPU selection belongs to the parent admission policy.
  const browser = launch(req.browser, args, {stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe']});
  const cdp = new Cdp(browser);
  await cdp.send('Browser.getVersion');
  const {targetId} = await cdp.send('Target.createTarget', {url: 'about:blank'});
  const {sessionId} = await cdp.send('Target.attachToTarget', {targetId, flatten: true});
  const send = (m, p = {}) => cdp.send(m, p, sessionId);
  await send('Page.enable');
  await send('Network.enable');
  const inflight = new Set();
  let networkChanged = Date.now();
  cdp.listeners.add(message => {
    if (message.sessionId !== sessionId) return;
    const id = message.params?.requestId;
    if (message.method === 'Network.requestWillBeSent'
        && /^https:\/\/(?:tiles[^/.]*|rdr|node[^/.]*|ims)\.windy\.com\//.test(message.params?.request?.url || '')
        && !['WebSocket', 'EventSource'].includes(message.params?.type)) {
      inflight.add(id); networkChanged = Date.now();
    } else if (['Network.loadingFinished', 'Network.loadingFailed'].includes(message.method) && inflight.delete(id)) {
      networkChanged = Date.now();
    }
  });
  const expectedModel = isWindy ? windyTemplate.model(req.source.view) : null;
  const weatherKind = isWindy ? windyTemplate.layer(req.source.view.overlay).kind : null;
  let currentTimestamp = null;
  const accumulationHours = weatherKind === 'accumulation' ? req.source.view.forecast_minutes / 60 : null;
  if (weatherKind === 'accumulation' && (!Number.isInteger(accumulationHours) || accumulationHours < 1 || accumulationHours > 168)) throw new Error('invalid capture limits');
  if (!isWindy) await send('Network.setBlockedURLs', {urls: ['http://*', 'https://*', 'file://*', 'ftp://*', 'ws://*', 'wss://*']});
  await send('Emulation.setDeviceMetricsOverride', {width: req.width, height: req.height, deviceScaleFactor: 1, mobile: false});
  if (isWindy) {
    await send('Page.navigate', {url: windyTemplate.url(req.source.view)});
    let ready = false;
    // Per-job login (no persistent profile): the private profile dies with the job.
    // A session that expires or drops mid-load shows the login icon again and is
    // re-submitted (bounded by premiumStep's login budget); never falls back to public.
    const premium = {logins: 0, notPremium: 0, stuck: 0};
    for (let attempt = 0; attempt < 60; attempt++) {
      const result = await send('Runtime.evaluate', {
        expression: windyTemplate.statusExpression(req.source.view.overlay), returnByValue:true});
      let state;
      try { state = JSON.parse(result.result?.value); } catch {}
      if (req.source.view.require_premium && state) {
        const step = windyTemplate.premiumStep(state, premium.logins);
        if (step === 'rejected') throw new Error('Windy login rejected');
        premium.notPremium = step === 'not_premium' ? premium.notPremium + 1 : 0;
        if (premium.notPremium >= 6) throw new Error('Windy account has no Premium');
        premium.stuck = step === 'wait' && state.loginVisible ? premium.stuck + 1 : 0;
        if (premium.stuck >= 20) throw new Error('Windy login did not complete');
        // Let the app render before clicking its login control.
        if (step === 'login' && (attempt < 10 || !(state.canvases > 0))) { await sleep(500); continue; }
        if (step === 'login') {
          await login(send, req.source.view.credentials);
          premium.logins++;
          continue;
        }
        if (step !== 'ready') { await sleep(500); continue; }
        if (req.verify === true) {
          process.stderr.write(JSON.stringify({event: 'premium_verify', premium: true}) + '\n');
          return;
        }
      }
      if (state && (state.overlay !== req.source.view.overlay || state.model !== expectedModel)) {
        await send('Runtime.evaluate', {expression: windyTemplate.selectExpression(req.source.view)});
        await sleep(500); continue;
      }
      if (attempt >= 20 && state && !state.noData && state.canvases > 0 && state.tilesLoaded > 0 && state.tilesPending === 0 && state.overlay === req.source.view.overlay && state.model === expectedModel) {
        ready = true; break;
      }
      await sleep(500);
    }
    if (req.verify === true) throw new Error('Windy login did not complete');
    if (!ready) throw new Error('Windy requested layer unavailable');
    for (let i = 0; inflight.size || Date.now() - networkChanged < 1500; i++) {
      if (i > 60) throw new Error('Windy map requests did not settle');
      await sleep(250);
    }
    await send('Runtime.evaluate', {expression: windyTemplate.ENSURE_CLEAN_EXPRESSION});
    if (!steps) {
      const raw = await send('Runtime.evaluate', {expression: windyTemplate.calendarExpression(req.source.view), returnByValue:true});
      let calendar; try { calendar = JSON.parse(raw.result?.value); } catch {}
      currentTimestamp = stepPlan.currentWeather(calendar, weatherKind);
      if (accumulationHours !== null && !(calendar?.timestamps?.some(t => Number.isSafeInteger(t) && t >= currentTimestamp + accumulationHours * 3600000)))
        throw new Error('weather range unavailable');
      await send('Runtime.evaluate', {expression: windyTemplate.setTimestampExpression(currentTimestamp,req.source.view.overlay)});
      if (accumulationHours !== null) await send('Runtime.evaluate', {expression:`window.W.store.set('acRange',${accumulationHours})`});
      const tracker = stepPlan.settleTracker(STEP_SETTLE_MS);
      const deadline = stepPlan.stepDeadline(Date.now(), HOST_START + HOST_DEADLINE_MS - 10000, STEP_DEADLINE_MS);
      for (;;) {
        const r = await stepPlan.withinDeadline(send('Runtime.evaluate', {expression:windyTemplate.statusExpression(req.source.view.overlay),returnByValue:true}), deadline);
        let state; try { state = JSON.parse(r.result?.value); } catch {}
        const quiet = stepPlan.stepQuiet(state, currentTimestamp, req.source.view.overlay, inflight.size, expectedModel)
          && (accumulationHours === null || state.acRange === accumulationHours);
        if (tracker.observe(Date.now(), quiet, networkChanged)) break;
        await stepPlan.withinDeadline(sleep(50), deadline);
      }
    }
  } else {
    if (alpha) await send('Emulation.setDefaultBackgroundColorOverride', {color: {r: 0, g: 0, b: 0, a: 0}});
    const {frameTree} = await send('Page.getFrameTree');
    await send('Page.setDocumentContent', {frameId: frameTree.frame.id, html: req.source.document});
    await send('Runtime.evaluate', {expression: 'document.fonts.ready', awaitPromise: true});
  }
  // MOV is spooled to a private, bounded file so it can be validated before any
  // byte reaches stdout; nothing is published for a stripped/short encode.
  const pixFmt = alpha ? 'yuva420p' : 'yuv420p';
  const spool = path.join(profile, 'mv-spool.mov');
  const SPOOL_MAX = 512 * 1024 * 1024;
  const encoder = launch(req.ffmpeg, encoderArgs(req.fps, conform, pixFmt, SPOOL_MAX, spool),
    {stdio: ['pipe', 'ignore', 'ignore']});
  const encoderExit = new Promise((resolve, reject) => {
    encoder.on('error', () => reject(new Error('encoder launch failed')));
    encoder.on('exit', (code, signal) => code === 0 && !signal ? resolve() : reject(new Error('encoder failed')));
  });
  encoderExit.catch(() => {});
  const inputComplete = finished(encoder.stdin, {readable: false});
  inputComplete.catch(() => {});
  const expectedOverlay = isWindy ? req.source.view.overlay : null;
  const evalJson = async expression => {
    const r = await send('Runtime.evaluate', {expression, returnByValue: true});
    if (r.exceptionDetails) return null;
    try { return JSON.parse(r.result?.value); } catch { return null; }
  };
  const screenshot = async () => {
    const result = await send('Page.captureScreenshot', {format: 'png', captureBeyondViewport: false});
    if (!result.data || result.data.length > 15 * 1024 * 1024) throw new Error('screenshot limit');
    return Buffer.from(result.data, 'base64');
  };
  const writeFrame = async png => { if (!encoder.stdin.write(png)) await once(encoder.stdin, 'drain'); };
  // Windy-only: re-assert the hide style (Windy may replace head/style) and fail the
  // capture if any known chrome is still rendered. One evaluate pair per call.
  const assertClean = async () => {
    if (!isWindy) return;
    await send('Runtime.evaluate', {expression: windyTemplate.ENSURE_CLEAN_EXPRESSION});
    const r = await send('Runtime.evaluate', {expression: windyTemplate.CHROME_VISIBLE_EXPRESSION, returnByValue: true});
    if (r.exceptionDetails || typeof r.result?.value !== 'string' || r.result.value !== '') throw new Error('Windy page chrome visible in capture');
  };
  let written = 0;
  let report = {capture: req.capture};
  const previewPath = req.preview_path;
  const previewEnabled = isWindy && req.preview === true && typeof previewPath === 'string';
  const previewFrames = [];
  const PREVIEW_MAX_FRAMES = 24, PREVIEW_MAX_BYTES = 1536 * 1024;
  let previewBytes = 0, previewSession, previewFailed = false;
  // Retain sampled compressed frames only through encoding. Never put a CDP
  // conversion between real-time samples. If full, discard the whole proxy.
  let sampleBytes = 0;
  const samples = [];
  const keepPreview = async (png, timestamp, duration) => {
    if (!previewEnabled || previewFailed || previewFrames.length >= PREVIEW_MAX_FRAMES) return;
    try {
      const deadline = Math.min(Date.now() + 1500, HOST_START + HOST_DEADLINE_MS - 10000);
      stepPlan.checkDeadline(Date.now(), deadline);
      const bounded = p => stepPlan.withinDeadline(p, deadline);
      if (!previewSession) {
        const {targetId: previewTarget} = await bounded(cdp.send('Target.createTarget', {url:'about:blank', background:true}));
        previewSession = (await bounded(cdp.send('Target.attachToTarget', {targetId:previewTarget, flatten:true}))).sessionId;
        await bounded(cdp.send('Page.enable', {}, previewSession));
      }
      const dataUrl = 'data:image/png;base64,' + png.toString('base64');
      const expression = `(async()=>{const i=new Image();i.src=${JSON.stringify(dataUrl)};await i.decode();const c=document.createElement('canvas');c.width=480;c.height=270;const x=c.getContext('2d',{alpha:false});x.drawImage(i,0,0,480,270);return c.toDataURL('image/jpeg',0.62).split(',')[1]})()`;
      const result = await bounded(cdp.send('Runtime.evaluate', {expression, awaitPromise:true, returnByValue:true}, previewSession));
      const encoded = result.result?.value;
      if (typeof encoded !== 'string' || encoded.length > 350 * 1024) { previewFailed = true; previewFrames.length = 0; return; }
      const jpeg = Buffer.from(encoded, 'base64');
      if (!jpeg.length || jpeg.length > 256 * 1024 || previewBytes + jpeg.length > PREVIEW_MAX_BYTES) { previewFailed = true; previewFrames.length = 0; return; }
      previewBytes += jpeg.length;
      previewFrames.push({image_base64: jpeg.toString('base64'), duration_ms: duration,
        ...(timestamp === null ? {} : {weather_timestamp_ms: timestamp, ...(expectedOverlay === 'radar' ? {radar_timestamp_ms:timestamp} : {})})});
    } catch { previewFailed = true; previewFrames.length = 0; /* Preview is best effort; never fail the capture. */ }
  };
  if (steps) {
    // Radar STEP loop: drive the page's own timeline, never wall-clock recording.
    if (isWindy) {
      // Windy radar is WebGL: without a GL backend the layer renders empty, so fail loudly.
      const gl = await send('Runtime.evaluate', {expression: windyTemplate.WEBGL_EXPRESSION, returnByValue: true});
      if (gl.result?.value !== true) throw new Error('radar layer did not render (GL unavailable?)');
    }
    const calendar = isWindy ? await evalJson(windyTemplate.calendarExpression(req.source.view)) : null;
    const timeline = isWindy
      ? stepPlan.weatherSteps(calendar, {...req.source.view, max_steps:req.max_steps}, weatherKind)
      : stepPlan.selectSteps(await evalJson(windyTemplate.CALENDAR_EXPRESSION), req.max_steps);
    const weatherAnchor = isWindy ? stepPlan.currentWeather(calendar, weatherKind) : Infinity;
    const shots = [];
    const phaseDeadline = HOST_START + HOST_DEADLINE_MS - 10000;
    const statusExpr = windyTemplate.statusExpression(expectedOverlay ?? 'radar',isWindy);
    let previousClock;
    for (const t of timeline) {
      let displayedClock;
      // Every awaited call of this step races min(step budget, phase cutoff), so a
      // stalled page fails the job instead of overrunning on per-command timeouts.
      const deadline = stepPlan.stepDeadline(Date.now(), phaseDeadline, STEP_DEADLINE_MS);
      const bounded = p => stepPlan.withinDeadline(p, deadline);
      const quietNow = async () => {
        const state = await bounded(evalJson(statusExpr));
        if (state && state.canvases === 0) throw new Error('radar layer did not render (GL unavailable?)');
        if (state && isWindy && req.source.view.require_premium && windyTemplate.premiumStep(state, Infinity) !== 'ready')
          throw new Error('Windy Premium session lost');
        // Request state alone does not prove the displayed map advanced. The
        // visible clock remains in the DOM beneath the capture-only style.
        if (weatherKind === 'observed') {
          displayedClock = state?.time?.split(' - ')[0]?.trim();
          if (!displayedClock || displayedClock === previousClock) return false;
        }
        return stepPlan.stepQuiet(state, t, expectedOverlay, inflight.size, expectedModel);
      };
      // The settling window starts at the set: a previous step's network activity
      // never counts towards this one.
      const tracker = stepPlan.settleTracker(STEP_SETTLE_MS);
      networkChanged = Date.now();
      await bounded(send('Runtime.evaluate', {expression: windyTemplate.setTimestampExpression(t, expectedOverlay)}));
      networkChanged = Date.now();
      let png;
      for (;;) {
        const quiet = await quietNow();
        stepPlan.checkDeadline(Date.now(), deadline);
        if (tracker.observe(Date.now(), quiet, networkChanged)) {
          // Revalidate immediately before and right after the screenshot; any
          // change (new tiles, timestamp moved, network activity) restarts settling.
          const mark = networkChanged;
          if (await quietNow() && networkChanged === mark) {
            stepPlan.checkDeadline(Date.now(), deadline);
            await bounded(assertClean());
            const shot = await bounded(screenshot());
            if (await quietNow() && networkChanged === mark) {
              stepPlan.checkDeadline(Date.now(), deadline);
              png = shot;
              break;
            }
          }
          tracker.reset();
        }
        await bounded(sleep(50));
      }
      previousClock = displayedClock;
      shots.push({t, png, hash: crypto.createHash('sha256').update(png).digest('hex')});
    }
    const {kept, dropped} = stepPlan.dedupe(shots);
    const keptTimestamps = kept.map(k => k.t);
    const plan = stepPlan.planFrames({timestamps: keptTimestamps, timing: req.timing,
      frameMs: req.frame_ms, endHoldMs: req.end_hold_ms, fps: req.fps});
    if (previewEnabled) {
      // Include both ends even for the 48-step maximum. Sum the encoded
      // repeats, not the radar wall-clock intervals, for sampled playback.
      const size = Math.min(kept.length, PREVIEW_MAX_FRAMES);
      const selected = Array.from({length:size}, (_,i)=>Math.round(i*(kept.length-1)/(size-1)));
      for (let j = 0; j < selected.length; j++) {
        const idx = selected[j], end = selected[j + 1] ?? kept.length;
        const count = plan.counts.slice(idx, end).reduce((a, b) => a + b, 0);
        await keepPreview(kept[idx].png, kept[idx].t, Math.round(count * 1000 / req.fps));
      }
      if (previewFailed || previewFrames.length !== selected.length) { previewFailed = true; previewFrames.length = 0; }
    }
    for (let i = 0; i < kept.length; i++)
      for (let r = 0; r < plan.counts[i]; r++) { await writeFrame(kept[i].png); written++; }
    report = {capture: 'steps', steps_found: timeline.length, steps_kept: kept.length,
      steps_dropped_duplicate: dropped, timing: req.timing, frame_ms: req.frame_ms,
      end_hold_ms: req.end_hold_ms, hold_frames: plan.holdFrames,
      model: expectedModel, weather_start_ms: keptTimestamps[0], weather_end_ms: keptTimestamps[keptTimestamps.length - 1],
      forecast_steps: keptTimestamps.filter(t => t > weatherAnchor).length,
      ...(!isWindy || expectedOverlay === 'radar' ? {radar_start_ms: keptTimestamps[0], radar_end_ms: keptTimestamps[keptTimestamps.length - 1]} : {})};
  } else for (let i = 0, start = performance.now(); i < req.frames; i++) {
    // Authored templates can expose this hook for deterministic capture.
    if (isWindy) {
      const remaining = start + i * 1000 / req.fps - performance.now();
      if (remaining > 0) await sleep(remaining);
      const check = await send('Runtime.evaluate', {expression:windyTemplate.statusExpression(req.source.view.overlay),returnByValue:true});
      const state = JSON.parse(check.result?.value || '{}');
      if (!stepPlan.stepQuiet(state, currentTimestamp, expectedOverlay, inflight.size, expectedModel) || (accumulationHours !== null && state.acRange !== accumulationHours))
        throw new Error('Windy changed or incomplete during capture');
      if (req.source.view.require_premium && windyTemplate.premiumStep(state, Infinity) !== 'ready')
        throw new Error('Windy Premium session lost');
    }
    const tick = await send('Runtime.evaluate', {
      expression: `typeof window.mvCaptureFrame === 'function' ? window.mvCaptureFrame(${i},${req.fps}) : null`,
      awaitPromise: true, returnByValue: true});
    if (tick.exceptionDetails) throw new Error('template frame hook failed');
    await assertClean();
    const mark = networkChanged;
    const framePng = await screenshot();
    if (isWindy) {
      const state = await evalJson(windyTemplate.statusExpression(expectedOverlay));
      if (!stepPlan.stepQuiet(state, currentTimestamp, expectedOverlay, inflight.size, expectedModel) || networkChanged !== mark
          || (accumulationHours !== null && state.acRange !== accumulationHours)) throw new Error('Windy changed or incomplete during capture');
      report = {capture:req.capture, model:state.model, weather_start_ms:currentTimestamp, weather_end_ms:currentTimestamp + (accumulationHours ?? 0)*3600000, forecast_steps:0,
        ...(expectedOverlay === 'radar' ? {radar_start_ms:currentTimestamp,radar_end_ms:currentTimestamp} : {})};
    }
    // An accumulation is one interval, not a growing forecast. Hold the
    // verified picture in the encoder without polling or recapturing it.
    if (accumulationHours !== null || weatherKind === 'snapshot') {
      for (let r=0; r<req.frames; r++) { await writeFrame(framePng); written++; }
      if (previewEnabled) samples.push({png:framePng, duration:Math.round(req.frames*1000/req.fps)});
      break;
    }
    const previewStride = Math.max(1, Math.ceil(req.frames / PREVIEW_MAX_FRAMES));
    if (previewEnabled && i % previewStride === 0) {
      const count = Math.min(previewStride, req.frames - i);
      sampleBytes += framePng.length;
      if (sampleBytes > 32 * 1024 * 1024) { previewFailed = true; samples.length = 0; }
      if (!previewFailed) samples.push({png:framePng, duration:Math.round((i+count)*1000/req.fps)-Math.round(i*1000/req.fps)});
    }
    await writeFrame(framePng);
    written++;
  }
  if (written < 2 || written > stepPlan.LIMITS.maxFrames) throw new Error('invalid capture limits');
  encoder.stdin.end();
  await inputComplete;
  await encoderExit;
  for (const sample of samples) await keepPreview(sample.png, currentTimestamp, sample.duration);
  samples.length = 0;
  movColor.tagLimitedSrgb(spool);
  // Actually written frames must equal encoded frames, with real alpha.
  if (fs.statSync(spool).size >= SPOOL_MAX) throw new Error('encoded size limit');
  const planeBytes = req.width * req.height;
  const probe = await runFfmpeg(req.ffmpeg, ['-hide_banner', '-f', 'mov', '-protocol_whitelist', 'file', '-enable_drefs', '0', '-i', spool], 0);
  if (!/Video: ffv1/.test(probe.stderr) || !new RegExp('\\b' + pixFmt + '\\b').test(probe.stderr)
      || (!alpha && /yuva/.test(probe.stderr))) throw new Error('encoded format mismatch');
  // Opaque output decodes plane 0 as gray; transparent output extracts the alpha plane,
  // which fails outright when the encoder stripped it.
  const vf = alpha ? 'alphaextract,format=gray' : 'format=gray';
  // A conformed encode carries exactly the frame count the fps filter yields
  // for `written` input frames (conformedFrames); otherwise exactly `written`.
  const expected = conform === null ? written : conformedFrames(written, req.fps, conform);
  const decoded = await runFfmpeg(req.ffmpeg, ['-nostdin', '-hide_banner', '-loglevel', 'error', '-f', 'mov', '-protocol_whitelist', 'file', '-enable_drefs', '0', '-i', spool,
    '-map', '0:v:0', '-vf', vf, '-f', 'rawvideo', 'pipe:1'], planeBytes * expected + 1);
  if (decoded.code !== 0 || decoded.bytes !== planeBytes * expected) throw new Error('encoded frame count mismatch');
  await new Promise((resolve, reject) => {
    const rs = fs.createReadStream(spool);
    process.stdout.once('error', reject);
    rs.once('error', reject);
    rs.once('end', () => process.stdout.end(resolve));
    rs.pipe(process.stdout, {end: false});
  });
  try { fs.unlinkSync(spool); } catch {}
  if (previewEnabled && previewFrames.length) {
    try {
      const payload = Buffer.from(JSON.stringify({frames: previewFrames}));
      if (payload.length <= PREVIEW_MAX_BYTES * 2) {
        const fd = fs.openSync(previewPath, 'wx', 0o600);
        try { fs.writeFileSync(fd, payload); } finally { fs.closeSync(fd); }
      }
    } catch { /* The private workspace owns cleanup. */ }
  }
  process.stderr.write(JSON.stringify({event: 'capture_complete', frames: written, output_frames: expected,
    ...(conform === null ? {} : {output_cadence: conform}), ...report,
    fps: req.fps, width: req.width, height: req.height, codec: 'ffv1', alpha,
    pix_fmt: pixFmt, color: 'bt709/srgb/limited'}) + '\n');
}
// The spool encoder's argv. `-framerate fps` stamps the PNG input stream; with
// a conform cadence the `fps=num/den` filter resamples it to an exact CFR
// output and `-r num/den` sets the stream rate, so r_frame_rate and
// avg_frame_rate both equal num/den (the media player's exact cadence check).
function encoderArgs(fps, conform, pixFmt, spoolMax, spool) {
  const rate = conform === null ? null : conform.num + '/' + conform.den;
  return ['-nostdin', '-hide_banner', '-loglevel', 'error',
    '-f', 'image2pipe', '-framerate', String(fps), '-vcodec', 'png', '-i', 'pipe:0',
    '-an', '-vf', 'scale=in_range=full:out_color_matrix=bt709:out_range=tv,format=' + pixFmt + ',setparams=range=limited:color_primaries=bt709:color_trc=iec61966-2-1:colorspace=bt709'
      + (rate === null ? '' : ',fps=' + rate),
    ...(rate === null ? [] : ['-r', rate]),
    '-c:v', 'ffv1', '-threads', '2', '-pix_fmt', pixFmt,
    '-color_primaries', 'bt709', '-color_trc', 'iec61966-2-1', '-colorspace', 'bt709', '-color_range', 'tv',
    '-fs', String(spoolMax), '-y', '-f', 'mov', spool];
}
// Frames ffmpeg's fps filter (round=near, eof_action=round) emits for `input`
// frames at integer `fps`: the input lasts input/fps s, rounded to the nearest
// output frame with ties up: floor(input*num/(fps*den) + 1/2). BigInt keeps it
// exact. Mirrors OutputCadence::conformed_frames (capture.rs).
function conformedFrames(input, fps, conform) {
  const numer = BigInt(input) * BigInt(conform.num);
  const denom = BigInt(fps) * BigInt(conform.den);
  return Number((2n * numer + denom) / (2n * denom));
}
// Submit the Windy login form over the private CDP pipe. The credential arrives
// only on this process's stdin; it is never logged or written to disk by us.
async function login(send, credentials) {
  if (!credentials) throw new Error('authenticated Windy session required');
  await send('Runtime.evaluate', {expression:"document.querySelector('.rhpane__top-icons__login')?.click()"});
  let formReady = false;
  for (let j = 0; j < 20; j++) {
    const form = await send('Runtime.evaluate', {expression:"!!document.querySelector('#email') && !!document.querySelector('#password')",returnByValue:true});
    if (form.result?.value) { formReady = true; break; }
    await sleep(250);
  }
  if (!formReady) throw new Error('Windy login form unavailable');
  const expression = `(()=>{const setter=Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set;
    for(const [id,value] of [['email',${JSON.stringify(credentials.username)}],['password',${JSON.stringify(credentials.password)}]]){
      const input=document.getElementById(id);setter.call(input,value);input.dispatchEvent(new Event('input',{bubbles:true}));input.dispatchEvent(new Event('change',{bubbles:true}));}
    document.querySelector('#submitLogin')?.click();})()`;
  await send('Runtime.evaluate', {expression});
  await sleep(2000);
}
// Run ffmpeg to completion, counting stdout bytes (capped) and keeping bounded stderr.
function runFfmpeg(bin, args, cap) {
  return new Promise((resolve, reject) => {
    const p = launch(bin, args, {stdio: ['ignore', 'pipe', 'pipe']});
    let bytes = 0; let stderr = '';
    p.stdout.on('data', c => { bytes += c.length; if (cap && bytes > cap) p.kill('SIGKILL'); });
    p.stderr.on('data', c => { if (stderr.length < 65536) stderr += c.toString('latin1'); });
    p.on('error', () => reject(new Error('encoder launch failed')));
    p.on('close', code => resolve({code, bytes, stderr}));
  });
}
const timeout = setTimeout(() => { cleanup().finally(() => process.exit(124)); }, 120000);
main().then(async () => { clearTimeout(timeout); await cleanup(); process.exitCode = 0; })
  .catch(async error => { clearTimeout(timeout);
    const safe = new Set(['authenticated Windy session required','Windy login form unavailable','Windy login rejected',
      'Windy account has no Premium','Windy login did not complete','Windy Premium session lost','Windy requested layer unavailable','Windy map requests did not settle','Windy changed or incomplete during capture',
      'Windy history requires Premium','radar layer did not render (GL unavailable?)','radar step did not settle','radar timeline unavailable','weather timeline unavailable','weather range unavailable','invalid Windy model','unsupported overlay',
      'radar loop has fewer than 2 distinct frames','Windy page chrome visible in capture','step loop exceeds frame cap']);
    process.stderr.write((safe.has(error.message) ? error.message : 'capture failed') + '\n');
    await cleanup(); process.exitCode = 1;
  });
