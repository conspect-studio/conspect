/*
 * Conspect Cast receiver: capability probe, engine clock and tick-to-present latency (ADR-0114 slice 2).
 * Plain script, no build step, ES5 syntax only (Chromecast firmware runs old Chrome: one unknown syntax form stops
 * the whole script). Loaded by index.html BEFORE receiver.js; it only defines window.ConspectProbe and does nothing
 * until receiver.js calls ConspectProbe.start(...). If this file fails to load, receiver.js plays HLS as before.
 *
 * What it does for one load (one attachment; HLS is the only rung of this slice):
 *  - feature tests (wt, mse, vdec, vdec_hw, adec, rtc, rtc_h264, rtc_opus, rvfc, frames), POST /cast/<token>/ladder
 *    with them, and remembers the engine's answer (attach.rung = "hls"; nothing else exists yet);
 *  - the NTP-style clock offset to the engine from each ladder call (t0 sent, t1 received, t2 answered, t3 back),
 *    best of the last 8 by error bound, a clock-only call every 30 s, "unavailable" above 250 ms;
 *  - tick-to-present latency: for each presented frame its engine wall time (Shaka's date-time of the playhead,
 *    moved by the frame's distance from it; the playlist's EXT-X-PROGRAM-DATE-TIME is the engine epoch) against the time it was
 *    shown, moved onto the engine clock. Method "frame" (requestVideoFrameCallback), else "playhead" (currentTime
 *    every 100 ms), else "unavailable". Windows of 5 s from 3 s after the first frame; a sample outside 0..60 s is
 *    invalid; more than 5 invalid in a window make the method "unavailable" for the rest of the load;
 *  - first_frame_ms: from the LOAD to the first presented frame, on the monotonic clock only;
 *  - a frame-counting stall watchdog (rVFC, else getVideoPlaybackQuality): no frame for 2 s while playing is
 *    "stalled". On HLS it only reports; there is no rung below HLS to step down to.
 * Every clock here is monotonic (performance.timeOrigin + performance.now()), never Date.now().
 * No secrets: the token is only ever part of the base URL receiver.js passes in, and is never logged.
 */
