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
  // MoQ needs up to 5 s for CONNECT/SETUP and another 3 s for its first group.
  var DEADLINE_MS = { moq: 8000, webrtc: 3000 };
  // CAF finishes cancelling a load that is still in flight before it attaches ours (measured: 2.8 s behind a slow HLS
  // start). The rung's own time starts at the attachment; this bounds the wait for it.
  var ATTACH_MS = 5000;
  var TARGET_MS = { moq: 1000, webrtc: 1000 };
  var REMEMBER_S = 900;
  var LATENCY_WINDOWS = 2;            // two windows of 5 s over 3x the target
  var RENEW_FRACTION = 0.6;
  var MAX_CLOSES = 3;                 // transport closes within CLOSE_WINDOW_MS before the rung is given up
  var CLOSE_WINDOW_MS = 10000;
  var MODULE_TIMEOUT_MS = 4000;

  var st = null;                      // the current load's ladder state, or null
  var loadSeq = 0;

  /** Is `S` still the current load's state and `my` its current attempt? (Attempt numbers restart per load.) */
  function cur(S, my) { return st === S && S !== null && S.attempt === my; }

  /** Log text without a lease ticket or a cast token (WebTransport errors carry the URL they failed on). */
  function redact(v) {
    return String(v === undefined || v === null ? '' : v)
      .replace(/ticket=[^&\s"']*/g, 'ticket=…').replace(/\/cast\/[A-Za-z0-9_-]{6}[A-Za-z0-9_-]*/g, '/cast/…');
  }
  function clean(v) { return redact(v).slice(0, 120); }
  L.clean = clean;

  function info() {
    var a = Array.prototype.slice.call(arguments).map(function (x) { return typeof x === 'string' ? clean(x) : x; });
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

  /** EXT-X-MEDIA TYPE=SUBTITLES rows: [{name, language}]. */
  L.textRows = function (master) {
    var out = [];
    var lines = String(master || '').split('\n');
    for (var i = 0; i < lines.length; i++) {
      if (lines[i].indexOf('#EXT-X-MEDIA:') !== 0 || !/TYPE=SUBTITLES/.test(lines[i])) { continue; }
      var n = /NAME="([^"]*)"/.exec(lines[i]);
      var l = /LANGUAGE="([^"]*)"/.exec(lines[i]);
      out.push({ name: n ? n[1].slice(0, 64) : '', language: l ? l[1].slice(0, 16) : '' });
    }
    return out;
  };

  /** Index of the audio row the session needs (by name), 0 without a preference or a match. */
  function audioIndexFor(name, rows) {
    for (var i = 0; name && i < rows.length; i++) { if (rows[i].name.slice(0, 32) === String(name).slice(0, 32)) { return i; } }
    return 0;
  }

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
      id: ++loadSeq, env: opts, rung: 'hls', quietUntil: 0, swapped: false, hlsReplaced: false, rungName: null, player: null, attempt: 0, tried: {}, closes: [], slow: 0,
      timer: null, renewTimer: null, deadline: null, attemptAt: 0, firstFrame: false, audio: 0, busy: false,
      rows: L.audioRows(opts.master), texts: L.textRows(opts.master), hlsAfter: false, history: [], placeholder: null, steps: [], lock: null
    };
  }

  /** Called by probe.js with every full ladder answer. */
  L.onAnswer = function (answer) {
    if (!st || !answer || !answer.attach || typeof answer.attach.rung !== 'string') { return; }
    if (st.busy || st.rung !== 'hls' || st.hlsAfter) { return; }
    if (st.lock && st.lock !== answer.attach.rung) { return; }     // manual lock: only the locked rung is attached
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

  function tryRung(attach, then, restoreHls) {
    // Returns false when the rung is not started; restoreHls: the caller already closed the previous rung's player,
    // so a refusal must play HLS again (never leave the TV on a dead pushed element).
    var rung = attach.rung;
    var c = ctx();
    var S = st;
    if (!S || !c || (rung !== 'moq' && rung !== 'webrtc') || S.tried[rung]) { return false; }
    // The device's own feature tests: never swap the picture to a rung this browser cannot run (the swap itself
    // is what makes the TV buffer). The engine leaves such a rung out too; this guards an older answer.
    var caps = c.caps || null;
    if (caps && ((rung === 'moq' && (caps.wt === false || caps.mse === false)) || (rung === 'webrtc' && caps.rtc === false))) {
      info('rung', rung, 'not supported by this browser: staying on HLS');
      S.tried[rung] = true;
      if (P.rememberFailure && storage()) { P.rememberFailure(storage(), rung, REMEMBER_S, Date.now()); }
      S.busy = false;
      if (restoreHls) { toHls(); }
      return false;
    }
    var need = S.env.need ? S.env.need() : { subtitles: false, audio: null };
    if (need.subtitles) { info('subtitles needed: staying on HLS'); if (restoreHls) { toHls(); } return false; }
    var want = audioIndexFor(need.audio, S.rows);
    if (rung === 'webrtc' && want !== 0) { info('audio track', want, 'needed: WebRTC carries one track'); if (restoreHls) { toHls(); } return false; }
    S.busy = true;
    S.tried[rung] = true;
    S.audio = want;
    var my = ++S.attempt;
    S.attemptAt = nowMs();
    S.swapped = false;             // frames of an earlier rung's element never count for this attempt
    S.resumed = false;
    S.rungName = rung;             // registered before anything can fail (a failed script load steps down too)
    S.firstFrame = false;
    ensureModules(rung, function (ok) {
      if (!cur(S, my)) { return; }
      if (!ok) { failed(rung, 'connect', 'script'); return; }
      if (rung === 'moq') { startMoq(attach, my); } else { startRtc(attach, my); }
    });
  }

  /** Is our own picture attached to the element (not the item it replaces)? */
  function attached(S) {
    if (S.rungName === 'webrtc') { return !!(S.player && S.player.hooked()); }
    var v = S.env.video();
    return !!(v && S.ownUrl && v.currentSrc === S.ownUrl);
  }

  function armDeadline(rung, my) {
    var S = st;
    if (S.deadline) { clearTimeout(S.deadline); }
    S.deadline = setTimeout(function check() {
      if (!cur(S, my) || S.firstFrame) { return; }
      if (S.swapped) {
        var left = S.shownAt ? S.shownAt + DEADLINE_MS[rung] - nowMs() : S.ownAt + ATTACH_MS - nowMs();
        if (left > 0) { S.deadline = setTimeout(check, Math.min(left, 250)); return; }
        if (!S.shownAt) { failed(rung, rung === 'webrtc' ? 'hook' : 'first-frame', 'the player did not attach it within ' + ATTACH_MS + ' ms'); return; }
      }
      failed(rung, 'first-frame', 'no frame within ' + DEADLINE_MS[rung] + ' ms' + (S.swapped ? ', on screen after ' + S.shownMs + ' ms' : ', never on screen'));
    }, Math.min(DEADLINE_MS[rung], ATTACH_MS));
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
      var texts = st.texts || [];
      for (var j = 0; j < texts.length; j++) {
        var x = new M.Track(100 + j, M.TrackType.TEXT);
        x.name = texts[j].name || ('Subtitles ' + (j + 1));
        if (texts[j].language) { x.language = texts[j].language; }
        x.trackContentType = 'text/vtt';
        x.subtype = M.TextTrackType.SUBTITLES;
        tracks.push(x);
      }
    } catch (e) { return []; }
    return tracks;
  }

  /** LOAD the rung's picture into CAF: same item, contentUrl = the rung's URL. */
  function cafLoad(url, tracks) {
    // Replacing a load CAF is still making ends in an unhandled rejection inside CAF (its cancel): wait until the
    // HLS load that started this attempt has completed (at most 2.5 s), then swap. After an earlier rung there is no
    // HLS load to wait for: the screen is blank until this swap.
    // Measured on the clock: a busy TV runs 50 ms timers late, and counting them let the rung's own deadline end an
    // attempt that was never on the screen (#1020). The rung's time starts at the swap; this wait is its own bound.
    var from = nowMs();
    var S = st;
    var my = S.attempt;
    var no = S.loadNo = (S.loadNo || 0) + 1;          // a newer load (a hard reset) makes this wait stale
    if (S.deadline) { clearTimeout(S.deadline); S.deadline = null; }
    (function go() {
      if (!cur(S, my) || S.loadNo !== no) { return; }
      var ps = '';
      try { ps = S.env.playerManager.getPlayerState(); } catch (e) { ps = ''; }
      if (ps !== 'PLAYING' && !S.hlsReplaced && nowMs() - from < 2500) { setTimeout(go, 50); return; }
      cafLoadNow(url, tracks);
    }());
  }

  function cafLoadNow(url, tracks) {
    var c = ctx();
    st.loadNo = (st.loadNo || 0) + 1;
    P.rearm();            // the HLS element's frames never count for the rung
    if (P.holdFirstFrame) { P.holdFirstFrame(); }
    st.swapped = true;
    st.shownAt = 0;                    // tick() sets it when CAF has attached the picture
    st.hlsReplaced = true;             // sticky across attempts until the floor is restored
    st.quietUntil = nowMs() + 2500;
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
    if (tracks && tracks.length) { req.activeTrackIds = [st.audio + 1]; }   // the pushed rungs' playback config is set in receiver.js playbackInfo
    st.ownUrl = url;
    st.ownAt = nowMs();
    if (st.rungName) { armDeadline(st.rungName, st.attempt); }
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
  L.consume = function (kind, reason) {
    if (!st) { return false; }
    // A sender's STOP (or any end that is not an error or the stream's end) is never ours.
    if (kind === 'finished' && reason !== 'ERROR' && reason !== 'END_OF_STREAM') { return false; }
    // The teardown or swap of our own loads (errors, END_OF_STREAM of a replaced MediaSource) is quiet.
    if (nowMs() < st.quietUntil || (st.swapped && (!st.shownAt || nowMs() - st.shownAt < 2500))) { return true; }
    // An error of the rung's own picture is the rung's failure; before the swap the HLS item's errors are HLS's.
    if (st.rungName && st.swapped) { failed(st.rungName, 'stall', 'player ' + kind); return true; }
    return false;
  };

  /** receiver.js asks from its MEDIA_STATUS interceptor: the URL the sender should see for our own loads. */
  L.senderUrl = function () { return st && st.env ? st.env.url : null; };

  // ---------------------------------------------------------------- MoQ

  /** The engine's lease, checked before anything is opened (a lease is data, not trust). */
  function leaseOk(l) {
    if (!l || typeof l.url !== 'string' || !/^https:\/\/[^\s\/]+\//.test(l.url)) { return false; }
    if (typeof l.broadcast !== 'string' || !/^[A-Za-z0-9._\/-]{1,128}$/.test(l.broadcast)) { return false; }
    var v = l.video;
    // avc1.PPCCLL, or hvc1.[ABC]P.C.(L|H)L[.constraint bytes] (ISO/IEC 14496-15 Annex E): the two the player builds
    // init segments for.
    var codecOk = /^avc1\.[0-9A-Fa-f]{6}$/.test(v && v.codec || '') ||
      /^hvc1\.[ABC]?[0-9]{1,2}\.[0-9A-Fa-f]{1,8}\.[LH][0-9]{1,3}(\.[0-9A-Fa-f]{1,2}){0,6}$/.test(v && v.codec || '');
    if (!v || !codecOk || !(v.coded_width > 0 && v.coded_width <= 8192) || !(v.coded_height > 0 && v.coded_height <= 8192)) { return false; }
    if (v.description !== undefined && v.description !== null && (typeof v.description !== 'string' || v.description.length > 4096 || !/^[A-Za-z0-9+\/=]*$/.test(v.description))) { return false; }
    var a = l.audio || [];
    if (a.length > 16) { return false; }
    for (var i = 0; i < a.length; i++) {
      if (!/^[A-Za-z0-9._-]{1,64}$/.test(a[i].track || '') || !/^mp4a\.40\.[0-9]{1,2}$/.test(a[i].codec || '')) { return false; }
      if (a[i].description && (typeof a[i].description !== 'string' || a[i].description.length > 256 || !/^[A-Za-z0-9+\/=]*$/.test(a[i].description))) { return false; }
    }
    return true;
  }

  function startMoq(attach, my) {
    var S = st;
    if (!leaseOk(attach)) { failed('moq', 'connect', 'lease refused by the receiver'); return; }
    var lease = attach;
    var audioCount = lease.audio ? lease.audio.length : 0;
    S.audio = Math.min(S.audio, Math.max(0, audioCount - 1));
    var player;
    try {
      player = root.ConspectMoq.open(lease, {
        audioIndex: S.audio,
        video: S.env.video,
        onReady: function () { /* the first frame is detected by tick() from presented frames, never by the player */ },
        onFail: function (stage, detail) { if (cur(S, my)) { failed('moq', stage, detail); } },
        onSoft: function () { /* counted by the player; the budget lives there */ },
        onHard: function () { if (cur(S, my)) { hardReload(); } },
        onClosed: function () { if (cur(S, my)) { transportClosed('moq', my); } }
      });
    } catch (e) { failed('moq', 'connect', e && e.message); return; }
    S.player = player;
    S.lease = lease;
    armDeadline('moq', my);
    if (P.setResets) { P.setResets(function () { return player.counts(); }); }
    // CAF plays the player's MediaSource through its blob: URL.
    cafLoad(player.url, declaredTracks(lease));
    scheduleRenew(lease, my);
  }

  /** The video codec family of a lease ('hvc1', 'avc1', ...); a change needs a new MediaSource. */
  function family(lease) { var c = lease && lease.video && lease.video.codec; return c ? String(c).split('.')[0] : ''; }

  /**
   * The engine re-attached this receiver with another video codec (its HEVC rendition stopped following the
   * output's bus, or became available again): the player is rebuilt on the same rung with a new MediaSource.
   * Not a failure; one gap.
   */
  function switchCodec(S, my, lease) {
    info('moq: video codec changed', family(S.lease), '->', family(lease), ': new player');
    if (S.renewTimer) { clearTimeout(S.renewTimer); S.renewTimer = null; }
    if (S.player) { try { S.player.close(); } catch (e) { /* ignore */ } S.player = null; }
    P.onWindow = null; P.onStall = null;
    S.resumed = S.resumed || S.firstFrame;
    S.firstFrame = false;
    S.swapped = false;
    S.quietUntil = nowMs() + 5000;      // the old MediaSource's end of stream and cancel are ours
    startMoq(lease, my);
  }

  function hardReload() {
    var s = st;
    if (!s || !s.player) { return; }
    // A new MediaSource needs a new load in CAF (ADR decision 3, "Hard reset"); the transport session is kept.
    P.onWindow = null; P.onStall = null;   // tick() installs them again on the new picture's first frame
    s.resumed = s.resumed || s.firstFrame;
    s.firstFrame = false;  // the first-frame figure and history keep the attempt's own values
    s.quietUntil = nowMs() + 5000;      // the old MediaSource's end of stream and cancel are ours
    if (s.deadline) { clearTimeout(s.deadline); s.deadline = null; }
    cafLoadNow(s.player.url, declaredTracks(s.lease));
  }

  function scheduleRenew(lease, my) {
    var S = st;
    if (S.renewTimer) { clearTimeout(S.renewTimer); }
    var ms = Math.max(2000, Math.round((lease.expires_in_ms || 30000) * RENEW_FRACTION));
    S.renewTimer = setTimeout(function () {
      if (!cur(S, my) || S.rungName !== 'moq') { return; }
      P.call(null, function (answer) {
        if (!cur(S, my) || S.rungName !== 'moq' || !S.player) { return; }
        var a = answer && answer.attach;
        if (a && a.rung === 'moq' && leaseOk(a) && family(a) !== family(S.lease)) {
          switchCodec(S, my, a);
        } else if (a && a.rung === 'moq' && leaseOk(a)) {
          S.player.renew(a, function (err) { if (err) { info('moq renewal failed:', err); } });
          S.lease = a;
          scheduleRenew(a, my);
        } else {
          info('no MoQ lease on renewal: the session runs to its end, then steps down');
        }
      });
    }, ms);
  }

  function transportClosed(rung, my) {
    if (!st) { return; }
    var t = nowMs();
    st.closes.push(t);
    while (st.closes.length && t - st.closes[0] > CLOSE_WINDOW_MS) { st.closes.shift(); }
    if (st.closes.length > MAX_CLOSES) { failed(rung, 'stall', 'transport closed ' + st.closes.length + ' times in 10 s'); return; }
    // The lease ended (expiry, a feed change): attach again on the same rung; not a failure.
    var S = st;
    if (S.closing) { return; }       // one adoption at a time: a second close of the same session is the same event
    S.closing = true;
    P.call(null, function (answer) {
      S.closing = false;
      if (!cur(S, my) || !S.player) { return; }
      var a = answer && answer.attach;
      if (a && a.rung === 'moq' && leaseOk(a) && family(a) !== family(S.lease)) {
        switchCodec(S, my, a);
      } else if (a && a.rung === 'moq' && leaseOk(a)) {
        S.lease = a;
        S.player.adopt(a, function () {});
        scheduleRenew(a, my);
      } else { failed(rung, 'connect', 'no lease after the transport closed'); }
    });
  }

  // ---------------------------------------------------------------- WebRTC

  function startRtc(attach, my) {
    var S = st;
    var player;
    S.placeholder = root.location.origin + '/cast/receiver/rtc-' + Math.random().toString(36).slice(2) + '.mp4';
    try {
      player = root.ConspectRtc.open({
        base: S.base, whep: attach.whep || 'whep', video: S.env.video, placeholder: S.placeholder,
        onTracks: function () {
          if (!cur(S, my)) { return; }
          cafLoad(S.placeholder, declaredTracks({ audio: [1] }));
        },
        onFail: function (stage, detail) { if (cur(S, my)) { failed('webrtc', stage, detail); } },
        onClosed: function () { if (cur(S, my)) { failed('webrtc', 'stall', 'peer connection closed'); } }
      });
    } catch (e) { failed('webrtc', 'connect', e && e.message); return; }
    S.player = player;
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

  /**
   * ADR-0114 "Not playing": a pushed rung is not kept while the element is paused or the page hidden for over 2 s (a
   * live stream nobody sees); it is attached again when playing and visible, by a new ladder call. Not a failure.
   */
  function watchIdle() {
    var S = st;
    if (!S || !S.swapped || !S.firstFrame) { if (S && S.suspended) { resumeRung(S); } return; }
    var v = S.env.video();
    var away = !!(root.document && root.document.hidden) || !!(v && v.paused);
    if (away) {
      if (!S.awaySince) { S.awaySince = nowMs(); }
      if (nowMs() - S.awaySince > 2000 && S.rungName) { suspendRung(S); }
    } else { S.awaySince = 0; }
  }

  function suspendRung(S) {
    info('paused or hidden for 2 s: ending the pushed rung');
    P.onWindow = null; P.onStall = null;
    if (S.deadline) { clearTimeout(S.deadline); S.deadline = null; }
    if (S.renewTimer) { clearTimeout(S.renewTimer); S.renewTimer = null; }
    S.attempt += 1;                    // callbacks of the closed player are stale
    closeRung(S);
    S.suspended = true; S.firstFrame = false; S.swapped = false; S.awaySince = 0;
  }

  function resumeRung(S) {
    if (!S.suspended) { return; }
    var v = S.env.video();
    if ((root.document && root.document.hidden) || (v && v.paused)) { return; }
    S.suspended = false; S.tried = {}; S.rung = 'hls'; S.busy = false;
    P.call(null, function (answer) {
      if (st !== S) { return; }
      var a = answer && answer.attach;
      if (a && (a.rung === 'moq' || a.rung === 'webrtc') && (!S.lock || S.lock === a.rung)) { tryRung(a, answer.then || [], true); } else { toHls(); }
    });
  }

  function tick() {
    watchIdle();
    if (!st || !st.rungName || st.firstFrame || !st.swapped) { return; }
    if (!attached(st)) { return; }
    if (!st.shownAt) {
      st.shownAt = nowMs();
      st.shownMs = Math.max(0, Math.round(st.shownAt - st.attemptAt));
      if (P.countFromHere) { P.countFromHere(); }     // whatever was counted before belongs to the replaced item
      return;
    }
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
    P.onStall = function () {
      // A hidden page (the TV shows another input) stops frame callbacks: not a stall of the stream.
      if (root.document && root.document.hidden) { return; }
      if (st && st.rung === rung) { failed(rung, 'stall', 'no frame for 2 s'); }
    };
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
    // Taken before the player is closed. What the receiver saw, printable ASCII and bounded (the engine drops anything else): the cause, the lease's
    // codec, and the player's own figures at the moment of failure (frames in/appended/decoded, playhead, buffered).
    var snap = '';
    try { snap = s.player && typeof s.player.snapshot === 'function' ? JSON.stringify(s.player.snapshot()) : ''; } catch (e) { snap = ''; }
    var codec = s.lease && s.lease.video ? s.lease.video.codec : '';
    // The whole line goes through the redaction (never a ticket, never a /cast/<token> path), then is bounded.
    var why = redact(String(detail || '') + (codec ? ' codec=' + codec : '') + (snap ? ' ' + snap : ''))
      .replace(/[^\x20-\x7e]/g, '?').slice(0, 240);
    info('rung', rung, 'failed:', stage, why);
    if (P.rememberFailure && storage()) { P.rememberFailure(storage(), rung, REMEMBER_S, Date.now()); }
    P.onWindow = null; P.onStall = null;
    if (s.deadline) { clearTimeout(s.deadline); s.deadline = null; }
    if (s.renewTimer) { clearTimeout(s.renewTimer); s.renewTimer = null; }
    closeRung(s);
    s.rung = 'hls';
    s.firstFrame = false;
    s.swapped = false;
    s.busy = true;
    s.slow = 0;
    if (s.hlsReplaced) { s.quietUntil = nowMs() + 4000; }  // ignore torn-down player events, not errors of untouched HLS
    var my = ++s.attempt;
    pushStep(rung, 'hls', stage);
    if (s.lock) { s.lock = 'hls'; s.busy = false; toHls(); return; }     // a failed locked rung: HLS, still locked, no further climb
    P.call({ rung: rung, stage: stage, ms: ms, detail: why || undefined }, function (answer) {
      if (!cur(s, my)) { return; }
      var a = answer && answer.attach;
      if (a && (a.rung === 'webrtc' || a.rung === 'moq') && !st.tried[a.rung]) { st.busy = false; if (s.steps.length) { s.steps[s.steps.length - 1].to = a.rung; } tryRung(a, answer.then || [], true); return; }
      toHls();
    });
  }

  var MAX_STEPS = 8;
  var REASONS = { connect: 1, 'first-frame': 1, stall: 1, latency: 1, hook: 1, manual: 1 };
  function pushStep(from, to, reason) {
    if (!st) { return; }
    st.steps.push({ at_ms: Date.now(), from: String(from).slice(0, 8), to: String(to).slice(0, 8), reason: REASONS[reason] ? reason : 'stall' });
    if (st.steps.length > MAX_STEPS) { st.steps.shift(); }
  }

  /** Play the original HLS item again (the floor). */
  function toHls() {
    var s = st;
    if (!s) { return; }
    s.busy = false;
    s.hlsAfter = true;
    s.rung = 'hls';
    s.swapped = false;                  // HLS's own errors are receiver.js's again
    s.attempt += 1;                     // every pending module load, CAF load or ladder answer of the left rung is stale
    closeRung(s);
    P.onWindow = null; P.onStall = null;
    var reload = s.hlsReplaced;
    s.hlsReplaced = false;
    if (reload) { s.quietUntil = nowMs() + 4000; P.rearm(); if (P.restartFirstFrame) { P.restartFirstFrame(); } }
    P.setMapper(null);
    P.setRung('hls');
    if (P.setResets) { P.setResets(null); }
    s.ownUrl = null;
    if (reload && s.env.reloadHls) { s.env.reloadHls('ladder: hls'); }
  }

  // ---------------------------------------------------------------- tracks (receiver.js tells us)

  /** The sender's audio or subtitle choice changed: `audio` = {language, name} | null, `textOn` = boolean. */
  L.chosen = function (audio, textOn) {
    if (!st || !st.rungName || !st.swapped) { return; }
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
  /** receiver.js asks from onLoading: is a rung swap or step-down in progress (hold the picture)? */
  L.swapping = function () { return !!st && nowMs() < st.quietUntil; };

  L.rung = function () { return st ? st.rung : null; };
  /** Step-down history for the stats view: [{at_ms, from, to, reason}], at most 8. */
  L.steps = function () { return st ? st.steps.slice() : []; };
  /** 'auto' or 'locked' (a manual choice of one rung), or null before begin(). */
  L.mode = function () { return st ? (st.lock ? 'locked' : 'auto') : null; };
  L.locked = function () { return st ? st.lock : null; };

  /**
   * The viewer's manual choice (TV panel or the web sender): mode 'auto' | 'lock', rung 'hls' | 'moq' | 'webrtc'.
   * Lock hls: leave the pushed rung for HLS and stay. Lock moq/webrtc: ask the engine; attach only when it offers
   * that rung (cb(false) otherwise). Auto: forget the lock and the failure marks, offer again. Never throws.
   * cb(ok) is optional.
   */
  L.setMode = function (mode, rung, cb) {
    var S = st;
    var fired = false;
    var done = function (ok) { if (fired) { return; } fired = true; if (typeof cb === 'function') { try { cb(!!ok); } catch (e) { /* ignore */ } } };
    if (!S || !P || typeof P.call !== 'function') { done(false); return; }
    var mySeq = S.modeSeq = (S.modeSeq || 0) + 1;       // a newer choice makes every older request stale
    function live() { return st === S && S.modeSeq === mySeq; }
    var settled = false;
    var guard = null;
    // The ladder call has exactly one outcome (answer or 8 s timeout). The running rung's own attempt number is not
    // touched while the offer is pending, so its renewals and failure handling keep working if the offer is refused.
    function ask(onAnswer, onGiveUp) {
      S.busy = true;
      guard = setTimeout(function () {
        if (settled) { return; }
        settled = true;
        if (live()) { S.busy = false; onGiveUp(); }
        done(false);
      }, 8000);
      P.call(null, function (answer) {
        if (settled) { return; }
        settled = true; clearTimeout(guard);
        if (!live()) { done(false); return; }
        S.busy = false;
        onAnswer(answer);
      });
    }
    function forget(r) { if (P.forgetFailure && storage()) { P.forgetFailure(storage(), r); } }
    if (mode === 'auto') {
      S.lock = null; S.tried = {}; S.hlsAfter = false;
      forget(null);
      if (S.rung !== 'hls') { done(true); return; }
      ask(function (answer) { L.onAnswer(answer); done(true); }, function () { /* nothing to restore */ });
      return;
    }
    if (mode !== 'lock' || !/^(hls|moq|webrtc)$/.test(String(rung))) { done(false); return; }
    if (S.rung === rung && !S.busy) { S.lock = rung; done(true); return; }
    var from = S.rung;
    var prior = S.lock;
    S.lock = rung;
    if (rung === 'hls') {
      S.busy = false;
      if (S.rungName || S.rung !== 'hls') { pushStep(from, 'hls', 'manual'); toHls(); }
      done(true);
      return;
    }
    S.tried = {}; S.hlsAfter = false;
    forget(rung);                                       // the viewer asked for this rung: its failure memory no longer applies
    ask(function (answer) {
      var a = answer && answer.attach;
      if (S.lock === rung && a && a.rung === rung) {
        pushStep(from, rung, 'manual');
        if (S.rung !== 'hls' || S.rungName) { closeRung(S); S.rung = 'hls'; S.swapped = false; S.firstFrame = false; }
        var started = tryRung(a, answer.then || [], true) !== false;
        if (!started) { S.lock = prior; }
        done(started);
      } else { S.lock = prior; done(false); }
    }, function () { S.lock = prior; });
  };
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
