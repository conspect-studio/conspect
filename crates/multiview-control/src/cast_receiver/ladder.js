/*
 * Conspect Cast receiver: the ladder client (ADR-0114 slices 4 and 5). Plain script, ES5 syntax only. Loaded by
 * index.html after probe.js and before receiver.js. It starts nothing until probe.js has the engine's ladder answer.
 *
 * Flow per LOAD: receiver.js plays HLS exactly as before and starts probe.js; the answer names the best rung the
 * engine admitted (`attach`) and the rest (`then`). For `moq` / `webrtc` this file builds the rung's player (moq.js /
 * rtc.js, fetched only now), and hands CAF a new LOAD of the same item whose media is the rung's picture: a blob: URL
 * of the player's MediaSource (MoQ) or a placeholder URL the element hook turns into srcObject (WebRTC). Senders see
 * INTERRUPTED, BUFFERING, PLAYING and the session continues. A rung that does not show a frame within its deadline
 * (MoQ 3 s, WebRTC 3 s), a stalled picture (no frame for 2 s), a closed transport or a latency above three times the
 * target for 10 s steps down: the next ladder call carries `failed`, the engine answers with the next rung, and
 * HLS is the floor (the original LOAD is played again). A failed rung is remembered for 15 minutes. Never a step up.
 *
 * Audio: every audio track of the MoQ lease is declared to CAF (names from the master playlist's EXT-X-MEDIA rows,
 * in slot order); EDIT_TRACKS_INFO / EDIT_AUDIO_TRACKS reach receiver.js, which tells this file the active choice
 * (ConspectLadder.audioChosen). MoQ switches the subscribed audio track in place; WebRTC carries one audio track,
 * so another choice, or subtitles, moves to HLS (an operator action: no failure, no memory).
 * No secrets: lease URLs and the token are never logged.
 */