(function (root) {
  'use strict';

  var CLOCK_KEEP = 8;                 // samples kept for the offset estimate
  var CLOCK_MAX_ERROR_US = 250000;    // best error above this: clock unavailable
  var CLOCK_EVERY_MS = 30000;         // clock-only ladder call period
  var WARMUP_MS = 3000;               // latency starts this long after the first frame
  var WINDOW_MS = 5000;               // latency window
  var MAX_LATENCY_MS = 60000;         // sanity: a sample is valid in 0..60 s
  var MAX_INVALID = 5;                // more invalid samples than this in a window: unavailable for the load
  var PLAYHEAD_EVERY_MS = 100;
  var STALL_MS = 2000;                // no presented frame for this long: stalled
  var QUALITY_EVERY_MS = 250;
  var MAX_H264 = 8;
  var SKIP_KEY = 'conspect.cast.skip';
  var LOG = '[conspect-cast]';

  var P = {};

  function info() {
    var a = Array.prototype.slice.call(arguments);
    a.unshift(LOG);
    try { console.info.apply(console, a); } catch (e) { /* console missing */ }
  }

  /** The origin (ms since the Unix epoch) of performance.now(): timeOrigin, else navigationStart, else 0. */
  function originMs(perf) {
    perf = perf || root.performance;
    if (!perf) { return 0; }
    return typeof perf.timeOrigin === 'number' ? perf.timeOrigin : (perf.timing && perf.timing.navigationStart) || 0;
  }
  P.originMs = originMs;

  /**
   * Monotonic wall-like clock in microseconds (origin + performance.now()), or null without performance.now. Every
   * receiver time (LOAD, ladder t0/t3, presented frames) is on this one clock.
   */
  function monoUs(perf) {
    perf = perf || root.performance;
    if (!perf || typeof perf.now !== 'function') { return null; }
    return (originMs(perf) + perf.now()) * 1000;
  }
  P.monoUs = monoUs;

  /** Milliseconds on a monotonic clock for deadlines (performance.now, else Date.now). */
  function monoMs() {
    var perf = root.performance;
    return perf && typeof perf.now === 'function' ? perf.now() : Date.now();
  }

  // ---------------------------------------------------------------- clock offset (pure)

  /** The offset estimator of ADR-0114 decision 2 ("Receiver clock"). All times in microseconds. */
  function Clock() { this.samples = []; this.generation = null; }
  /**
   * Add one exchange. Returns true when the engine's epoch was stepped since the last sample (a new
   * epoch_generation): the caller then discards its latency samples. Older samples are dropped too, because they
   * describe the old epoch.
   */
  Clock.prototype.add = function (t0, t1, t2, t3, generation) {
    var stepped = this.generation !== null && generation !== this.generation;
    if (stepped) { this.samples = []; }
    this.generation = generation;
    if (![t0, t1, t2, t3].every(function (t) { return typeof t === 'number' && isFinite(t); })) { return stepped; }
    if (t3 < t0) { return stepped; }
    var offset = ((t1 - t0) + (t2 - t3)) / 2;
    var error = ((t3 - t0) - (t2 - t1)) / 2;
    if (error < 0) { error = 0; }
    this.samples.push({ offset: offset, error: error });
    if (this.samples.length > CLOCK_KEEP) { this.samples.shift(); }
    return stepped;
  };
  /** The sample with the smallest error bound of the last 8, or null. */
  Clock.prototype.best = function () {
    var best = null;
    for (var i = 0; i < this.samples.length; i++) {
      if (best === null || this.samples[i].error < best.error) { best = this.samples[i]; }
    }
    return best;
  };
  /** {offset_us, error_us} when usable, else null ("unavailable"). */
  Clock.prototype.usable = function () {
    var best = this.best();
    return best !== null && best.error <= CLOCK_MAX_ERROR_US ? { offset_us: best.offset, error_us: best.error } : null;
  };
  Clock.prototype.reset = function () { this.samples = []; this.generation = null; };
  P.Clock = Clock;

  // ---------------------------------------------------------------- latency windows (pure)

  function percentile(sorted, p) {
    if (sorted.length === 0) { return null; }
    var i = Math.ceil(p * sorted.length) - 1;
    return sorted[Math.max(0, Math.min(sorted.length - 1, i))];
  }
  P.percentile = percentile;

  /** Tick-to-present latency of one attachment. `method`: 'frame' | 'playhead' | 'unavailable'. */
  function Latency(method) {
    this.method = method;
    this.locked = method === 'unavailable';
    this.mapped = null;    // null: no frame yet; false: the last frame had no date-time mapping
    this.reset();
  }
  /** A new measurement start (first frame, an epoch step): the warm-up and the window restart. */
  Latency.prototype.reset = function (firstFrameUs) {
    this.startUs = typeof firstFrameUs === 'number' ? firstFrameUs + WARMUP_MS * 1000 : null;
    this.last = null;      // a figure of the old measurement (an old epoch generation) is never reported
    this.windowStartUs = null;
    this.values = [];
    this.invalid = 0;
  };
  /**
   * One frame: shown at `presentUs` (receiver monotonic), engine wall time `frameWallUs`, clock `clock`
   * ({offset_us, error_us} or null). Returns the finished window's stats when this sample closed one.
   */
  Latency.prototype.sample = function (presentUs, frameWallUs, clock) {
    this.mapped = typeof frameWallUs === 'number' && isFinite(frameWallUs);
    if (this.locked || this.startUs === null || presentUs < this.startUs) { return null; }
    if (this.windowStartUs === null) { this.windowStartUs = presentUs; }
    if (clock && typeof frameWallUs === 'number' && isFinite(frameWallUs)) {
      var ms = (presentUs + clock.offset_us - frameWallUs) / 1000;
      if (ms >= 0 && ms <= MAX_LATENCY_MS) { this.values.push(ms); } else { this.invalid += 1; }
      if (this.invalid > MAX_INVALID) {
        this.locked = true;
        this.method = 'unavailable';
        this.last = null;
        info('latency unavailable for this load:', this.invalid, 'invalid samples in one window');
        return null;
      }
    }
    if (presentUs - this.windowStartUs < WINDOW_MS * 1000) { return null; }
    var done = null;
    if (this.values.length > 0 && clock) {
      var sorted = this.values.slice().sort(function (a, b) { return a - b; });
      done = {
        median: Math.round(percentile(sorted, 0.5)), p95: Math.round(percentile(sorted, 0.95)),
        samples: sorted.length, method: this.method, clock_error_ms: Math.round(clock.error_us / 1000)
      };
    }
    this.last = done;
    this.windowStartUs = presentUs;
    this.values = [];
    this.invalid = 0;
    return done;
  };
  P.Latency = Latency;

  /** The method a device allows: 'frame' with rVFC, else 'playhead', else 'unavailable'. */
  P.methodFor = function (hasRvfc, hasAbsoluteTime) {
    if (!hasAbsoluteTime) { return 'unavailable'; }
    return hasRvfc ? 'frame' : 'playhead';
  };

  // ---------------------------------------------------------------- stall watchdog

  /**
   * Counts presented frames (rVFC callbacks, else getVideoPlaybackQuality() totalVideoFrames - droppedVideoFrames:
   * totalVideoFrames alone also counts dropped frames) and calls onChange(stalled)
   * when no frame was presented for 2 s while the element plays, and again when frames come back. The later rungs
   * use the same helper for their step-down; on HLS it only reports. `getVideo` returns the current element. The
   * count starts from zero for each load (a new watchdog per start()); a value lower than the last one (the element
   * restarted its counts) starts a new count and is not progress.
   * Returns {stop(), stalled(), counter}. `onFrame(now, metadata)` (optional) sees every rVFC callback,
   * `onCount(presented)` (optional) every sample of the decoder's presented count beside rVFC.
   */
  function FrameWatchdog(getVideo, onChange, onFrame, timers, onCount) {
    timers = timers || root;
    var self = this;
    var video = getVideo();
    this.counter = video && typeof video.requestVideoFrameCallback === 'function' ? 'rvfc' :
      (video && typeof video.getVideoPlaybackQuality === 'function' ? 'quality' : null);
    this.isStalled = false;
    this.lastFrameAt = monoMs();
    this.lastCount = -1;
    this.lastTime = -1;
    this.lastTimeAt = 0;
    this.lastPresented = -1;
    this.sampleEl = null;
    this.stopped = false;
    var handle = null;
    this.seenFrame = false;
    function frame(nowMs, md) {
      if (self.stopped) { return; }
      self.seenFrame = true;
      self.lastFrameAt = monoMs();
      if (self.isStalled) { self.isStalled = false; onChange(false); }
      if (onFrame) { try { onFrame(nowMs, md); } catch (e) { /* never break the loop */ } }
      arm();
    }
    function arm() {
      var v = getVideo();
      if (!self.stopped && v && typeof v.requestVideoFrameCallback === 'function') {
        try { handle = { v: v, id: v.requestVideoFrameCallback(frame) }; } catch (e) { handle = null; }
      }
    }
    if (this.counter === 'rvfc') { arm(); }
    this.timer = timers.setInterval(function () {
      if (self.stopped) { return; }
      var v = getVideo();
      if (self.counter === 'quality' && v) {
        var q = null;
        try { q = v.getVideoPlaybackQuality(); } catch (e) { q = null; }
        var n = P.presentedFrames(q);
        if (n !== null && n < self.lastCount) { self.lastCount = n; }   // counts restarted: a new count, not progress
        else if (n !== null && n > self.lastCount) {
          var first = self.lastCount < 0;
          self.lastCount = n;
          if (!first || n > 0) { self.seenFrame = true; self.lastFrameAt = monoMs(); if (self.isStalled) { self.isStalled = false; onChange(false); } }
        }
      }
      if (self.counter === 'rvfc' && v && (!handle || handle.v !== v)) { arm(); }   // CAF replaced the element
      // Cast firmware renders video on a hardware plane and stops requestVideoFrameCallback after the first frames
      // (measured, CrKey 1.56: a healthy MoQ attachment — playhead 5.3 s and moving, readyState 4, 85 decoded,
      // 0 dropped, 3.4 s buffered — was stepped down for "no frame for 2 s"). With rVFC the decoder's own
      // presented count is evidence too: it rising is progress. Only without that counter does a playhead moving
      // at about real time with the element ready count (a jump, or an audio clock carrying a frozen picture,
      // does not). Samples belong to one element: CAF replacing it starts a new baseline, never progress.
      if (self.counter === 'rvfc' && v) {
        if (self.sampleEl !== v) {
          self.sampleEl = v; self.lastPresented = -1; self.lastTime = -1; self.lastTimeAt = monoMs();
        }
        var pq = null;
        try { pq = typeof v.getVideoPlaybackQuality === 'function' ? v.getVideoPlaybackQuality() : null; } catch (e) { pq = null; }
        var presented = P.presentedFrames(pq);
        var nowT = monoMs();
        var progressed = false;
        if (presented !== null) {
          if (presented > self.lastPresented && self.lastPresented >= 0) { progressed = true; }
          self.lastPresented = presented;
          if (onCount && !v.paused) { try { onCount(presented); } catch (e) { /* never break the loop */ } }
        } else if (v.readyState >= 3 && typeof v.currentTime === 'number') {
          var dt = (nowT - self.lastTimeAt) / 1000;
          var adv = v.currentTime - self.lastTime;
          // About real time (0.5x to 2x of the wall time since the last sample): playing, not a seek or a halt.
          if (self.lastTime >= 0 && dt > 0 && adv >= dt * 0.5 && adv <= dt * 2) { progressed = true; }
        }
        if (typeof v.currentTime === 'number') { self.lastTime = v.currentTime; self.lastTimeAt = nowT; }
        if (progressed) {
          self.seenFrame = true; self.lastFrameAt = nowT;
          if (self.isStalled) { self.isStalled = false; onChange(false); }
        }
      }
      // Paused or ended is not a stall (and clears one); an element that wants to play and presents nothing for
      // 2 s is, whatever its readyState: buffer starvation is exactly what the watchdog is for. Before the first
      // frame of the load the attempt's first-frame deadline applies, not this.
      var wanted = v && !v.paused && !v.ended;
      if (!wanted || !self.seenFrame) {
        self.lastFrameAt = monoMs();
        if (self.isStalled) { self.isStalled = false; onChange(false); }
        return;
      }
      if (!self.isStalled && monoMs() - self.lastFrameAt >= STALL_MS) { self.isStalled = true; onChange(true); }
    }, QUALITY_EVERY_MS);
  }
  /** Presented frames of a VideoPlaybackQuality: totalVideoFrames - droppedVideoFrames, or null. */
  P.presentedFrames = function (q) {
    if (!q || typeof q.totalVideoFrames !== 'number') { return null; }
    var dropped = typeof q.droppedVideoFrames === 'number' ? q.droppedVideoFrames : 0;
    return Math.max(0, q.totalVideoFrames - dropped);
  };

  FrameWatchdog.prototype.stop = function () {
    this.stopped = true;
    try { root.clearInterval(this.timer); } catch (e) { /* none */ }
  };
  FrameWatchdog.prototype.stalled = function () { return this.isStalled; };
  P.FrameWatchdog = FrameWatchdog;

  // ---------------------------------------------------------------- capabilities

  /** Codec strings and picture size from master.m3u8 text: {video, audio, width, height, all}. */
  P.codecsFromMaster = function (text) {
    var out = { video: null, audio: null, width: 0, height: 0, bandwidth: 0, framerate: 0, all: [] };
    var m = /CODECS="([^"]+)"/.exec(text || '');
    if (m) {
      var parts = m[1].split(',');
      for (var i = 0; i < parts.length; i++) {
        var c = parts[i].replace(/^\s+|\s+$/g, '');
        if (!c) { continue; }
        out.all.push(c);
        if (/^(avc[13]|hvc1|hev1|av01|vp09)\./.test(c) && !out.video) { out.video = c; }
        if (/^(mp4a|opus|ac-3|ec-3)/.test(c) && !out.audio) { out.audio = c; }
      }
    }
    var r = /RESOLUTION=(\d+)x(\d+)/.exec(text || '');
    if (r) { out.width = parseInt(r[1], 10); out.height = parseInt(r[2], 10); }
    var b = /[:,]BANDWIDTH=(\d+)/.exec(text || '');
    if (b) { out.bandwidth = parseInt(b[1], 10); }
    var f = /FRAME-RATE=([0-9.]+)/.exec(text || '');
    if (f) { out.framerate = parseFloat(f[1]); }
    return out;
  };

  /** Rungs in the device's failure memory: {rung: seconds left}, expired entries dropped. */
  P.readSkip = function (storage, nowMs) {
    var out = {};
    try {
      var raw = storage && storage.getItem(SKIP_KEY);
      var map = raw ? JSON.parse(raw) : {};
      // A failure another receiver build remembered is not this build's evidence (a watchdog fix must not wait
      // out a memory its predecessor wrote).
      if (map.build !== P.BUILD) { return out; }
      for (var k in map) {
        if (Object.prototype.hasOwnProperty.call(map, k) && /^(srt|moq|webrtc)$/.test(k) && typeof map[k] === 'number') {
          var left = Math.round((map[k] - nowMs) / 1000);
          if (left > 0) { out[k] = Math.min(left, 86400); }
        }
      }
    } catch (e) { /* no storage */ }
    return out;
  };

  /** A manual choice forgets the failure memory of `rung` (every rung when null): the viewer asked to retry it. */
  P.forgetFailure = function (storage, rung) {
    try {
      var raw = storage && storage.getItem(SKIP_KEY);
      var map = raw ? JSON.parse(raw) : {};
      if (rung) { delete map[rung]; } else { map = {}; }
      storage.setItem(SKIP_KEY, JSON.stringify(map));
    } catch (e) { /* no storage */ }
  };

  /** Remember that `rung` failed: skip it for `seconds`. HLS is never remembered. */
  P.rememberFailure = function (storage, rung, seconds, nowMs) {
    if (!/^(srt|moq|webrtc)$/.test(rung)) { return; }
    try {
      var raw = storage.getItem(SKIP_KEY);
      var map = raw ? JSON.parse(raw) : {};
      if (map.build !== P.BUILD) { map = { build: P.BUILD }; }
      map[rung] = nowMs + seconds * 1000;
      storage.setItem(SKIP_KEY, JSON.stringify(map));
    } catch (e) { /* no storage */ }
  };

  function settle(promise, cb) {
    var done = false;
    var once = function (v) { if (!done) { done = true; cb(v); } };
    try {
      promise.then(function (r) { once(r && r.supported === true ? 'supported' : 'unsupported'); },
        function () { once('unsupported'); });
    } catch (e) { once('unsupported'); }
    setTimeout(function () { once('unsupported'); }, 2000);
  }

  /**
   * The video codecs this receiver decodes through MSE (the HLS and MoQ rungs), tested with the exact codec strings
   * the engine can encode, best first: HEVC Main (hvc1/hev1, level 4.1 then 5.1) and H.264 High/Main. Returns the
   * family names it accepts, in preference order ('hevc', 'h264'); never guessed from the user agent.
   */
  var MSE_PROBES = [
    { family: 'hevc', codecs: ['hvc1.1.6.L123.B0', 'hev1.1.6.L123.B0', 'hvc1.1.6.L153.B0'] },
    { family: 'h264', codecs: ['avc1.640028', 'avc1.4d4028', 'avc1.42e01f'] }
  ];
  P.mseVideo = function (env) {
    var out = [];
    var MS = env.MediaSource;
    if (!MS || typeof MS.isTypeSupported !== 'function') { return out; }
    for (var i = 0; i < MSE_PROBES.length; i++) {
      for (var j = 0; j < MSE_PROBES[i].codecs.length; j++) {
        var ok = false;
        try { ok = MS.isTypeSupported('video/mp4; codecs="' + MSE_PROBES[i].codecs[j] + '"') === true; } catch (e) { ok = false; }
        if (ok) { out.push(MSE_PROBES[i].family); break; }
      }
    }
    return out;
  };

  /**
   * A confirmer for the MSE families: `fn(families, cb)` calls cb with the families the device decodes `supported`
   * AND `smooth` per navigator.mediaCapabilities.decodingInfo (media-source, this stream's size, 30 fps), in the
   * same order. H.264 is never dropped (the floor; Chromecast firmware answers it reliably). null when there is
   * nothing to confirm (no HEVC listed). Without the API, HEVC is dropped: an unconfirmed HEVC is not offered.
   */
  // The HEVC rendition the engine offers a cast is the run's own HEVC encode of the same picture: Main profile,
  // 8-bit 4:2:0 (every engine HEVC encoder), at the stream's size and rate. The confirmation asks for Main at
  // level 5.1 (L153), the highest level any 1080p/4K encode of this engine signals, so a device that is smooth at
  // it is smooth at the real (lower or equal) level; the size, bit rate and frame rate are the stream's own, read
  // from master.m3u8 (RESOLUTION, BANDWIDTH, FRAME-RATE), never assumed.
  var HEVC_CONFIRM_CODEC = 'hvc1.1.6.L153.B0';
  P.confirmMseVideo = function (env, size) {
    // Without the stream's own figures there is nothing honest to ask: no HEVC.
    if (!(size.bitrate > 0) || !(size.framerate > 0) || !(size.codedWidth > 0) || !(size.codedHeight > 0)) {
      return function (families, cb) { cb(families.filter(function (f) { return f !== 'hevc'; }), families.indexOf('hevc') >= 0 ? 'no-stream-figures' : null); };
    }
    return function (families, cb) {
      var MC = env.navigator && env.navigator.mediaCapabilities;
      var out = [];
      var left = 0;
      var answered = false;
      var keep = {};
      var why = null;
      function finish() { if (!answered) { answered = true; for (var i = 0; i < families.length; i++) { if (keep[families[i]]) { out.push(families[i]); } } cb(out, why); } }
      for (var i = 0; i < families.length; i++) {
        var family = families[i];
        if (family !== 'hevc') { keep[family] = true; continue; }
        if (!MC || typeof MC.decodingInfo !== 'function') { why = 'no-api'; continue; }
        left += 1;
        (function (fam) {
          var config = { type: 'media-source', video: { contentType: 'video/mp4; codecs="' + HEVC_CONFIRM_CODEC + '"',
            width: size.codedWidth, height: size.codedHeight, bitrate: size.bitrate, framerate: size.framerate } };
          var settled = false;
          var once = function (ok, reason) { if (!settled) { settled = true; keep[fam] = ok; why = reason; left -= 1; if (left === 0) { finish(); } } };
          try {
            MC.decodingInfo(config).then(function (r) {
              var sup = !!(r && r.supported === true); var smooth = !!(r && r.smooth === true);
              once(sup && smooth, 'supported=' + (sup ? 1 : 0) + ' smooth=' + (smooth ? 1 : 0) +
                ' efficient=' + (r && r.powerEfficient === true ? 1 : 0));
            }, function () { once(false, 'rejected'); });
          } catch (e) { once(false, 'threw'); }
          setTimeout(function () { once(false, 'timeout'); }, 2000);
        }(family));
      }
      if (left === 0) { finish(); }
    };
  };

  /** The video codecs RTCRtpReceiver can take, best first ('hevc' as H265, 'h264'). */
  P.rtcVideo = function (env) {
    var out = [];
    try {
      var caps = env.RTCRtpReceiver && env.RTCRtpReceiver.getCapabilities && env.RTCRtpReceiver.getCapabilities('video');
      var codecs = caps && caps.codecs ? caps.codecs : [];
      var hevc = false; var h264 = false;
      for (var i = 0; i < codecs.length; i++) {
        var m = String(codecs[i].mimeType || '').toLowerCase();
        if (m === 'video/h265') { hevc = true; }
        if (m === 'video/h264') { h264 = true; }
      }
      if (hevc) { out.push('hevc'); }
      if (h264) { out.push('h264'); }
    } catch (e) { /* none */ }
    return out;
  };

  /** H.264 profile-level-ids RTCRtpReceiver can take (at most 8, lower case, unique). */
  P.h264Profiles = function (env) {
    var out = [];
    try {
      var caps = env.RTCRtpReceiver && env.RTCRtpReceiver.getCapabilities && env.RTCRtpReceiver.getCapabilities('video');
      var codecs = caps && caps.codecs ? caps.codecs : [];
      for (var i = 0; i < codecs.length && out.length < MAX_H264; i++) {
        if (!/h264$/i.test(codecs[i].mimeType || '')) { continue; }
        var m = /profile-level-id=([0-9a-fA-F]{6})/.exec(codecs[i].sdpFmtpLine || '');
        var id = m ? m[1].toLowerCase() : null;
        if (id && out.indexOf(id) < 0) { out.push(id); }
      }
    } catch (e) { /* none */ }
    return out;
  };

  function opusReceive(env) {
    try {
      var caps = env.RTCRtpReceiver && env.RTCRtpReceiver.getCapabilities && env.RTCRtpReceiver.getCapabilities('audio');
      var codecs = caps && caps.codecs ? caps.codecs : [];
      for (var i = 0; i < codecs.length; i++) { if (/opus$/i.test(codecs[i].mimeType || '')) { return true; } }
    } catch (e) { /* none */ }
    return false;
  }

  /**
   * The ES5 feature tests of the probe, for the stream `codecs` (from master.m3u8). Calls cb(caps) once, within
   * about 2 s (decoder checks are promises where they exist).
   */
  P.detectCaps = function (env, codecs, video, cb) {
    var caps = {
      // WebTransport is enough for the MoQ rung: a browser without application protocol negotiation (Chrome < 143,
      // Chromecast firmware) negotiates the MoQ version inside the SETUP instead (#690). wt_protocols reports which.
      wt: typeof env.WebTransport === 'function',
      wt_protocols: typeof env.WebTransport === 'function' && !!env.WebTransport.prototype &&
        'protocol' in env.WebTransport.prototype,
      mse: false,
      vdec: 'absent', vdec_hw: false, adec: 'absent',
      rtc: typeof env.RTCPeerConnection === 'function',
      rtc_h264: [], rtc_opus: false,
      mse_video: P.mseVideo(env), rtc_video: [],
      rvfc: !!(video && typeof video.requestVideoFrameCallback === 'function'),
      frames: video && typeof video.requestVideoFrameCallback === 'function' ? 'rvfc' :
        (video && typeof video.getVideoPlaybackQuality === 'function' ? 'quality' : null),
      srt: null
    };
    try {
      var MS = env.MediaSource;
      if (MS && typeof MS.isTypeSupported === 'function' && codecs.all.length > 0) {
        caps.mse = MS.isTypeSupported('video/mp4; codecs="' + codecs.all.join(',') + '"');
      }
    } catch (e) { caps.mse = false; }
    if (caps.rtc) { caps.rtc_h264 = P.h264Profiles(env); caps.rtc_opus = opusReceive(env); caps.rtc_video = P.rtcVideo(env); }
    var pending = 0;
    var finished = false;
    function done() { if (!finished && pending === 0) { finished = true; cb(caps); } }
    var size = { codedWidth: codecs.width || 1920, codedHeight: codecs.height || 1080 };
    if (env.VideoDecoder && typeof env.VideoDecoder.isConfigSupported === 'function' && codecs.video) {
      pending += 2;
      settle(env.VideoDecoder.isConfigSupported({ codec: codecs.video, codedWidth: size.codedWidth, codedHeight: size.codedHeight }),
        function (r) { caps.vdec = r; pending -= 1; done(); });
      settle(env.VideoDecoder.isConfigSupported({ codec: codecs.video, codedWidth: size.codedWidth, codedHeight: size.codedHeight,
        hardwareAcceleration: 'prefer-hardware' }), function (r) { caps.vdec_hw = r === 'supported'; pending -= 1; done(); });
    }
    // `isTypeSupported` only says the MSE parser knows the codec string: the Chromecast says yes to HEVC and then
    // never presents an HEVC frame (measured, CrKey 1.56). Keep a family only when the device also says it decodes
    // it smoothly at this stream's size and rate (MediaCapabilities). No answer, or no API: the family is dropped
    // (H.264 stays the floor the engine always serves).
    // Every check is registered before any starts: one that answers synchronously can never finish the probe
    // with a later check still unregistered (cb is called exactly once, with every answer in).
    var confirm = P.confirmMseVideo(env, { codedWidth: codecs.width, codedHeight: codecs.height,
      bitrate: codecs.bandwidth, framerate: codecs.framerate });
    var audio = env.AudioDecoder && typeof env.AudioDecoder.isConfigSupported === 'function' && codecs.audio;
    pending += 1;          // this function's own turn
    if (confirm) { pending += 1; }
    if (audio) { pending += 1; }
    if (confirm) {
      confirm(caps.mse_video, function (kept, why) {
        caps.mse_video = kept;
        // Why HEVC was kept or dropped (the device's own answer), at most 48 printable characters.
        if (why) { caps.hevc_check = String(why).replace(/[^\x20-\x7e]/g, '?').slice(0, 48); }
        pending -= 1; done();
      });
    }
    if (audio) {
      settle(env.AudioDecoder.isConfigSupported({ codec: codecs.audio, sampleRate: 48000, numberOfChannels: 2 }),
        function (r) { caps.adec = r; pending -= 1; done(); });
    }
    pending -= 1;
    done();
  };

  // ---------------------------------------------------------------- runtime (one load at a time)

  var run = null;   // the current load's state; replaced on every start()

  function ladderCall(r, body, onAnswer, onError) {
    if (r.stopped) { return; }
    var t0 = monoUs();
    body.clock = { t0: t0 };
    var xhr;
    try {
      xhr = new XMLHttpRequest();
      xhr.open('POST', r.base + 'ladder', true);
      xhr.setRequestHeader('Content-Type', 'application/json');
      xhr.timeout = 5000;
      xhr.onload = function () {
        if (r.stopped) { return; }
        var t3 = monoUs();
        if (xhr.status !== 200) { r.ladderStatus = xhr.status; if (onError) { onError(); } return; }
        var answer = null;
        try { answer = JSON.parse(xhr.responseText); } catch (e) { answer = null; }
        if (!answer || answer.v !== 1) { if (onError) { onError(); } return; }
        r.ladderStatus = 200;
        var c = answer.clock;
        if (c && typeof c.media_us === 'number' && typeof c.wall_unix_us === 'number') {
          r.epoch = { media_us: c.media_us, wall_unix_us: c.wall_unix_us, generation: c.epoch_generation };
        }
        if (c && typeof c.t1_unix_us === 'number' && typeof c.t2_unix_us === 'number') {
          var stepped = r.clock.add(t0, c.t1_unix_us, c.t2_unix_us, t3, c.epoch_generation);
          if (stepped) {
            info('engine epoch stepped: latency samples discarded');
            // The warm-up restarts now (not from the first frame, which is long past).
            if (r.latency.startUs !== null) { r.latency.reset(t3); }
          }
        } else if (c === null) {
          r.clock.reset();
        }
        if (onAnswer) { onAnswer(answer); }
      };
      xhr.onerror = function () { r.ladderStatus = 0; if (onError) { onError(); } };
      xhr.ontimeout = xhr.onerror;
      xhr.send(JSON.stringify(body));
    } catch (e) { r.ladderStatus = 0; if (onError) { onError(); } }
  }

  /**
   * The engine wall time (us) of the frame at element time `mediaTime`: the playlist's EXT-X-PROGRAM-DATE-TIME
   * (the engine epoch) as Shaka maps it for the playhead now (getPlayheadTimeAsDate), moved by the frame's distance
   * from the playhead: wall(frame) = date(playhead) - (currentTime - mediaTime). Measured in the harness: CAF's
   * getAbsoluteTimeForMediaTime and Shaka's getPresentationStartTimeAsDate are NOT this mapping (both about 8 s
   * off the playhead's date-time on a live HLS stream), so neither is used.
   */
  P.wallUsForMediaTime = function (playerManager, video, mediaTime) {
    if (typeof mediaTime !== 'number' || !isFinite(mediaTime) || !video) { return null; }
    try {
      var sp = typeof playerManager.getShakaPlayer === 'function' ? playerManager.getShakaPlayer() : null;
      var date = sp && typeof sp.getPlayheadTimeAsDate === 'function' ? sp.getPlayheadTimeAsDate() : null;
      var ms = date && typeof date.getTime === 'function' ? date.getTime() : NaN;
      var ct = video.currentTime;
      if (!isFinite(ms) || ms <= 0 || typeof ct !== 'number' || !isFinite(ct)) { return null; }
      return (ms / 1000 - (ct - mediaTime)) * 1e6;
    } catch (e) { return null; }
  };

  /**
   * Engine wall time (us) of engine media time `e` (us) from the last ladder `clock` pair, or null (ADR-0114
   * decision 2: wall = wall_unix_us + (E - media_us)).
   */
  P.wallUsForEngineTime = function (e) {
    var ep = run && run.epoch;
    return ep && typeof e === 'number' && isFinite(e) ? ep.wall_unix_us + (e - ep.media_us) : null;
  };

  /**
   * The engine media time E (us) a push rung expects to be presenting now, from the epoch pair and the receiver
   * clock offset; used to unwrap a 32-bit RTP time. null without both.
   */
  P.expectedEngineTimeUs = function (presentUs) {
    var ep = run && run.epoch;
    var clock = run && run.clock.usable();
    return ep && clock ? ep.media_us + (presentUs + clock.offset_us - ep.wall_unix_us) : null;
  };

  /**
   * A push rung (MoQ, WebRTC) supplies its own frame mapping: fn(mediaTime, metadata, presentUs) -> engine wall
   * time in us or null. Without it the HLS mapping (Shaka's date-time) is used.
   */
  P.setMapper = function (fn) { if (run) { run.mapper = fn || null; run.latency.mapped = null; } };

  function absoluteUs(r, mediaTime, md, presentUs) {
    if (r.mapper) {
      try { return r.mapper(mediaTime, md, presentUs); } catch (e) { return null; }
    }
    return P.wallUsForMediaTime(r.playerManager, r.video(), mediaTime);
  }

  /** What the element plays now: a stream object, or the URL of its MediaSource. */
  function playing(r) { var v = r.video(); return v ? (v.srcObject || v.currentSrc || null) : null; }

  /** After a swap the element can show the replaced picture for a while: its frames are nobody's. */
  function leftOver(r) {
    if (r.leaving !== null && r.leaving === playing(r)) { return true; }
    r.leaving = null;
    return false;
  }

  /**
   * Cast firmware can stop the frame callbacks while the picture plays. The decoder's presented count rising, from a
   * baseline taken on the new picture, then proves its first frame (within two samples).
   */
  function onDecoderCount(r, presented) {
    if (leftOver(r) || r.frames > 0) { r.countBase = null; return; }
    if (r.countBase === null || presented < r.countBase) { r.countBase = presented; return; }
    if (presented === r.countBase) { return; }
    r.frames += 1;
    if (r.firstFrameUs === null && !r.frameHeld) {
      r.firstFrameUs = monoUs();
      r.firstFrameMs = Math.max(0, Math.round((r.firstFrameUs - r.loadUs) / 1000));
      r.latency.reset(r.firstFrameUs);       // a callback can still follow and give latency figures
    }
  }

  function onPresented(r, presentUs, mediaTime, md) {
    if (leftOver(r)) { return; }
    if (r.firstFrameUs === null && !r.frameHeld) {
      r.firstFrameUs = presentUs;
      r.firstFrameMs = Math.max(0, Math.round((presentUs - r.loadUs) / 1000));
      r.latency.reset(presentUs);
    }
    r.frames += 1;
    var done = r.latency.sample(presentUs, absoluteUs(r, mediaTime, md, presentUs), r.clock.usable());
    if (done && P.onWindow) { try { P.onWindow(done); } catch (e) { /* a hook never breaks the loop */ } }
  }

  /**
   * Start probing for one load. `opts`: {base: '<origin>/cast/<token>/', master: master.m3u8 text,
   * video: function returning the media element, playerManager, storage (optional), env (optional, window)}.
   * Called by receiver.js once master.m3u8 answered 200. Any earlier load's work stops first.
   */
  P.start = function (opts) {
    P.stop();
    var env = opts.env || root;
    var video = opts.video();
    var hasAbs = !!(opts.playerManager && typeof opts.playerManager.getShakaPlayer === 'function');
    var hasRvfc = !!(video && typeof video.requestVideoFrameCallback === 'function');
    var r = {
      base: opts.base, playerManager: opts.playerManager, video: opts.video, stopped: false,
      loadUs: typeof opts.loadUs === 'number' ? opts.loadUs : monoUs(),
      clock: new Clock(), latency: new Latency(P.methodFor(hasRvfc, hasAbs)),
      firstFrameUs: null, firstFrameMs: null, rung: null, ladderStatus: null, frames: 0, epoch: null, mapper: null,
      resets: null, need: opts.need || null, reloadHls: opts.reloadHls || null,
      timers: [], watchdog: null, stalled: false, leaving: null, frameHeld: false, countBase: null
    };
    run = r;
    r.hasRvfc = hasRvfc;
    r.makeWatchdog = function () {
      r.watchdog = new FrameWatchdog(opts.video, function (stalled) {
        r.stalled = stalled;
        info(stalled ? 'no frame presented for 2 s: stalled' : 'frames presented again');
        if (stalled && P.onStall) { try { P.onStall(); } catch (e) { /* hook */ } }
      }, hasRvfc ? function (now, md) {
        var origin = originMs();
        var shown = md && typeof md.expectedDisplayTime === 'number' ? md.expectedDisplayTime : now;
        onPresented(r, (origin + shown) * 1000, md ? md.mediaTime : NaN, md);
      } : null, null, function (presented) { onDecoderCount(r, presented); });
    };
    r.makeWatchdog();
    if (!hasRvfc) {
      var last = -1;
      r.timers.push(setInterval(function () {
        var v = opts.video();
        if (!v || v.paused || v.readyState < 2) { return; }
        var t = v.currentTime;
        if (t === last) { return; }
        last = t;
        onPresented(r, monoUs(), t, null);
      }, PLAYHEAD_EVERY_MS));
    }
    var codecs = P.codecsFromMaster(opts.master);
    var storage = opts.storage;
    if (storage === undefined) { try { storage = root.localStorage; } catch (e) { storage = null; } }
    P.detectCaps(env, codecs, video, function (caps) {
      if (r.stopped) { return; }
      r.caps = caps;
      var body = {
        v: 1,
        receiver: { kind: 'web', build: P.BUILD, ua: String(env.navigator ? env.navigator.userAgent : '').slice(0, 200) },
        caps: caps,
        need: P.needNow(r),
        skip: P.readSkip(storage, Date.now()),
        failed: null
      };
      ladderCall(r, body, function (answer) {
        // The rung PLAYING is HLS until the ladder client (ladder.js) has switched; the offer is the engine's.
        var offered = answer.attach && typeof answer.attach.rung === 'string' ? answer.attach.rung : null;
        r.rung = offered === null ? null : 'hls';
        info('ladder: attach', offered, 'then', JSON.stringify(answer.then || []), 'clock', answer.clock ? 'epoch' : 'none');
        if (P.onAnswer) { try { P.onAnswer(answer); } catch (e) { info('ladder client failed:', e && e.message); } }
      });
    });
    r.timers.push(setInterval(function () { ladderCall(r, { v: 1 }); }, CLOCK_EVERY_MS));
  };

  /** Stop the current load's work (a stop, a new LOAD, a dead token). */
  P.stop = function () {
    if (!run) { return; }
    run.stopped = true;
    if (P.onStop) { try { P.onStop(); } catch (e) { /* hook */ } }
    if (run.watchdog) { run.watchdog.stop(); }
    for (var i = 0; i < run.timers.length; i++) { clearInterval(run.timers[i]); }
    run = null;
  };

  /** The `transport` part of a receiver report, or null before start(). */
  P.transport = function () {
    if (!run) { return null; }
    var clock = run.clock.usable();
    // Unavailable without a usable clock, and while the player gives no date-time mapping for the frames
    // (wallUsForMediaTime null): a method is reported only when a figure can be produced, never a guess.
    var method = clock && run.latency.mapped !== false ? run.latency.method : 'unavailable';
    return {
      rung: run.rung,
      first_frame_ms: run.firstFrameMs,
      latency_method: method,
      latency_ms: method === 'unavailable' ? null : run.latency.last,
      clock_error_ms: clock ? Math.round(clock.error_us / 1000) : null,
      resets: P.boundResets(run.resets ? run.resets() : null),
      stalled: run.stalled
    };
  };

  /** What the session must carry (decision 2, Tracks), from receiver.js's opts.need (a function) or nothing. */
  P.needNow = function (r) {
    var n = null;
    try { n = r && r.need ? r.need() : null; } catch (e) { n = null; }
    // The engine refuses strings over 32 characters in `need` (400 would cost the clock and the ladder).
    return { subtitles: !!(n && n.subtitles), audio: n && typeof n.audio === 'string' && n.audio ? n.audio.slice(0, 32) : null };
  };

  /** The current load's state (read by ladder.js: base, caps, playerManager, video(), reloadHls), or null. */
  P.ctx = function () { return run; };

  /** A full ladder call (probe body) for the ladder client: `failed` is {rung, stage, ms} or null. cb(answer|null). */
  P.call = function (failed, cb) {
    var r = run;
    if (!r || !r.caps) { cb(null); return; }
    var storage = null;
    try { storage = root.localStorage; } catch (e) { storage = null; }
    var body = {
      v: 1,
      receiver: { kind: 'web', build: P.BUILD, ua: String(root.navigator ? root.navigator.userAgent : '').slice(0, 200) },
      caps: r.caps, need: P.needNow(r), skip: P.readSkip(storage, Date.now()), failed: failed || null
    };
    ladderCall(r, body, function (answer) { cb(answer); }, function () { cb(null); });
  };

  /** resets for the report: counts and a cause of at most 32 characters (the engine drops the rest of the report). */
  P.boundResets = function (r) {
    r = r || { soft: 0, hard: 0, last: null };
    return { soft: r.soft | 0, hard: r.hard | 0, last: typeof r.last === 'string' ? r.last.slice(0, 32) : null };
  };

  /** The rung now playing (reported as transport.rung); ladder.js sets it on every switch. */
  P.setRung = function (rung) { if (run) { run.rung = rung; } };
  /** resets: function returning {soft, hard, last} for the report. */
  P.setResets = function (fn) { if (run) { run.resets = fn || null; } };
  /** The new picture is attached: only its frames count from now. */
  P.countFromHere = function () { if (run) { run.frames = 0; run.leaving = null; run.countBase = null; } };
  /** ladder.js put its own picture on the screen: it measures that rung's first frame, never HLS. */
  P.holdFirstFrame = function () { if (run) { run.frameHeld = true; } };
  /** HLS is loaded again: its first frame counts from now. */
  P.restartFirstFrame = function () {
    if (!run) { return; }
    run.frameHeld = false;
    run.firstFrameUs = null; run.firstFrameMs = null; run.loadUs = P.monoUs();
  };
  /** Presented frames since the last rearm(). */
  P.attemptFrames = function () { return run ? run.frames : 0; };
  /**
   * The picture is about to be replaced: fresh frame counters, stall state and a latency warm-up (first_frame_ms is
   * kept). Frames count again once the element plays something else than now.
   */
  P.rearm = function () {
    var r = run;
    if (!r) { return; }
    if (r.watchdog) { r.watchdog.stop(); }
    r.frames = 0;
    r.leaving = playing(r);
    r.countBase = null;
    r.stalled = false;
    r.latency.reset(null);
    r.latency.mapped = null;
    r.latency.locked = r.latency.method === 'unavailable';
    r.makeWatchdog();
  };
  /** Restart the warm-up of the latency windows from now (after the first frame of a new rung). */
  P.latencyFrom = function (us) { if (run) { run.latency.reset(us); } };

  P.BUILD = 'probe-11';
  root.ConspectProbe = P;
}(this));