(function (root) {
  'use strict';

  var P = root.ConspectProbe;
  var L = {};
  var LOG = '[conspect-cast]';
  var DEADLINE_MS = { moq: 3000, webrtc: 3000 };
  var TARGET_MS = { moq: 1000, webrtc: 1000 };
  var REMEMBER_S = 900;
  var LATENCY_WINDOWS = 2;            // two windows of 5 s over 3x the target
  var RENEW_FRACTION = 0.6;
  var MAX_CLOSES = 3;                 // transport closes within CLOSE_WINDOW_MS before the rung is given up
  var CLOSE_WINDOW_MS = 10000;
  var MODULE_TIMEOUT_MS = 4000;

  var st = null;                      // the current load's ladder state, or null

  function info() {
    var a = Array.prototype.slice.call(arguments);
    a.unshift(LOG);
    try { console.info.apply(console, a); } catch (e) { /* console missing */ }
  }
  function nowMs() { return root.performance && root.performance.now ? root.performance.now() : Date.now(); }

  function loadScript(src, cb) {
    var done = false;
    function once(ok) { if (!done) { done = true; cb(ok); } }
    var s = document.createElement('script');
    s.src = src;
    s.onload = function () { once(true); };
    s.onerror = function () { once(false); };
    document.head.appendChild(s);
    setTimeout(function () { once(false); }, MODULE_TIMEOUT_MS);
  }

  function storage() { try { return root.localStorage; } catch (e) { return null; } }

  /** EXT-X-MEDIA TYPE=AUDIO rows of the master playlist: [{name, language}] in playlist order (the slot order). */
  L.audioRows = function (master) {
    var out = [];
    var lines = String(master || '').split('\n');
    for (var i = 0; i < lines.length; i++) {
      if (lines[i].indexOf('#EXT-X-MEDIA:') !== 0 || !/TYPE=AUDIO/.test(lines[i])) { continue; }
      var n = /NAME="([^"]*)"/.exec(lines[i]);
      var l = /LANGUAGE="([^"]*)"/.exec(lines[i]);
      out.push({ name: n ? n[1].slice(0, 64) : '', language: l ? l[1].slice(0, 16) : '' });
    }
    return out;
  };

  function rungReady(rung) {
    if (rung === 'moq') { return !!(root.ConspectMoq && root.MoqVendor); }
    return !!root.ConspectRtc;
  }

  function ensureModules(rung, cb) {
    if (rungReady(rung)) { cb(true); return; }
    var files = rung === 'moq' ? ['moq-vendor.js', 'moq.js'] : ['rtc.js'];
    (function next(i) {
      if (i >= files.length) { cb(rungReady(rung)); return; }
      loadScript(files[i], function (ok) { if (!ok) { cb(false); } else { next(i + 1); } });
    }(0));
  }

  // ---------------------------------------------------------------- state

  function reset() {
    if (!st) { return; }
    var s = st;
    st = null;
    if (s.timer) { clearInterval(s.timer); }
    if (s.renewTimer) { clearTimeout(s.renewTimer); }
    if (s.deadline) { clearTimeout(s.deadline); }
    closeRung(s);
  }

  function closeRung(s) {
    if (s.player) { try { s.player.close(); } catch (e) { /* ignore */ } s.player = null; }
    s.rungName = null;
  }

  function fresh(opts) {
    return {
      env: opts, rung: 'hls', rungName: null, player: null, attempt: 0, tried: {}, closes: [], slow: 0,
      timer: null, renewTimer: null, deadline: null, attemptAt: 0, firstFrame: false, audio: 0, busy: false,
      rows: L.audioRows(opts.master), hlsAfter: false, history: [], placeholder: null
    };
  }

  /** Called by probe.js with every full ladder answer. */
  L.onAnswer = function (answer) {
    if (!st || !answer || !answer.attach || typeof answer.attach.rung !== 'string') { return; }
    if (st.busy || st.rung !== 'hls' || st.hlsAfter) { return; }
    var rung = answer.attach.rung;
    if (rung === 'hls') { return; }
    tryRung(answer.attach, answer.then || []);
  };

  /** Called by receiver.js after ConspectProbe.start(): the load's facts. */
  L.begin = function (opts) {
    reset();
    if (!P || typeof P.ctx !== 'function') { return; }
    st = fresh(opts);
    st.base = opts.base;
    st.timer = setInterval(tick, 100);
  };

  L.stop = function () { reset(); };

  function ctx() { return P && P.ctx ? P.ctx() : null; }

  function tryRung(attach, then) {
    var rung = attach.rung;
    var c = ctx();
    if (!st || !c || (rung !== 'moq' && rung !== 'webrtc') || st.tried[rung]) { return; }
    if (st.env.need && st.env.need().subtitles) { info('subtitles needed: staying on HLS'); return; }
    st.busy = true;
    st.tried[rung] = true;
    var my = ++st.attempt;
    st.attemptAt = nowMs();
    st.swapped = false;            // frames of an earlier rung's element never count for this attempt
    ensureModules(rung, function (ok) {
      if (!st || st.attempt !== my) { return; }
      if (!ok) { failed(rung, 'connect', 'script'); return; }
      if (rung === 'moq') { startMoq(attach, my); } else { startRtc(attach, my); }
    });
  }

  function armDeadline(rung, my) {
    if (st.deadline) { clearTimeout(st.deadline); }
    st.deadline = setTimeout(function () {
      if (st && st.attempt === my && !st.firstFrame) { failed(rung, 'first-frame', 'no frame within ' + DEADLINE_MS[rung] + ' ms'); }
    }, DEADLINE_MS[rung]);
  }

  // ---------------------------------------------------------------- loading into CAF

  function declaredTracks(lease) {
    var tracks = [];
    try {
      var M = cast.framework.messages;
      var n = lease && lease.audio ? lease.audio.length : 1;
      for (var i = 0; i < n; i++) {
        var t = new M.Track(i + 1, M.TrackType.AUDIO);
        var row = st.rows[i] || {};
        t.name = row.name || ('Audio ' + (i + 1));
        if (row.language) { t.language = row.language; }
        t.trackContentType = 'audio/mp4';
        tracks.push(t);
      }
    } catch (e) { return []; }
    return tracks;
  }

  /** LOAD the rung's picture into CAF: same item, contentUrl = the rung's URL. */
  function cafLoad(url, tracks) {
    // Replacing a load CAF is still making ends in an unhandled rejection inside CAF (its cancel): wait until the
    // HLS load that started this attempt has completed (at most 2.5 s), then swap.
    var waited = 0;
    var my = st.attempt;
    (function go() {
      if (!st || st.attempt !== my) { return; }
      var ps = '';
      try { ps = st.env.playerManager.getPlayerState(); } catch (e) { ps = ''; }
      if (ps !== 'PLAYING' && waited < 2500) { waited += 50; setTimeout(go, 50); return; }
      cafLoadNow(url, tracks);
    }());
  }

  function cafLoadNow(url, tracks) {
    var c = ctx();
    P.rearm();            // the HLS element's frames never count for the rung
    st.swapped = true;
    var M = cast.framework.messages;
    var media = new M.MediaInformation();
    media.contentId = st.env.url;
    media.contentUrl = url;
    media.contentType = 'video/mp4';
    media.streamType = M.StreamType.LIVE;
    media.duration = -1;
    media.customData = st.env.customData;
    media.metadata = st.env.metadata;
    if (tracks && tracks.length) { media.tracks = tracks; }
    var req = new M.LoadRequestData();
    req.media = media;
    req.autoplay = true;
    try {
      // CAF's default holds playback until autoResumeDuration seconds are buffered (the HLS config sets 4 s): for a
      // 150 ms live edge that is a stall. Per load, for the pushed rungs only.
      var pc = new cast.framework.PlaybackConfig();
      pc.autoResumeDuration = 0.1;
      pc.autoPauseDuration = 0;
      // req.playbackConfig = pc;
    } catch (e) { /* the default config applies */ }
    if (tracks && tracks.length) { req.activeTrackIds = [st.audio + 1]; }
    st.ownUrl = url;
    st.ownAt = nowMs();
    var p = st.env.playerManager.load(req);
    if (p && p.catch) { p.catch(function (e) { info('rung load rejected', String(e && (e.reason || e.type || e.message) || e).slice(0, 80)); }); }
    return c;
  }

  /** receiver.js asks from its LOAD interceptor: is this our own load (accept it untouched)? */
  L.own = function (request) {
    var u = request && request.media ? request.media.contentUrl : null;
    return !!(st && u && st.ownUrl && u === st.ownUrl);
  };

  /**
   * receiver.js asks from its ERROR and MEDIA_FINISHED handlers: does the ladder own this event? While a rung is
   * attempted or playing, the end of the item our own LOAD replaced (INTERRUPTED, or an ERROR of the load still in
   * flight) is not a failure, and an error of the rung's own picture is the rung's failure (step down), never an HLS
   * retry of receiver.js. HLS again (after a step down) is receiver.js's as before.
   */
  L.consume = function (kind) {
    if (!st || !st.rungName) { return false; }
    if (nowMs() - (st.ownAt || 0) < 2500) { return true; }
    if (kind === 'error' || kind === 'finished') { failed(st.rungName, 'stall', 'player ' + kind); return true; }
    return false;
  };

  /** receiver.js asks from its MEDIA_STATUS interceptor: the URL the sender should see for our own loads. */
  L.senderUrl = function () { return st && st.env ? st.env.url : null; };

  // ---------------------------------------------------------------- MoQ

  function startMoq(attach, my) {
    var lease = attach;
    var rows = st.rows;
    var audioCount = lease.audio ? lease.audio.length : 0;
    st.audio = Math.min(st.audio, Math.max(0, audioCount - 1));
    var player;
    try {
      player = root.ConspectMoq.open(lease, {
        audioIndex: st.audio,
        video: st.env.video,
        onReady: function () { onRungReady('moq', my); },
        onFail: function (stage, detail) { if (st && st.attempt === my) { failed('moq', stage, detail); } },
        onSoft: function () { /* counted by the player; the budget lives there */ },
        onHard: function (cause) { if (st && st.attempt === my) { hardReload(); } },
        onClosed: function () { if (st && st.attempt === my) { transportClosed('moq', my); } }
      });
    } catch (e) { failed('moq', 'connect', e && e.message); return; }
    st.player = player;
    st.rungName = 'moq';
    st.lease = lease;
    armDeadline('moq', my);
    if (P.setResets) { P.setResets(function () { return player.counts(); }); }
    // CAF plays the player's MediaSource through its blob: URL.
    cafLoad(player.url, declaredTracks(lease));
    scheduleRenew(lease, my);
  }

  function hardReload() {
    var s = st;
    if (!s || !s.player) { return; }
    // A new MediaSource needs a new load in CAF (ADR decision 3, "Hard reset"); the transport session is kept.
    s.firstFrame = false;
    s.resumed = true;      // the first-frame figure and history keep the attempt's own values
    cafLoad(s.player.url, declaredTracks(s.lease));
  }

  function scheduleRenew(lease, my) {
    if (st.renewTimer) { clearTimeout(st.renewTimer); }
    var ms = Math.max(2000, Math.round((lease.expires_in_ms || 30000) * RENEW_FRACTION));
    st.renewTimer = setTimeout(function () {
      if (!st || st.attempt !== my || st.rungName !== 'moq') { return; }
      P.call(null, function (answer) {
        if (!st || st.attempt !== my || st.rungName !== 'moq' || !st.player) { return; }
        var a = answer && answer.attach;
        if (a && a.rung === 'moq') {
          st.player.renew(a, function (err) { if (err) { info('moq renewal failed:', err); } });
          st.lease = a;
          scheduleRenew(a, my);
        } else {
          info('no MoQ lease on renewal: the session runs to its end, then steps down');
        }
      });
    }, ms);
  }

  function transportClosed(rung, my) {
    var t = nowMs();
    st.closes.push(t);
    while (st.closes.length && t - st.closes[0] > CLOSE_WINDOW_MS) { st.closes.shift(); }
    if (st.closes.length > MAX_CLOSES) { failed(rung, 'stall', 'transport closed ' + st.closes.length + ' times in 10 s'); return; }
    // The lease ended (expiry, a feed change): attach again on the same rung; not a failure.
    P.call(null, function (answer) {
      if (!st || st.attempt !== my || !st.player) { return; }
      var a = answer && answer.attach;
      if (a && a.rung === 'moq') {
        st.lease = a;
        st.player.adopt(a, function () {});
        scheduleRenew(a, my);
      } else { failed(rung, 'connect', 'no lease after the transport closed'); }
    });
  }

  // ---------------------------------------------------------------- WebRTC

  function startRtc(attach, my) {
    var player;
    st.placeholder = root.location.origin + '/cast/receiver/rtc-' + Math.random().toString(36).slice(2) + '.mp4';
    try {
      player = root.ConspectRtc.open({
        base: st.base, whep: attach.whep || 'whep', video: st.env.video, placeholder: st.placeholder,
        onTracks: function () {
          if (!st || st.attempt !== my) { return; }
          cafLoad(st.placeholder, declaredTracks({ audio: st.rows.length ? st.rows : [1] }));
          setTimeout(function () {
            if (st && st.attempt === my && player && !player.hooked()) { failed('webrtc', 'hook', 'element took no stream'); }
          }, 1000);
        },
        onFail: function (stage, detail) { if (st && st.attempt === my) { failed('webrtc', stage, detail); } },
        onClosed: function () { if (st && st.attempt === my) { failed('webrtc', 'stall', 'peer connection closed'); } }
      });
    } catch (e) { failed('webrtc', 'connect', e && e.message); return; }
    st.player = player;
    st.rungName = 'webrtc';
    if (P.setResets) { P.setResets(null); }
    armDeadline('webrtc', my);
  }

  // ---------------------------------------------------------------- readiness, ticks, step-down

  function onRungReady(rung, my) { /* first frame is detected by tick() from presented frames, never by the player */ }

  function mapperFor(rung) {
    if (rung === 'moq') {
      return function (mediaTime) { var e = st && st.player ? st.player.engineTime(mediaTime) : null; return e === null ? null : P.wallUsForEngineTime(e); };
    }
    return function (mt, md, presentUs) { return st && st.player ? st.player.wallUs(md, presentUs, P) : null; };
  }

  function tick() {
    if (!st || !st.rungName || st.firstFrame || !st.swapped) { return; }
    if (P.attemptFrames() <= 0) { return; }
    st.firstFrame = true;
    var rung = st.rungName;
    if (st.deadline) { clearTimeout(st.deadline); st.deadline = null; }
    var c = ctx();
    var ms = Math.max(0, Math.round(nowMs() - st.attemptAt));
    if (c && !st.resumed) { c.firstFrameMs = ms; }
    st.rung = rung;
    st.busy = false;
    if (!st.resumed) { st.history.push({ rung: rung, first_frame_ms: ms }); }
    P.setRung(rung);
    P.setMapper(mapperFor(rung));
    P.latencyFrom(P.monoUs());
    P.onWindow = function (w) { onWindow(rung, w); };
    P.onStall = function () { if (st && st.rung === rung) {  failed(rung, 'stall', 'no frame for 2 s'); } };
    info('rung', rung, 'first frame after', ms, 'ms');
  }

  function onWindow(rung, w) {
    if (!st || st.rung !== rung || !w || typeof w.median !== 'number') { return; }
    if (w.median > 3 * TARGET_MS[rung]) { st.slow += 1; } else { st.slow = 0; }
    if (st.slow >= LATENCY_WINDOWS) { failed(rung, 'latency', 'median ' + w.median + ' ms over three times the target'); }
  }

  /** Leave `rung` (failure): remember it, report it, play what the engine offers next; HLS is the floor. */
  function failed(rung, stage, detail) {
    var s = st;
    if (!s || s.rungName !== rung) { return; }
    var ms = Math.max(0, Math.round(nowMs() - s.attemptAt));
    info('rung', rung, 'failed:', stage, String(detail || '').slice(0, 120));
    if (P.rememberFailure && storage()) { P.rememberFailure(storage(), rung, REMEMBER_S, Date.now()); }
    P.onWindow = null; P.onStall = null;
    if (s.deadline) { clearTimeout(s.deadline); s.deadline = null; }
    if (s.renewTimer) { clearTimeout(s.renewTimer); s.renewTimer = null; }
    closeRung(s);
    s.rung = 'hls';
    s.firstFrame = false;
    s.swapped = false;
    s.busy = true;
    var my = ++s.attempt;
    P.call({ rung: rung, stage: stage, ms: ms }, function (answer) {
      if (!st || st.attempt !== my) { return; }
      var a = answer && answer.attach;
      if (a && (a.rung === 'webrtc' || a.rung === 'moq') && !st.tried[a.rung]) { st.busy = false; tryRung(a, answer.then || []); return; }
      toHls();
    });
  }

  /** Play the original HLS item again (the floor). */
  function toHls() {
    var s = st;
    if (!s) { return; }
    s.busy = false;
    s.hlsAfter = true;
    s.rung = 'hls';
    closeRung(s);
    P.onWindow = null; P.onStall = null;
    P.rearm();
    P.setMapper(null);
    P.setRung('hls');
    if (P.setResets) { P.setResets(null); }
    s.ownUrl = null;
    if (s.env.reloadHls) { s.env.reloadHls('ladder: hls'); }
  }

  // ---------------------------------------------------------------- tracks (receiver.js tells us)

  /** The sender's audio or subtitle choice changed: `audio` = {language, name} | null, `textOn` = boolean. */
  L.chosen = function (audio, textOn) {
    if (!st || !st.rungName) { return; }
    if (textOn) { info('subtitles chosen: moving to HLS'); toHls(); return; }
    var idx = 0;
    if (audio) {
      for (var i = 0; i < st.rows.length; i++) {
        if (st.rows[i].name === audio.name && (!audio.language || st.rows[i].language === audio.language)) { idx = i; break; }
      }
    }
    if (idx === st.audio) { return; }
    if (st.rungName === 'moq' && st.player && st.player.setAudio(idx)) { st.audio = idx; info('moq audio track ->', idx); return; }
    if (st.rungName === 'webrtc' && idx !== 0) { info('audio track', idx, 'is not carried by WebRTC: moving to HLS'); toHls(); }
  };

  /** What the session must carry, for the ladder call (receiver.js passes it in begin()). */
  L.rung = function () { return st ? st.rung : null; };
  L.history = function () { return st ? st.history.slice() : []; };

  // CAF rejects the promise of the load our own LOAD replaces (an object, not an Error): not a fault.
  if (root.addEventListener) {
    root.addEventListener('unhandledrejection', function (e) {
      var r = e && e.reason;
      if (st && nowMs() - (st.ownAt || 0) < 5000 && r && typeof r === 'object' && !(r instanceof Error)) {
        try { e.preventDefault(); } catch (x) { /* ignore */ }
      }
    });
  }
  if (P) { P.onStop = function () { reset(); }; P.onAnswer = L.onAnswer; }
  root.ConspectLadder = L;
}(this));
