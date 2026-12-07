/*
 * Conspect Cast receiver (Google Cast custom Web Receiver, CAF v3). Plain script, no build step, ES5 syntax only
 * (Chromecast firmware runs old Chrome). Served by the engine at /cast/receiver/ under a strict CSP (no inline
 * script, no eval).
 *
 * CAF facts this file relies on (read from cast_receiver_framework.js 3.0.0157 and proven in harness/):
 *  - CAF plays HLS with Shaka Player (default 4.15.56, loaded from ajax.googleapis.com) when useShakaForHls is true.
 *    Its Shaka config is {abr.defaultBandwidthEstimate: initialBandwidth || 2e6, streaming.rebufferingGoal:
 *    autoResumeDuration || 10, stallThreshold 5, jumpLargeGaps, retryParameters 4 x 400 ms x2 / 30 s}, then
 *    playbackConfig.shakaConfig is merged over it key by key (our values win).
 *  - A LOAD interceptor may return the request (accept) or an ErrorData of type LOAD_FAILED (reject); CAF then
 *    answers the sender with LOAD_FAILED and fires ERROR 905.
 *  - ERROR events carry detailedErrorCode, severity (1 recoverable, 2 critical), reason and, for Shaka,
 *    error.shakaErrorCode / error.shakaErrorData. Only critical errors end playback (MEDIA_FINISHED, IDLE/ERROR).
 *    A token that starts answering 404 is seen either on the report POST (measured: error screen after 2.3 s,
 *    8 requests) or as a fatal Shaka 1001 once its request retries are used up (7.3 s, 26 requests). A 404 on a
 *    segment alone does not prove the token is gone, so this file asks master.m3u8 before it ends the cast.
 *  - Command bits: PAUSE 1, SEEK 2, STREAM_VOLUME 4, STREAM_MUTE 8. LOAD, PLAY, STOP, GET_STATUS are always on.
 *  - When the last sender disconnects with reason "requested_by_sender" CAF stops the app, unless a handler was
 *    installed with context.setLastSenderDisconnectedHandler (exported, not in the reference docs). Any other
 *    reason leaves the app running. With disableIdleTimeout CAF never closes an idle app: this file does it.
 *  - cast.framework.CastReceiverContext#sendCustomMessage(ns, undefined, obj) broadcasts to every sender.
 *  - At the start of every rebuffer CAF reports BUFFERING, PLAYING (about 0.5 s), BUFFERING: PLAYING alone does
 *    not mean the picture moves (see reallyPlaying).
 *  - After a stall Shaka resumes where it froze, so the player stays later by the length of the stall (see tick).
 *  - CAF loads Shaka from a protocol-relative URL: this page must be served over HTTPS for the CSP to allow it.
 *  - supportedCommands only advertises: CAF still executes a PAUSE or SEEK that a sender sends anyway.
 *  - Tracks (#418, measured in tools/cast-proof/test-receiver-tracks.mjs): for an HLS master with EXT-X-MEDIA AUDIO
 *    and SUBTITLES renditions CAF itself publishes media.tracks (AUDIO with NAME/LANGUAGE, TEXT text/vtt SUBTITLE)
 *    and activeTrackIds in MEDIA_STATUS, and executes EDIT_TRACKS_INFO / EDIT_AUDIO_TRACKS through Shaka. Track ids
 *    are assigned per load (they may differ after a reload), so this file remembers the choice as language + name.
 *    The track managers (getAudioTracksManager/getTextTracksManager) throw until PLAYER_LOAD_COMPLETE.
 * Things only a real device can show are marked UNVERIFIED.
 * No secrets here. A token is never logged: only its first 6 characters.
 */
(function () {
  'use strict';

  var NS = 'urn:x-cast:studio.conspect.cast';
  var LOG = '[conspect-cast]';
  var PATH_RE = /^\/cast\/([A-Za-z0-9_-]{20,128})\/master\.m3u8$/;
  var DEBUG_NS = 'urn:x-cast:com.google.cast.debuglogger';
  var DEBUG_SCRIPT = 'https://www.gstatic.com/cast/sdk/libs/devtools/debug_layer/caf_receiver_logger.js';

  var RETRY_DELAYS_MS = [2000, 4000, 8000];   // re-issue the load after a fatal error
  var RETRY_RESET_PLAYING_MS = 30000;         // a retry budget is restored after this much PLAYING
  var MAX_LOAD_AGE_MS = 12 * 3600 * 1000;     // the token's absolute lifetime: no retry after it
  var REPORT_EVERY_MS = 5000;
  var POST_MIN_GAP_MS = 1000;
  var BUFFERING_RELOAD_MS = 20000;            // stuck in BUFFERING with no error: one reload
  var TERMINAL_STOP_MS = 20000;               // on the "ended or expired" screen, then close the app
  var PAUSED_STOP_MS = 20 * 60 * 1000;        // paused this long (TV on another input, or a voice pause): close the app
  var IDLE_STOP_MS = 5 * 60 * 1000;           // nothing loaded (or a final error): close the app (CAF's default)
  var LATENCY_SEEK_S = 25;                    // further behind live than this: seek to the live edge once
  var CATCH_UP_BEHIND_S = 5;                  // this far behind the live position after a stall ...
  var CATCH_UP_AFTER_PLAYING_MS = 120000;     // ... and playing cleanly for 2 minutes: seek to the live edge
  var PROBE_MIN_GAP_MS = 3000;
  var MAX_REPORT_BODY = 2000;                 // the engine refuses report bodies over 2 KiB (MAX_REPORT_BYTES)
  var KEY_LOG_MAX = 12;                       // last key events kept for the diagnostics probe
  var KEY_LOG_REPORT = 6;                     // of which this many go in each report (2 KiB body limit)
  var MAX_TRACKS = 16;                        // per kind, in reports
  var MAX_TRACK_TEXT = 64;                    // characters of a track name or language, in reports and preferences
  var TRACK_CAPTURE_MS = 800;                 // after an EDIT_TRACKS_INFO / EDIT_AUDIO_TRACKS: read what is active

  // Measured in harness/ on the 2 s / 10-segment reference stream (REPORT.md): the picture moves 0.3 to 1.4 s
  // after LOAD (CAF's default rebufferingGoal of 10 s: 4.3 to 6.5 s). Shaka starts PRESENTATION_DELAY_S behind
  // the end of the newest segment; measured latency was 6.4 to 9.8 s, that is delay - 0.1 to + 3.3 s (where in
  // the 2 s segment cycle the load falls, plus the time to fetch a new segment). That 3.4 s spread only fits the
  // 6 to 10 s target with a delay of 6.5. The buffer swings between 4.2 and 6.7 s; a delay of 6 held 3.5 to 5.5 s
  // and froze for 0.25 s in a 5 s network hiccup, where 6.5 kept 1.1 to 1.5 s and did not.
  // Fast preset, for the engine's `[cast] segment_ms = 1000` (video.m3u8 lists ~1.0 s EXTINFs). Measured on a real host:
  // segment publish interval p50 1.00 s, p99 1.75 s, max 3.5 s (9 gaps > 1.5 s per 5 min), so the old 3 s delay / 1.5 s
  // goals rebuffered. Base margin: presentation delay 5.5 s, rebufferingGoal and autoResumeDuration 3 s, bufferingGoal
  // 10 s, bufferBehind 10 s. The margin is adaptive (see <margin-pure>): every stall adds a 0.5 s step to the delay and
  // the goals (cap +2.5 s), given back one step per 5 minutes of stable playback. The engine keeps a 10-segment window
  // = 10 s seekable: delay + rebufferingGoal must stay inside it (6 segments under CAF's 10 s goal loops).
  var PRESENTATION_DELAY_S = 6.5;
  var RETRY = { maxAttempts: 6, baseDelay: 500, backoffFactor: 1.5, fuzzFactor: 0.5, timeout: 8000 };
  var SHAKA_CONFIG = {
    streaming: {
      bufferingGoal: 12, rebufferingGoal: 4, bufferBehind: 16, stallThreshold: 3, retryParameters: RETRY
    },
    manifest: { retryParameters: RETRY, defaultPresentationDelay: PRESENTATION_DELAY_S }
  };
  var FAST_PRESENTATION_DELAY_S = 5.5;
  var FAST_REBUFFERING_GOAL_S = 3;            // also the autoResumeDuration
  var FAST_AUTO_RESUME_S = 3;
  var FAST_WINDOW_S = 10;                     // the engine's 10 x 1 s playlist window
  var MARGIN_STEP_S = 0.5;                    // one adaptive step per stall
  var MARGIN_MAX_S = 2.5;                       // cap on the adaptive extra margin
  var MARGIN_DECAY_MS = 5 * 60 * 1000;        // stable playback this long gives one step back
  var FAST_SHAKA_CONFIG = {
    streaming: {
      bufferingGoal: 10, rebufferingGoal: FAST_REBUFFERING_GOAL_S, bufferBehind: 10, stallThreshold: 3, retryParameters: RETRY
    },
    manifest: { retryParameters: RETRY, defaultPresentationDelay: FAST_PRESENTATION_DELAY_S }
  };
  // <margin-pure>
  /** One step more margin after a stall, capped at MARGIN_MAX_S. */
  function marginRaise(m) { return Math.min(MARGIN_MAX_S, Math.round((m + MARGIN_STEP_S) * 100) / 100); }
  /** One step back after MARGIN_DECAY_MS of stable playback, never below 0. */
  function marginDecay(m, stableMs) {
    return stableMs >= MARGIN_DECAY_MS ? Math.max(0, Math.round((m - MARGIN_STEP_S) * 100) / 100) : m;
  }
  /**
   * The fast preset's figures for margin m. The delay (buffer depth that absorbs a late segment) carries the whole
   * margin; the goals rise with it while the playhead-reposition constraint holds: Shaka's seek range is the window
   * minus the delay and must stay >= rebufferingGoal (else a reposition loops), so the goal is held to 9.5 s - delay
   * (never below 1.5 s) and gives way to the delay at the top of the range.
   */
  function marginPlan(m) {
    var delay = FAST_PRESENTATION_DELAY_S + m;
    var goal = Math.max(1.5, Math.min(FAST_REBUFFERING_GOAL_S + m, FAST_WINDOW_S - 0.5 - delay));
    return { margin: m, delay: delay, rebuffering: goal, autoResume: goal };
  }
  // </margin-pure>
  var FAST_SEGMENT_MAX_S = 1.5;               // every listed EXTINF at most this long = the engine's 1 s segments (2 s: 2.0+)
  var PRESET_TIMEOUT_MS = 1500;               // the one extra GET of video.m3u8 before LOAD proceeds; failure = default preset
  var fast = false;                           // the current stream uses the 1 s preset
  var presentationDelay = PRESENTATION_DELAY_S;
  var marginS = 0;                            // adaptive extra margin of the fast preset (0..MARGIN_MAX_S)
  var selfSeekUntil = 0;                      // BUFFERING until then comes from the receiver's own margin seek: not a stall
  var marginStableSince = 0;                  // start of the stable stretch the decay counts from

  var SENTENCE = {
    foreign: 'This receiver only plays Conspect cast streams',
    ended: 'The cast stream has ended or its link expired. Start the cast again.',
    network: 'The TV cannot reach the Conspect server.',
    decode: 'This TV cannot decode the stream',
    generic: 'Playback failed'
  };

  var context = cast.framework.CastReceiverContext.getInstance();
  var playerManager = context.getPlayerManager();
  var EventType = cast.framework.events.EventType;
  var messages = cast.framework.messages;

  var keyLog = [];                            // last key events as this TV's remote delivers them: {k,kc,w,c,a,t}
  var overlay = document.getElementById('overlay');
  var elBusyTitle = document.getElementById('busy-title');
  var elBusyLine = document.getElementById('busy-line');
  var elErrSentence = document.getElementById('error-sentence');
  var elErrCode = document.getElementById('error-code');
  var elErrTitle = document.getElementById('error-title');
  var elErrNext = document.getElementById('error-next');
  var elIdleLine = document.getElementById('idle-line');
  var elIdleHint = document.getElementById('idle-hint');
  var elBusyHint = document.getElementById('busy-hint');
  var busyHintTimer = null;

  // The last accepted load: {url, base, tag, title, at, media, customData, codecs, choice, pendingIds}. null = nothing
  // to play. choice = the track choice to keep across this file's own reloads: {audio: {language, name} | null (no
  // preference), text: {language, name} | null (subtitles off) | undefined (no preference)}. pendingIds = the
  // LoadRequest's activeTrackIds, resolved against the manifest's tracks once the load completes.
  var current = null;
  var state = 'idle';            // idle | loading | buffering | playing | error
  var lastError = null;          // the error part of a report
  var terminal = false;          // the token is gone: no retry
  var selfLoad = false;          // the LOAD in the interceptor is our own retry
  var retryCount = 0;
  var retryTimer = null;
  var bufferingTimer = null;
  var stopTimer = null;
  var playingSince = 0;
  var playingResetTimer = null;
  var bufferingReloadDone = false;
  var liveSeekAt = 0;
  var rejectedAt = 0;
  var idleTimer = null;
  var pausedTimer = null;
  var lastPostAt = 0;
  var lastProbeAt = 0;
  var stalls = 0;                // BUFFERING entered after the first PLAYING of a load
  // The last few stalls of this load, for the report (why a freeze happened, not only how many): each is
  // {at: seconds since the load, ms: how long it lasted (null while it lasts), buf: buffer ahead when it began,
  // rung, ct: playhead}. Bounded; the oldest is dropped.
  var stallLog = [];
  var STALL_LOG_MAX = 4;
  var stallOpen = null;
  var loadAt = 0;
  var hadPlaying = false;
  var tracksReady = false;       // PLAYER_LOAD_COMPLETE seen for the load in the player: the track managers answer
  // Bumped on every accepted LOAD that is not our own retry, and on stop/finish. An in-flight probe (token check,
  // retry, buffering watchdog) or report POST started under an older generation must not act on `current`: it may
  // have been replaced (a new LOAD) or cleared (stop/finish) by the time an old XMLHttpRequest answers.
  var loadGeneration = 0;

  function info() {
    var a = Array.prototype.slice.call(arguments);
    a.unshift(LOG);
    try { console.info.apply(console, a); } catch (e) { /* console missing */ }
  }

  /** Text safe for logs and reports: a token in a URL or path is cut to its first 6 characters. */
  function redact(text) {
    return String(text).replace(/\/cast\/([A-Za-z0-9_-]{6})[A-Za-z0-9_-]{14,}/g, '/cast/$1...');
  }

  function now() { return Date.now(); }

  function clear(timer) { if (timer !== null) { clearTimeout(timer); } return null; }

  function mediaElement() {
    var el = document.getElementById('player');
    try {
      if (el && typeof el.getMediaElement === 'function') { return el.getMediaElement(); }
      if (el && el.shadowRoot) { return el.shadowRoot.querySelector('video'); }
    } catch (e) { /* not upgraded yet */ }
    return document.querySelector('video');
  }

  function setState(next, why) {
    if (state !== next) { info('state', state, '->', next, why || ''); }
    state = next;
    overlay.setAttribute('data-state', next);
    remoteStateChanged();
    var title = current && current.title ? current.title : '';
    elBusyTitle.textContent = title;
    var S0 = remoteStrings;
    elBusyLine.textContent = next === 'buffering' ? S0.buffering : (retryCount > 0 ? S0.reconnecting : S0.connecting);
    elIdleLine.textContent = S0.idleLine;
    elIdleHint.textContent = S0.idleHint;
    elBusyHint.textContent = '';
    if (next === 'loading' || next === 'buffering') {
      busyHintTimer = clear(busyHintTimer);
      busyHintTimer = setTimeout(function () { elBusyHint.textContent = remoteStrings.slowHint; }, 12000);
    } else { busyHintTimer = clear(busyHintTimer); }
    if (next === 'error' && lastError) {
      var copy = errorCopy(lastError.kind, S0, current && current.codec, codeLine(lastError));
      elErrTitle.textContent = copy.title;
      elErrSentence.textContent = copy.cause;
      elErrNext.textContent = copy.next;
      elErrCode.textContent = codeLine(lastError);
    }
  }

  function codeLine(err) {
    var parts = [];
    if (err.code !== null && err.code !== undefined) { parts.push(String(err.code)); }
    if (err.detailed && err.detailed !== err.code) { parts.push(String(err.detailed)); }
    if (err.shaka_code) { parts.push('shaka ' + err.shaka_code); }
    if (err.http) { parts.push('http ' + err.http); }
    return parts.join(' / ');
  }

  // ---------------------------------------------------------------- stats and reports

  function num(v, digits) {
    if (typeof v !== 'number' || !isFinite(v)) { return null; }
    var m = Math.pow(10, digits || 0);
    return Math.round(v * m) / m;
  }

  function bufferAhead(video) {
    try {
      var b = video.buffered;
      var t = video.currentTime;
      for (var i = 0; i < b.length; i++) {
        if (t >= b.start(i) - 0.25 && t <= b.end(i)) { return b.end(i) - t; }
      }
    } catch (e) { /* no buffer yet */ }
    return 0;
  }

  /**
   * Seconds behind the player's own live position (the end of the seekable range, which Shaka keeps
   * PRESENTATION_DELAY_S behind the newest segment). About 0 in normal play; grows by the length of every stall.
   * Does not depend on the TV's wall clock.
   */
  function behindLive() {
    try {
      var range = playerManager.getLiveSeekableRange();
      if (range && typeof range.end === 'number' && range.end > 0) {
        return Math.max(0, range.end - playerManager.getCurrentTimeSec());
      }
    } catch (e) { /* not live yet */ }
    return null;
  }

  /** Seconds behind live: Shaka's liveLatency (PDT against the TV clock) or, without it, the seekable range. */
  function latency(st) {
    if (st && typeof st.liveLatency === 'number' && isFinite(st.liveLatency) && st.liveLatency > 0) {
      return st.liveLatency;
    }
    var behind = hadPlaying ? behindLive() : null;      // before the first frame the playhead is not placed yet
    return behind === null ? null : behind + presentationDelay;
  }

  function buildStats() {
    if (!current) { return null; }
    var st = {};
    try { st = playerManager.getStats() || {}; } catch (e) { st = {}; }
    var video = mediaElement();
    var quality = null;
    try { quality = video && video.getVideoPlaybackQuality ? video.getVideoPlaybackQuality() : null; } catch (e2) { quality = null; }
    return {
      width: num(st.width || (video && video.videoWidth)),
      height: num(st.height || (video && video.videoHeight)),
      bitrate: num(st.streamBandwidth),
      buffer_s: video ? num(bufferAhead(video), 1) : null,
      latency_s: num(latency(st), 1),
      decoded: num(quality ? quality.totalVideoFrames : st.decodedFrames),
      dropped: num(quality ? quality.droppedVideoFrames : st.droppedFrames),
      stalls: stalls,
      stall_log: stallLog.length ? stallLog.slice() : null,
      current_time: video ? num(video.currentTime, 1) : null
    };
  }

  function shakaVersion() {
    try { return window.shaka && window.shaka.Player ? String(window.shaka.Player.version) : ''; } catch (e) { return ''; }
  }

  // ---------------------------------------------------------------- tracks (#418)

  /** A track name or language safe for reports and comparisons: no control characters, at most 64 characters. */
  function cleanText(v) {
    if (typeof v !== 'string') { return null; }
    var s = v.replace(/[\u0000-\u001f\u007f-\u009f\u2028\u2029]/g, '').slice(0, MAX_TRACK_TEXT);
    return s.length ? s : null;
  }

  /** {audio: [Track], text: [Track], audioActive: id|null, textActive: [id]} or null before PLAYER_LOAD_COMPLETE. */
  function loadedTracks() {
    if (!tracksReady) { return null; }     // the managers would log an error (and throw) until the load completes
    try {
      var atm = playerManager.getAudioTracksManager();
      var ttm = playerManager.getTextTracksManager();
      var audio = atm.getTracks() || [];
      var text = ttm.getTracks() || [];
      var active = atm.getActiveId();
      return {
        audio: audio, text: text,
        audioActive: typeof active === 'number' ? active : null,
        textActive: ttm.getActiveIds() || []
      };
    } catch (e) { return null; }     // nothing loaded (the managers throw until the load completes)
  }

  function trackDoc(track, active) {
    return {
      id: typeof track.trackId === 'number' ? track.trackId : null,
      name: cleanText(track.name), language: cleanText(track.language), active: !!active
    };
  }

  /** The report's tracks part: {audio: [{id, name, language, active}], text: [...]} (at most 16 each), or null. */
  function buildTracks() {
    if (!current) { return null; }
    var t = loadedTracks();
    if (!t) { return null; }
    var audio = [];
    var text = [];
    for (var i = 0; i < t.audio.length && audio.length < MAX_TRACKS; i++) {
      audio.push(trackDoc(t.audio[i], t.audio[i].trackId === t.audioActive));
    }
    for (var j = 0; j < t.text.length && text.length < MAX_TRACKS; j++) {
      text.push(trackDoc(t.text[j], t.textActive.indexOf(t.text[j].trackId) >= 0));
    }
    return { audio: audio, text: text };
  }

  function choiceOf(track) {
    return track ? { language: cleanText(track.language), name: cleanText(track.name) } : null;
  }

  /** The track of `list` that best matches a remembered choice: language + name, else name, else language. */
  function bestTrack(list, want) {
    if (!want || (!want.name && !want.language)) { return null; }
    var byName = null;
    var byLanguage = null;
    for (var i = 0; i < list.length; i++) {
      var name = cleanText(list[i].name);
      var language = cleanText(list[i].language);
      var nameOk = !!want.name && name === want.name;
      var languageOk = !!want.language && !!language && language.toLowerCase() === want.language.toLowerCase();
      if (nameOk && (languageOk || !want.language)) { return list[i]; }
      if (nameOk && byName === null) { byName = list[i]; }
      if (languageOk && byLanguage === null) { byLanguage = list[i]; }
    }
    return byName || byLanguage;
  }

  /**
   * The sender's preference from a LOAD's customData: audioLanguage/audioName, textLanguage/textName (textLanguage
   * null = subtitles off). Returns {audio, text} in the `current.choice` shape.
   */
  function choiceFromCustom(custom) {
    var choice = { audio: null, text: undefined };
    var al = cleanText(custom.audioLanguage);
    var an = cleanText(custom.audioName);
    if (al || an) { choice.audio = { language: al, name: an }; }
    if (custom.textLanguage === null) {
      choice.text = null;
    } else {
      var tl = cleanText(custom.textLanguage);
      var tn = cleanText(custom.textName);
      if (tl || tn) { choice.text = { language: tl, name: tn }; }
    }
    return choice;
  }

  /** LoadRequest.activeTrackIds: kept for PLAYER_LOAD_COMPLETE (integers only, bounded); anything else = none. */
  function trackIds(raw) {
    if (!raw || typeof raw.length !== 'number') { return null; }
    var ids = [];
    for (var i = 0; i < raw.length && ids.length < 2 * MAX_TRACKS; i++) {
      if (typeof raw[i] === 'number' && isFinite(raw[i]) && Math.floor(raw[i]) === raw[i]) { ids.push(raw[i]); }
    }
    return ids.length ? ids : null;
  }

  /** Once loaded: LoadRequest.activeTrackIds name manifest tracks (unknown ids are ignored) and win per kind. */
  function resolvePendingIds(t) {
    var ids = current.pendingIds;
    current.pendingIds = null;
    if (!ids) { return; }
    var audio = null;
    var text = null;
    for (var i = 0; i < ids.length; i++) {
      for (var a = 0; a < t.audio.length; a++) { if (t.audio[a].trackId === ids[i]) { audio = t.audio[a]; } }
      for (var b = 0; b < t.text.length; b++) { if (t.text[b].trackId === ids[i]) { text = t.text[b]; } }
    }
    if (audio) { current.choice.audio = choiceOf(audio); }
    if (text) { current.choice.text = choiceOf(text); }
    // activeTrackIds lists every active track: known ids without a text track mean subtitles off, unless the
    // sender's customData asked for a text track explicitly.
    else if (audio && current.choice.text === undefined) { current.choice.text = null; }
  }

  /** PLAYER_LOAD_COMPLETE (every load, our reloads included): put the remembered choice on the manifest's tracks. */
  function applyChoice() {
    if (!current) { return; }
    var t = loadedTracks();
    if (!t) { return; }
    resolvePendingIds(t);
    var choice = current.choice;
    try {
      var audio = bestTrack(t.audio, choice.audio);
      if (audio && audio.trackId !== t.audioActive) {
        info('audio track ->', cleanText(audio.name), cleanText(audio.language));
        playerManager.getAudioTracksManager().setActiveById(audio.trackId);
      }
      if (choice.text === null) {
        if (t.textActive.length) { info('subtitles off'); playerManager.getTextTracksManager().setActiveByIds([]); }
      } else if (choice.text) {
        var text = bestTrack(t.text, choice.text);
        if (text && t.textActive.indexOf(text.trackId) < 0) {
          info('text track ->', cleanText(text.name), cleanText(text.language));
          playerManager.getTextTracksManager().setActiveByIds([text.trackId]);
        }
      }
    } catch (e) { info('track choice not applied:', e && e.message); }
  }

  /** After a sender changed tracks: remember what is active now (language + name; ids change across reloads). */
  function captureChoice() {
    if (!current) { return; }
    var t = loadedTracks();
    if (!t) { return; }
    var audio = null;
    var text = null;
    for (var i = 0; i < t.audio.length; i++) { if (t.audio[i].trackId === t.audioActive) { audio = t.audio[i]; } }
    for (var j = 0; j < t.text.length; j++) { if (t.textActive.indexOf(t.text[j].trackId) >= 0) { text = t.text[j]; } }
    if (audio) { current.choice.audio = choiceOf(audio); }
    current.choice.text = text ? choiceOf(text) : null;
    rungs('chosen', current.choice.audio, !!text);
    info('track choice: audio', JSON.stringify(current.choice.audio), 'text', JSON.stringify(current.choice.text));
    report('tracks');
    if (remoteOpen) { remoteRender(); }
  }

  function scheduleCapture() {
    var generation = loadGeneration;
    setTimeout(function () { if (generation === loadGeneration) { captureChoice(); } }, TRACK_CAPTURE_MS);
  }

  /**
   * EDIT_TRACKS_INFO from a sender. CAF itself refuses a request naming an id that is not in media.tracks
   * (INVALID_REQUEST, before this interceptor; measured): nothing changes and the choice stays. Defence in depth
   * here: only ids of the manifest's tracks pass, a language is bounded. A sender cannot add tracks (that needs a
   * LOAD, whose media.tracks this file drops).
   */
  function onEditTracks(request) {
    if (request && request.activeTrackIds) {
      var t = loadedTracks();
      var ids = trackIds(request.activeTrackIds) || [];
      var known = [];
      for (var i = 0; t && i < ids.length; i++) {
        var hit = false;
        for (var a = 0; a < t.audio.length; a++) { if (t.audio[a].trackId === ids[i]) { hit = true; } }
        for (var b = 0; b < t.text.length; b++) { if (t.text[b].trackId === ids[i]) { hit = true; } }
        if (hit && known.indexOf(ids[i]) < 0) { known.push(ids[i]); }
      }
      if (known.length !== request.activeTrackIds.length) { info('EDIT_TRACKS_INFO: unknown track ids dropped'); }
      request.activeTrackIds = known;
    }
    if (request && request.language !== undefined) { request.language = cleanText(request.language) || undefined; }
    scheduleCapture();
    return request;
  }

  function onEditAudioTracks(request) {
    if (request && request.language !== undefined) { request.language = cleanText(request.language) || undefined; }
    scheduleCapture();
    return request;
  }

  /**
   * Per load: Shaka starts on the remembered audio language/name (no switch after the start). The configured
   * playbackConfig is copied, never changed: the preference belongs to this load only.
   */
  /** ES5 copy of `from` with `over` applied (old Cast firmware lacks ES2015 APIs). */
  function copyOver(from, over) {
    var out = {};
    var k;
    for (k in from) { if (Object.prototype.hasOwnProperty.call(from, k)) { out[k] = from[k]; } }
    for (k in over) { if (Object.prototype.hasOwnProperty.call(over, k)) { out[k] = over[k]; } }
    return out;
  }

  function playbackInfo(loadRequest, playbackConfig) {
    if (rungs('own', loadRequest) && playbackConfig) {
      // A MoQ / WebRTC picture of the ladder: CAF's default holds playback until autoResumeDuration seconds are
      // buffered (4 s here, for HLS), which a 0.4 s live edge never reaches. Per load, never the shared config.
      try {
        var push = new cast.framework.PlaybackConfig();
        for (var pk in playbackConfig) { if (Object.prototype.hasOwnProperty.call(playbackConfig, pk)) { push[pk] = playbackConfig[pk]; } }
        push.autoResumeDuration = 0.1;
        push.autoPauseDuration = 0;
        return push;
      } catch (e0) { info('push playback config not adapted:', e0 && e0.message); return playbackConfig; }
    }
    var want = current && current.choice ? current.choice.audio : null;
    if ((!want && !fast) || !playbackConfig) { return playbackConfig; }
    try {
      var copy = new cast.framework.PlaybackConfig();
      for (var k in playbackConfig) {
        if (Object.prototype.hasOwnProperty.call(playbackConfig, k)) { copy[k] = playbackConfig[k]; }
      }
      var shakaConfig = {};
      var base = fast ? FAST_SHAKA_CONFIG : (playbackConfig.shakaConfig || {});
      for (var s in base) { if (Object.prototype.hasOwnProperty.call(base, s)) { shakaConfig[s] = base[s]; } }
      if (fast) {
        var plan = marginPlan(marginS);
        shakaConfig.streaming = copyOver(base.streaming, { rebufferingGoal: plan.rebuffering });
        shakaConfig.manifest = copyOver(base.manifest, { defaultPresentationDelay: plan.delay });
        copy.autoResumeDuration = plan.autoResume;
      }
      if (want && want.language) { shakaConfig.preferredAudioLanguage = want.language; }
      if (want && want.name) { shakaConfig.preferredAudioLabel = want.name; }
      copy.shakaConfig = shakaConfig;
      return copy;
    } catch (e) { info('playback config not adapted:', e && e.message); return playbackConfig; }
  }

  /**
   * One GET of <base>video.m3u8: every EXTINF <= 1.5 s means the engine's 1 s segments (fast preset).
   * cb(true|false) exactly once; any failure = the default 2 s preset.
   */
  function detectPreset(base, cb) {
    var done = false;
    var finish = function (isFast) { if (!done) { done = true; cb(isFast); } };
    try {
      var xhr = new XMLHttpRequest();
      xhr.open('GET', base + 'video.m3u8', true);
      xhr.timeout = PRESET_TIMEOUT_MS;
      xhr.onload = function () {
        var re = /#EXTINF:([0-9.]+)/g; var m; var n = 0; var max = 0;
        while (xhr.status === 200 && (m = re.exec(xhr.responseText || '')) !== null) { n += 1; max = Math.max(max, parseFloat(m[1])); }
        finish(n >= 2 && max <= FAST_SEGMENT_MAX_S);
      };
      xhr.onerror = function () { finish(false); };
      xhr.ontimeout = xhr.onerror;
      xhr.send();
    } catch (e) { finish(false); }
  }

  function buildReport() {
    return {
      v: 1,
      state: state,
      error: lastError ? {
        code: lastError.code, detailed: lastError.detailed, reason: lastError.reason,
        shaka_code: lastError.shaka_code, shaka_category: lastError.shaka_category,
        severity: lastError.severity, message: lastError.message
      } : null,
      stats: buildStats(),
      tracks: buildTracks(),
      shaka: shakaVersion(),
      caf: String(cast.framework.VERSION || ''),
      device: String(navigator.userAgent).slice(0, 200),
      transport: ladder('transport'),
      keys: keyLog.length ? keyLog.slice(-KEY_LOG_REPORT) : null,
      nerd: nerdWanted() ? collectNerd(false) : null,
      build: RECEIVER_BUILD,
      at_ms: now()
    };
  }

  /** probe.js (ADR-0114 slice 2), when it loaded: ladder('start', opts), ladder('stop'), ladder('transport'). */
  function ladder(what, opts) {
    var p = window.ConspectProbe;
    try { return p && typeof p[what] === 'function' ? p[what](opts) || null : null; } catch (e) { return null; }
  }

  /** ladder.js (ADR-0114 slices 4, 5), when it loaded: rungs('begin', opts), rungs('stop'), rungs('own', request), ... */
  function rungs(what, arg, arg2) {
    var l = window.ConspectLadder;
    var fn = l ? l[what] : null;
    try { return typeof fn === 'function' ? fn(arg, arg2) : null; } catch (e) { return null; }
  }

  /** What the session must carry, for the ladder call: subtitles on, or the remembered audio track's name. */
  function need() {
    var c = current && current.choice;
    return { subtitles: !!(c && c.text), audio: c && c.audio && c.audio.name ? c.audio.name : null };
  }

  function broadcast(report, senderId) {
    try {
      if (report && fitReport(report, MAX_REPORT_BODY) === null) { return; }
      if (!senderId && context.getSenders().length === 0) { return; }
      context.sendCustomMessage(NS, senderId, report);
    } catch (e) { info('custom message not sent:', redact(e && e.message ? e.message : e)); }
  }

  /** The UTF-8 byte length of a string (lone surrogates count 3, as they are sent replaced). */
  function utf8Length(text) {
    var n = 0;
    for (var i = 0; i < text.length; i++) {
      var c = text.charCodeAt(i);
      if (c < 0x80) { n += 1; } else if (c < 0x800) { n += 2; }
      else if (c >= 0xD800 && c <= 0xDBFF && i + 1 < text.length && (text.charCodeAt(i + 1) & 0xFC00) === 0xDC00) { n += 4; i++; }
      else { n += 3; }
    }
    return n;
  }

  /** Fewer fields of a nerd object, for the 2 KiB budget: the essentials only. */
  function shrinkNerd(n) {
    return { v: 1, at_ms: n.at_ms, rung: n.rung, rung_mode: n.rung_mode, rtt_ms: n.rtt_ms, latency_ms: n.latency_ms, buffer_s: n.buffer_s,
      res: n.res, frames: n.frames, steps: n.steps ? n.steps.slice(-3) : null, env: n.env };
  }

  /**
   * The JSON of `report` within `limit` UTF-8 bytes, shrinking in a fixed order: nerd to its essentials, keys to 3, the
   * tracks, the keys, nerd, the device string, the error message; null when it still does not fit. Mutates `report`.
   * One function for the engine POST and the Cast channel (the same cap: senders and engine see one document).
   */
  function fitReport(report, limit) {
    var body = JSON.stringify(report);
    function over() { return utf8Length(body) > limit; }
    function step(cond, fn) { if (over() && cond) { fn(); body = JSON.stringify(report); } }
    step(report.nerd, function () { report.nerd = shrinkNerd(report.nerd); });
    step(report.keys, function () { report.keys = report.keys.slice(-3); });
    step(report.tracks, function () { report.tracks = null; });
    step(report.stats && report.stats.stall_log, function () { report.stats.stall_log = report.stats.stall_log.slice(-2); });
    step(report.keys, function () { report.keys = null; });
    step(report.nerd, function () { report.nerd = null; });
    step(report.device, function () { report.device = String(report.device).slice(0, 60); });
    step(report.error && report.error.message, function () { report.error.message = String(report.error.message).slice(0, 120); });
    return over() ? null : body;
  }

  /** POST the report to <token base>report: at most one per second, dropped (not queued) when too soon. */
  function post(report) {
    if (!current || terminal) { return; }
    var generation = loadGeneration;
    var t = now();
    if (t - lastPostAt < POST_MIN_GAP_MS) { return; }
    lastPostAt = t;
    var body = fitReport(report, MAX_REPORT_BODY);
    if (body === null) { return; }
    try {
      var xhr = new XMLHttpRequest();
      xhr.open('POST', current.base + 'report', true);
      xhr.setRequestHeader('Content-Type', 'application/json');
      xhr.timeout = 4000;
      var sentAt = now();
      xhr.onload = function () {
        lastRttMs = now() - sentAt;
        // Obsolete: a LOAD replaced `current`, or stop/finish cleared it, since this request was sent (MEDIA-2).
        if (generation !== loadGeneration) { return; }
        // The token no longer exists on the server: confirm on master.m3u8 and end the cast.
        if (xhr.status === 404 || xhr.status === 403 || xhr.status === 410) { checkToken('report ' + xhr.status); }
      };
      xhr.onerror = function () { /* ignored: reports are best effort */ };
      xhr.ontimeout = xhr.onerror;
      xhr.send(body);
    } catch (e) { /* ignored */ }
  }

  function report(why) {
    var r = buildReport();
    broadcast(r);
    post(r);
    if (why) {
      info('report', why, r.state, r.stats ? JSON.stringify(r.stats) : '', r.error ? codeLine(lastError) : '');
    }
  }

  // ---------------------------------------------------------------- token probe

  /**
   * GET master.m3u8. cb(status, text): status 0 = unreachable. Also learns the H.264 profile/level for messages.
   * The completion is dropped (cb is never called) once `loadGeneration` has moved on since the call: a LOAD
   * replacing `current`, or a stop/finish clearing it, invalidates every probe still in flight (MEDIA-2).
   */
  function probe(cb) {
    if (!current) { cb(0, ''); return; }
    var target = current;
    var generation = loadGeneration;
    var done = false;
    var finish = function (status, text) {
      if (done) { return; }
      done = true;
      if (generation !== loadGeneration) { return; }
      if (status === 200) {
        var m = /avc1\.([0-9A-Fa-f]{2})[0-9A-Fa-f]{2}([0-9A-Fa-f]{2})/.exec(text || '');
        if (m) {
          var profiles = { '42': 'Baseline', '4d': 'Main', '58': 'Extended', '64': 'High', '6e': 'High 10' };
          var p = profiles[m[1].toLowerCase()] || ('profile ' + parseInt(m[1], 16));
          target.codec = 'H.264 ' + p + ' level ' + (parseInt(m[2], 16) / 10).toFixed(1);
        }
      }
      cb(status, text || '');
    };
    try {
      var xhr = new XMLHttpRequest();
      xhr.open('GET', target.url, true);
      xhr.timeout = 5000;
      xhr.onload = function () { finish(xhr.status, xhr.responseText); };
      xhr.onerror = function () { finish(0, ''); };
      xhr.ontimeout = xhr.onerror;
      xhr.send();
    } catch (e) { finish(0, ''); }
  }

  function gone(status) { return status === 404 || status === 403 || status === 410 || status === 401; }

  /** Something answered 404/403 under the token: ask master.m3u8 (at most every 3 s) and end the cast if it is gone. */
  function checkToken(why) {
    if (!current || terminal) { return; }
    var t = now();
    if (t - lastProbeAt < PROBE_MIN_GAP_MS) { return; }
    lastProbeAt = t;
    probe(function (status) {
      info('token check after', why, '-> master', status);
      if (gone(status)) { endCast(status); }
    });
  }

  // ---------------------------------------------------------------- errors

  /** Turn a CAF ERROR event into the error part of a report, with an operator sentence. */
  function describe(e) {
    var inner = e && e.error ? e.error : {};
    var data = inner.shakaErrorData;
    var shakaCode = typeof inner.shakaErrorCode === 'number' ? inner.shakaErrorCode : null;
    var category = shakaCode !== null ? Math.floor(shakaCode / 1000) : null;
    var http = null;
    var uri = '';
    if (data && data.length) {
      if (typeof data[0] === 'string') { uri = data[0]; }
      if (shakaCode === 1001 && typeof data[1] === 'number') { http = data[1]; }
    }
    var detailed = typeof e.detailedErrorCode === 'number' ? e.detailedErrorCode : null;
    // CAF's MPL-style codes carry the HTTP status in the tail (3116404 = 311 + closure code 6 + 404).
    if (http === null && detailed !== null && detailed > 1000000) { http = detailed % 1000; }
    var kind = 'generic';
    if (gone(http)) {
      kind = 'ended';
    } else if (shakaCode === 1002 || shakaCode === 1003 || category === 1 || http !== null ||
        (detailed !== null && detailed >= 300 && detailed < 400) || detailed === 103) {
      kind = 'network';
    } else if (category === 3 || shakaCode === 4032 || shakaCode === 4033 ||
        (detailed !== null && (detailed === 102 || detailed === 104 || detailed === 110))) {
      kind = 'decode';
    }
    var message = SENTENCE[kind];
    if (kind === 'decode') { message += ' (' + (current && current.codec ? current.codec : 'H.264') + ').'; }
    var err = {
      code: detailed, detailed: detailed, reason: e.reason || inner.reason || null,
      shaka_code: shakaCode, shaka_category: category,
      severity: typeof e.severity === 'number' ? e.severity : (inner.shakaErrorSeverity || null),
      message: message, kind: kind, http: http, master: /\/master\.m3u8(\?|$)/.test(uri)
    };
    if (kind === 'generic') { err.message = SENTENCE.generic + ' (' + (codeLine(err) || 'unknown') + ').'; }
    return err;
  }

  function showError(err, why) {
    lastError = err;
    setState('error', why);
    report('error');
    armIdleStop();
  }

  /** The token is revoked or expired: final screen, stop the player (no request storm), then close the app. */
  function endCast(status) {
    if (terminal) { return; }
    terminal = true;
    ladder('stop');
    retryTimer = clear(retryTimer);
    bufferingTimer = clear(bufferingTimer);
    var base = lastError || {};
    lastError = {
      code: base.code || 311, detailed: base.detailed || null, reason: base.reason || null,
      shaka_code: base.shaka_code || null, shaka_category: base.shaka_category || null,
      severity: 2, message: SENTENCE.ended, kind: 'ended', http: status
    };
    setState('error', 'token gone (' + status + ')');
    broadcast(buildReport());
    try { playerManager.stop(); } catch (e) { /* nothing loaded */ }
    stopTimer = clear(stopTimer);
    stopTimer = setTimeout(function () { stopApp('stream ended'); }, TERMINAL_STOP_MS);
  }

  function stopApp(why) {
    info('closing the receiver app:', why);
    try { context.stop(); } catch (e) { info('context.stop failed', e && e.message); }
  }

  /** With disableIdleTimeout CAF never closes an idle app, so do it here after 5 minutes without a stream. */
  function armIdleStop() {
    idleTimer = clear(idleTimer);
    idleTimer = setTimeout(function () {
      if (state === 'idle' || state === 'error') { stopApp('idle for 5 minutes'); }
    }, IDLE_STOP_MS);
  }

  // ---------------------------------------------------------------- recovery

  function reload(why) {
    if (!current || terminal) { return; }
    info('reload:', why, 'stream', current.tag);
    var media = new messages.MediaInformation();
    media.contentId = current.url;
    media.contentUrl = current.url;
    media.customData = current.customData;
    media.metadata = current.metadata;
    var request = new messages.LoadRequestData();
    request.media = media;
    request.autoplay = true;
    selfLoad = true;
    try {
      var p = playerManager.load(request);
      if (p && p.catch) { p.catch(function (e) { info('reload rejected', redact(e && (e.reason || e.type || e.message) || e)); }); }
    } catch (e) { info('reload threw', redact(e && e.message)); }
  }

  /** After a fatal error or an unexpected end: probe the token, then load again after 2, 4, 8 s (3 attempts). */
  function scheduleRetry(err, why) {
    if (!current || terminal || retryTimer !== null) { return; }
    if (err) { lastError = err; }
    if (now() - current.at > MAX_LOAD_AGE_MS) { showError(lastError || describe({}), 'load older than 12 h'); return; }
    if (retryCount >= RETRY_DELAYS_MS.length) { showError(lastError || describe({}), 'retries used up'); return; }
    var delay = RETRY_DELAYS_MS[retryCount];
    retryCount += 1;
    info('retry', retryCount, 'of', RETRY_DELAYS_MS.length, 'in', delay, 'ms:', why);
    setState('loading', 'retry');
    report('retry');
    retryTimer = setTimeout(function () {
      retryTimer = null;
      probe(function (status) {
        if (gone(status)) { endCast(status); return; }
        reload('retry ' + retryCount + ' (master ' + status + ')');
      });
    }, delay);
  }

  function onError(e) {
    if (e && e.detailedErrorCode === 905 && now() - rejectedAt < 2000) { return; }  // our own LOAD rejection
    if (rungs('consume', 'error')) { return; }
    var err = describe(e || {});
    info('error', codeLine(err), 'severity', err.severity, 'kind', err.kind, err.master ? 'on master' : '');
    if (terminal || !current) { return; }
    // After a failed load CAF also fires a bare 905 (LOAD_FAILED) with no cause. The event before it carried the
    // cause (network, decode, ...): keep that one for the screen and the report.
    if (err.code === 905 && err.shaka_code === null && lastError && lastError.kind !== 'generic' &&
        (retryTimer !== null || state === 'error')) { return; }
    if (err.kind === 'ended') {
      lastError = err;
      if (err.master) { endCast(err.http); return; }
      checkToken('http ' + err.http);
    }
    if (err.severity === 1) {
      // Recoverable: the player goes on (Shaka retries live requests by itself). Shown in reports while not playing.
      if (state !== 'playing') { lastError = err; }
      return;
    }
    scheduleRetry(err, 'fatal error');
  }

  function onFinished(e) {
    var reason = e && e.endedReason;
    info('media finished:', reason);
    if (rungs('consume', 'finished', reason)) { return; }
    tracksReady = false;
    pausedTimer = clear(pausedTimer);
    bufferingTimer = clear(bufferingTimer);
    playingResetTimer = clear(playingResetTimer);
    if (terminal) { return; }
    var R = cast.framework.events.EndedReason;
    if (reason === R.INTERRUPTED || reason === R.LOAD_CANCELLED || reason === R.PRELOAD_INTERRUPTED) { return; }
    if (current && (reason === R.ERROR || reason === R.END_OF_STREAM)) {
      if (state !== 'error') { scheduleRetry(null, 'ended: ' + reason); }   // 'error': the retries are used up
      return;
    }
    // A sender stopped the stream.
    if (state === 'error' && !current) { return; }   // keep the rejected-LOAD screen
    current = null;
    ladder('stop');
    tracksReady = false;
    lastError = null;
    retryTimer = clear(retryTimer);
    loadGeneration += 1;    // invalidates every probe/report in flight for the stream that just stopped (MEDIA-2)
    setState('idle', 'stopped');
    report('finished');
    armIdleStop();
  }

  // ---------------------------------------------------------------- player events

  function onLoading() {
    var swapping = hadPlaying && !!rungs('swapping');     // a rung swap holds the last picture, no opaque screen
    tracksReady = false;
    idleTimer = clear(idleTimer);
    stopTimer = clear(stopTimer);
    hadPlaying = false;
    if (current) { setState(swapping ? 'buffering' : 'loading', 'player loading'); report('loading'); }
  }

  function armBufferingWatchdog() {
    if (bufferingTimer !== null) { return; }
    bufferingTimer = setTimeout(function () {
      bufferingTimer = null;
      if (!current || terminal || state === 'playing') { return; }
      probe(function (status) {
        if (gone(status)) { endCast(status); return; }
        if (!bufferingReloadDone) {
          bufferingReloadDone = true;
          reload('buffering for ' + (BUFFERING_RELOAD_MS / 1000) + ' s (master ' + status + ')');
          armBufferingWatchdog();
        } else {
          scheduleRetry(null, 'still buffering after a reload');
        }
      });
    }, BUFFERING_RELOAD_MS);
  }

  /**
   * Fast preset only: move to margin `next` while playing. Shaka takes the new goals at once; the playhead moves by the
   * change of the delay inside the buffered range (back = more margin, forward = the slow give-back), so the delay is
   * real without a reload. Returns true when the margin changed.
   */
  function setMargin(next, why) {
    if (!fast || next === marginS) { return false; }
    var before = marginPlan(marginS);
    var plan = marginPlan(next);
    marginS = next;
    presentationDelay = plan.delay;
    marginStableSince = now();
    try {
      var sp = shakaPlayer();
      if (sp && sp.configure) {
        sp.configure({ streaming: { rebufferingGoal: plan.rebuffering }, manifest: { defaultPresentationDelay: plan.delay } });
      }
    } catch (e) { /* the next load applies it */ }
    try {
      var onRung = rungs('rung');
      var range = playerManager.getLiveSeekableRange();
      if ((!onRung || onRung === 'hls') && range && typeof range.start === 'number') {
        var target = Math.max(range.start, playerManager.getCurrentTimeSec() - (plan.delay - before.delay));
        if (Math.abs(target - playerManager.getCurrentTimeSec()) > 0.05) { selfSeekUntil = now() + 4000; playerManager.seek(target); }
      }
    } catch (e2) { /* not live yet */ }
    info('margin', why, '->', next, 's (delay', plan.delay, 's, rebufferingGoal', plan.rebuffering, 's)');
    return true;
  }

  function onBuffering(e) {
    if (!current || terminal || retryTimer !== null) { return; }
    if (e && e.isBuffering === false) { onPlaying(); return; }
    if (state === 'buffering') { return; }
    var raise = false;
    if (hadPlaying && state === 'playing' && now() >= selfSeekUntil) {
      stalls += 1;
      raise = true;
      var sv = mediaElement();
      stallOpen = { at: num((now() - loadAt) / 1000, 1), ms: null, buf: sv ? num(bufferAhead(sv), 2) : null,
        rung: rungs('rung') || 'hls', ct: sv ? num(sv.currentTime, 1) : null };
      stallLog.push(stallOpen);
      if (stallLog.length > STALL_LOG_MAX) { stallLog.shift(); }
    }
    playingResetTimer = clear(playingResetTimer);
    setState('buffering', 'player buffering');
    if (raise) { setMargin(marginRaise(marginS), 'stall'); }
    armBufferingWatchdog();
    report('buffering');
  }

  /**
   * CAF reports PLAYING for about half a second at the start of every rebuffer (BUFFERING, PLAYING, BUFFERING).
   * The picture really moves when the element has data ahead and Shaka has not set its rate to 0 (its way to hold
   * playback while buffering).
   */
  function reallyPlaying() {
    var video = mediaElement();
    return playerManager.getPlayerState() === messages.PlayerState.PLAYING && !!video && !video.paused &&
        video.readyState >= 3 && video.playbackRate > 0;
  }

  /** Twice a second: promote to "playing" once the picture really moves (see reallyPlaying). */
  function sync() {
    if (!current || terminal || retryTimer !== null || state === 'playing' || state === 'error') { return; }
    if (reallyPlaying()) { onPlaying(); }
  }

  function onPlaying() {
    if (!current || terminal || !reallyPlaying()) { return; }
    bufferingTimer = clear(bufferingTimer);
    retryTimer = clear(retryTimer);
    idleTimer = clear(idleTimer);
    pausedTimer = clear(pausedTimer);
    var was = state;
    if (stallOpen) { stallOpen.ms = Math.round(Math.max(0, (now() - loadAt) / 1000 - stallOpen.at) * 1000); stallOpen = null; }
    hadPlaying = true;
    lastError = null;
    setState('playing', 'player playing');
    if (was !== 'playing') {
      playingSince = now();
      playingResetTimer = clear(playingResetTimer);
      playingResetTimer = setTimeout(function () {
        playingResetTimer = null;
        if (retryCount > 0 || bufferingReloadDone) { info('stable for 30 s: retry budget restored'); }
        retryCount = 0;
        bufferingReloadDone = false;
      }, RETRY_RESET_PLAYING_MS);
      report('playing');
    }
  }

  function onPause() {
    // Live only: senders cannot pause (no PAUSE command), but CAF pauses when the TV hides the app.
    if (!current || terminal || retryTimer !== null) { return; }
    if (playerManager.getPlayerState() !== messages.PlayerState.PAUSED) { return; }   // PAUSE also fires on teardown
    playingResetTimer = clear(playingResetTimer);
    setState('buffering', 'paused');
    elBusyLine.textContent = remoteStrings.paused;
    report('paused');
    // UNVERIFIED: a paused live player is expected to keep refreshing its playlists, which would keep the token
    // (and the engine's encoder) alive for the full 12 h. Closing after 20 minutes bounds that either way.
    if (pausedTimer === null) {
      pausedTimer = setTimeout(function () {
        pausedTimer = null;
        if (playerManager.getPlayerState() === messages.PlayerState.PAUSED) { stopApp('paused for 20 minutes'); }
      }, PAUSED_STOP_MS);
    }
  }

  /** UNVERIFIED on a device: CAF pauses on visibilitychanged(false); resume when the app is visible again. */
  function onVisibility(e) {
    info('visibility', e && e.isVisible);
    if (e && e.isVisible === false) { remoteClose(); }
    if (e && e.isVisible && current && !terminal &&
        playerManager.getPlayerState() === messages.PlayerState.PAUSED) {
      playerManager.play();
    }
  }

  /** Every 5 s: report, and when far behind the live edge (after a long stall or pause) jump to it once. */
  function tick() {
    if (!current) { return; }
    var r = buildReport();
    broadcast(r);
    post(r);
    var onRung = rungs('rung');
    if (onRung && onRung !== 'hls') { return; }   // the HLS catch-up seek is HLS-only
    if (fast && marginS > 0 && state === 'playing' && marginDecay(marginS, now() - Math.max(marginStableSince, playingSince)) < marginS) {
      setMargin(marginDecay(marginS, MARGIN_DECAY_MS), 'stable for 5 min');
      return;
    }
    var lat = r.stats ? r.stats.latency_s : null;
    var behind = behindLive();
    if (state !== 'playing' || lat === null || behind === null || now() - liveSeekAt < 60000) { return; }
    // (1) Far behind (a long pause): at once. Both figures must agree, because a wrong TV clock inflates `lat`.
    //     With a 20 s playlist window Shaka itself moves the playhead before this can happen (measured).
    // (2) A stall leaves the player that much later for good (measured: 7.5 s -> 16 s after one 12 s stall). The
    //     extra buffer is kept while the network is unsteady and given back after 2 minutes of clean playback.
    var far = lat > LATENCY_SEEK_S && behind > LATENCY_SEEK_S - presentationDelay - 4;
    var late = behind > CATCH_UP_BEHIND_S + (fast ? marginS : 0) && now() - playingSince > CATCH_UP_AFTER_PLAYING_MS;
    if (far || late) {
      var range = playerManager.getLiveSeekableRange();
      liveSeekAt = now();
      // The range end is already presentationDelay behind the newest segment; stay 1 s inside it.
      var target = Math.max(range.start || 0, range.end - 1 - (fast ? marginS : 0));
      info('latency', lat, 's,', num(behind, 1), 's behind the live position: seeking to the live edge at', num(target, 1));
      playerManager.seek(target);
    }
  }

  // ---------------------------------------------------------------- LOAD

  /**
   * Accept only <engine origin>/cast/<token>/master.m3u8. The engine is any https origin (the hosted receiver at
   * cast.conspect.studio plays every install's engine); plain http only on this page's own origin (a self-hosted
   * receiver). No credentials; a query or fragment is dropped. Returns {url, base, tag} or null.
   */
  function parseStreamUrl(raw) {
    if (typeof raw !== 'string' || raw.length === 0 || raw.length > 512) { return null; }
    var u;
    try { u = new URL(raw); } catch (e) { return null; }
    if (u.username || u.password) { return null; }
    if (u.protocol !== 'https:' && !(u.protocol === 'http:' && u.origin === location.origin)) { return null; }
    var m = PATH_RE.exec(u.pathname);
    if (!m) { return null; }
    return { url: u.origin + u.pathname, base: u.origin + '/cast/' + m[1] + '/', tag: m[1].slice(0, 6) };
  }

  function loadDebugOverlay() {
    if (window.cast && cast.debug && cast.debug.CastDebugLogger) { enableDebugOverlay(); return; }
    var s = document.createElement('script');
    s.src = DEBUG_SCRIPT;
    s.onload = enableDebugOverlay;
    s.onerror = function () { info('debug overlay script blocked or unreachable'); };
    document.head.appendChild(s);
  }

  function enableDebugOverlay() {
    try {
      var logger = cast.debug.CastDebugLogger.getInstance();
      logger.setEnabled(true);
      logger.showDebugLogs(true);
      info('debug overlay enabled by customData.debug');
    } catch (e) { info('debug overlay failed', e && e.message); }
  }

  function onLoad(request) {
    // The ladder client's own LOAD of a MoQ / WebRTC picture (ladder.js): CAF plays it as it is.
    if (rungs('own', request)) {
      retryTimer = clear(retryTimer);
      bufferingTimer = clear(bufferingTimer);
      return request;
    }
    var mine = selfLoad;
    selfLoad = false;
    var media = request && request.media ? request.media : null;
    var raw = media ? (media.contentUrl || media.contentId || media.entity || '') : '';
    var parsed = parseStreamUrl(raw);
    if (!parsed) {
      info('LOAD rejected: not a Conspect cast stream URL:', redact(String(raw).slice(0, 120)));
      rejectedAt = now();
      ladder('stop');
      rungs('stop');
      current = null;
      loadGeneration += 1;    // invalidates every probe/report in flight for the stream just dropped (MEDIA-2)
      terminal = false;
      retryTimer = clear(retryTimer);
      bufferingTimer = clear(bufferingTimer);
      lastError = {
        code: 905, detailed: 905, reason: messages.ErrorReason.INVALID_REQUEST, shaka_code: null,
        shaka_category: null, severity: 2, message: SENTENCE.foreign, kind: 'foreign', http: null
      };
      setState('error', 'load rejected');
      broadcast(buildReport());
      armIdleStop();
      var failure = new messages.ErrorData(messages.ErrorType.LOAD_FAILED);
      failure.reason = messages.ErrorReason.INVALID_REQUEST;
      return failure;
    }
    fast = false;                           // the default preset until detectPreset answers for this load
    presentationDelay = PRESENTATION_DELAY_S;
    var custom = media.customData || {};
    var title = typeof custom.title === 'string' ? custom.title :
        (media.metadata && typeof media.metadata.title === 'string' ? media.metadata.title : '');
    if (!mine || !current) {
      retryCount = 0;
      bufferingReloadDone = false;
      stalls = 0;
      stallLog = []; stallOpen = null; loadAt = now();
      marginS = 0;
      marginStableSince = 0;
      liveSeekAt = 0;
      lastError = null;
      current = { at: now(), codec: '', choice: choiceFromCustom(custom), pendingIds: trackIds(request.activeTrackIds) };
      // A new load (not our own retry of the same stream): any probe or report POST still in flight for the
      // previous `current` must be ignored once it answers (MEDIA-2). A retry keeps the generation: it is the
      // same stream, still current, and its own in-flight probe below must be allowed to complete.
      if (!mine) { loadGeneration += 1; }
    }
    terminal = false;
    retryTimer = clear(retryTimer);
    bufferingTimer = clear(bufferingTimer);
    stopTimer = clear(stopTimer);
    current.url = parsed.url;
    current.base = parsed.base;
    current.tag = parsed.tag;
    current.title = title.slice(0, 80);
    current.customData = custom;

    media.contentUrl = parsed.url;
    media.contentType = 'application/vnd.apple.mpegurl';
    media.streamType = messages.StreamType.LIVE;
    media.hlsSegmentFormat = messages.HlsSegmentFormat.FMP4;
    media.hlsVideoSegmentFormat = messages.HlsVideoSegmentFormat.FMP4;
    media.duration = -1;
    // Only the manifest's tracks: a sender-supplied track list (side-loaded text URLs) is dropped, and the
    // requested activeTrackIds are resolved against the manifest after the load (applyChoice), not by CAF.
    media.tracks = undefined;
    request.activeTrackIds = undefined;
    if (!media.metadata) {
      // Senders show this title. It also stops CAF logging "Cannot find section metadata" as an error on every
      // live load (its live programme-guide lookup runs only when media.metadata is absent).
      media.metadata = new messages.GenericMediaMetadata();
      media.metadata.title = current.title || 'Conspect';
    }
    current.metadata = media.metadata;
    request.autoplay = true;
    request.currentTime = undefined;       // always start at the live edge
    info('LOAD accepted: stream', parsed.tag, mine ? '(retry ' + retryCount + ')' : '', 'title:', current.title);
    if (!mine) {
      // One GET of master.m3u8: learns the H.264 profile/level for the decode message and ends at once on a dead token.
      var loadUs = ladder('monoUs');      // the probe's one receiver clock (null without probe.js)
      ladder('stop');
      probe(function (status, text) {
        if (gone(status)) { endCast(status); return; }
        if (status === 200) {
          var load = { base: current.base, master: text, video: mediaElement, playerManager: playerManager, loadUs: loadUs,
            need: need, reloadHls: reload };
          ladder('start', load);
          rungs('begin', { base: current.base, master: text, video: mediaElement, playerManager: playerManager,
            url: current.url, customData: current.customData, metadata: current.metadata, need: need, reloadHls: reload });
        }
      });
    }
    if (custom.debug === true) { loadDebugOverlay(); }
    setState('loading', 'load accepted');
    // CAF waits for the promise: the preset (Shaka goals for 1 s or 2 s segments) is chosen before the player loads.
    var presetGeneration = loadGeneration;
    return new Promise(function (resolve) {
      detectPreset(parsed.base, function (isFast) {
        // A newer LOAD, a stop or a reject moved on meanwhile: this answer must not install its preset (MEDIA-2).
        if (presetGeneration !== loadGeneration) { resolve(request); return; }
        fast = isFast;
        presentationDelay = isFast ? marginPlan(marginS).delay : PRESENTATION_DELAY_S;
        info('segment preset:', isFast ? '1 s (fast)' : '2 s (default)');
        resolve(request);
      });
    });
  }

  // ---------------------------------------------------------------- on-TV remote sheet (P1, redesigned)
  // A 10-foot bottom sheet opened with a remote key, in tabs: Audio, Subtitles (with style), Quality (transport) and
  // Stats for nerds. The pure part (catalogs, key classification, rows, focus moves, stats rows, error copy) sits
  // between the markers below and is unit-tested by tools/cast-proof/test-receiver-remote-unit.mjs; the DOM part
  // after it is covered by tools/cast-proof/test-receiver-tracks.mjs case g and test-receiver-ui.mjs (synthetic key
  // events in the real CAF page, with screenshots).

  // Strings by language (UI language = navigator.language prefix, English when unknown). Track names come from the
  // stream and are never translated. {0}, {1} are replaced in order. Stats labels are technical identifiers
  // (RTT, FPS, ...) and stay as they are in every language; the section headings are translated.
  var STRINGS = {
    en: {
      title: 'Playback settings', audio: 'Audio', subtitles: 'Subtitles', quality: 'Transport', stats: 'Stats', off: 'Off', selected: 'Current',
      none: 'Only one audio track', loadingTracks: 'Tracks are still loading', noText: 'No subtitles in this stream', track: 'Track {0}',
      playing: 'Playing', buffering: 'Buffering', loading: 'Connecting', paused: 'Paused', reconnecting: 'Reconnecting',
      behind: '{0} s behind live', latencyUnknown: 'latency unknown', rung: 'via {0}', live: 'LIVE',
      mono: 'Mono', stereo: 'Stereo', surround: '{0} channels',
      hint: 'Up/Down: choose \u00b7 OK: apply \u00b7 Left/Right: tabs \u00b7 Back: close',
      hintStats: 'Info: back to settings \u00b7 Left/Right: tab \u00b7 Up/Down: scroll \u00b7 Back: close',
      changed: '{0}: {1}',
      auto: 'Auto', autoNote: 'Chooses the fastest transport that works', q_hls: 'HLS', q_hlsNote: 'Most compatible, about 7 s behind live',
      q_moq: 'MoQ', q_moqNote: 'Low latency, about 1 s', q_webrtc: 'WebRTC', q_webrtcNote: 'Lowest latency, one audio track', q_srt: 'SRT',
      notSupported: 'Not on this TV', qualityNow: 'Now playing via {0}', lockedTo: 'Locked to {0}', notOffered: 'The server does not offer {0} now',
      styleSize: 'Size', styleBg: 'Background', styleEdge: 'Edge',
      v_small: 'Small', v_medium: 'Medium', v_large: 'Large', v_xlarge: 'Extra large',
      v_bgnone: 'None', v_bgtrans: 'Translucent', v_bgsolid: 'Solid', v_edgenone: 'None', v_edgeoutline: 'Outline', v_edgeshadow: 'Shadow',
      sec_conn: 'Connection', sec_latency: 'Latency', sec_buffer: 'Buffer', sec_video: 'Video', sec_audio: 'Audio', sec_subs: 'Subtitles', sec_sys: 'System', sec_steps: 'Step-downs',
      noSteps: 'none', na: 'n/a',
      touchHint: 'Tap a row to choose \u00b7 Swipe left/right: tabs \u00b7 Swipe down or tap outside: close', close: 'Close',
      idleLine: 'Ready to cast', idleHint: 'Choose this TV in the Cast menu of Conspect.',
      connecting: 'Connecting', slowHint: 'This is taking longer than usual. Check that the TV can reach the Conspect server.',
      e_foreign_t: 'Not a Conspect stream', e_foreign: 'This receiver only plays Conspect cast streams.', e_foreign_n: 'Start the cast again from the Conspect app.',
      e_ended_t: 'Cast ended', e_ended: 'The cast stream has ended or its link expired.', e_ended_n: 'Start the cast again from the Conspect app.',
      e_network_t: 'No connection', e_network: 'The TV cannot reach the Conspect server.', e_network_n: 'Check the TV\u2019s network and that the server is online. Playback retries by itself.',
      e_decode_t: 'Cannot play this video', e_decode: 'This TV cannot decode the stream', e_decode_n: 'Cast a different feed, or lower the output quality in Conspect.',
      e_generic_t: 'Playback stopped', e_generic: 'Playback failed', e_generic_n: 'Start the cast again. If it keeps failing, give the code below to your administrator.'
    },
    de: {
      title: 'Wiedergabe-Einstellungen', audio: 'Audio', subtitles: 'Untertitel', quality: 'Transport', stats: 'Statistik', off: 'Aus', selected: 'Aktuell',
      none: 'Nur eine Tonspur', loadingTracks: 'Spuren werden noch geladen', noText: 'Keine Untertitel in diesem Stream', track: 'Spur {0}',
      playing: 'Wiedergabe', buffering: 'Puffern', loading: 'Verbinden', paused: 'Pausiert', reconnecting: 'Neu verbinden',
      behind: '{0} s hinter Live', latencyUnknown: 'Latenz unbekannt', rung: 'via {0}', live: 'LIVE',
      mono: 'Mono', stereo: 'Stereo', surround: '{0} Kan\u00e4le',
      hint: 'Hoch/Runter: w\u00e4hlen \u00b7 OK: \u00fcbernehmen \u00b7 Links/Rechts: Tabs \u00b7 Zur\u00fcck: schlie\u00dfen',
      hintStats: 'Info: zur\u00fcck zu den Einstellungen \u00b7 Links/Rechts: Tab \u00b7 Hoch/Runter: scrollen \u00b7 Zur\u00fcck: schlie\u00dfen',
      changed: '{0}: {1}',
      auto: 'Automatisch', autoNote: 'W\u00e4hlt den schnellsten funktionierenden Transport', q_hls: 'HLS', q_hlsNote: 'Am kompatibelsten, etwa 7 s hinter Live',
      q_moq: 'MoQ', q_moqNote: 'Geringe Latenz, etwa 1 s', q_webrtc: 'WebRTC', q_webrtcNote: 'Geringste Latenz, eine Tonspur', q_srt: 'SRT',
      notSupported: 'Nicht auf diesem TV', qualityNow: 'L\u00e4uft \u00fcber {0}', lockedTo: 'Fest auf {0}', notOffered: 'Der Server bietet {0} gerade nicht an',
      styleSize: 'Gr\u00f6\u00dfe', styleBg: 'Hintergrund', styleEdge: 'Kante',
      v_small: 'Klein', v_medium: 'Mittel', v_large: 'Gro\u00df', v_xlarge: 'Sehr gro\u00df',
      v_bgnone: 'Keiner', v_bgtrans: 'Transparent', v_bgsolid: 'Deckend', v_edgenone: 'Keine', v_edgeoutline: 'Kontur', v_edgeshadow: 'Schatten',
      sec_conn: 'Verbindung', sec_latency: 'Latenz', sec_buffer: 'Puffer', sec_video: 'Video', sec_audio: 'Audio', sec_subs: 'Untertitel', sec_sys: 'System', sec_steps: 'Herabstufungen',
      noSteps: 'keine', na: 'k. A.',
      touchHint: 'Zeile antippen \u00b7 Wischen links/rechts: Tabs \u00b7 Nach unten wischen oder daneben tippen: schlie\u00dfen', close: 'Schlie\u00dfen',
      idleLine: 'Bereit zum Streamen', idleHint: 'W\u00e4hle diesen Fernseher im Cast-Men\u00fc von Conspect.',
      connecting: 'Verbinden', slowHint: 'Das dauert l\u00e4nger als gew\u00f6hnlich. Pr\u00fcfe, ob der Fernseher den Conspect-Server erreicht.',
      e_foreign_t: 'Kein Conspect-Stream', e_foreign: 'Dieser Empf\u00e4nger spielt nur Conspect-Cast-Streams.', e_foreign_n: 'Starte den Cast erneut in der Conspect-App.',
      e_ended_t: 'Cast beendet', e_ended: 'Der Cast-Stream ist beendet oder der Link ist abgelaufen.', e_ended_n: 'Starte den Cast erneut in der Conspect-App.',
      e_network_t: 'Keine Verbindung', e_network: 'Der Fernseher erreicht den Conspect-Server nicht.', e_network_n: 'Pr\u00fcfe das Netzwerk des Fernsehers und ob der Server online ist. Die Wiedergabe versucht es selbst erneut.',
      e_decode_t: 'Video nicht abspielbar', e_decode: 'Dieser Fernseher kann den Stream nicht dekodieren', e_decode_n: 'Streame einen anderen Feed oder senke die Ausgabequalit\u00e4t in Conspect.',
      e_generic_t: 'Wiedergabe gestoppt', e_generic: 'Wiedergabe fehlgeschlagen', e_generic_n: 'Starte den Cast erneut. Bleibt der Fehler, gib den Code unten an deine Administration weiter.'
    },
    fr: {
      title: 'Param\u00e8tres de lecture', audio: 'Audio', subtitles: 'Sous-titres', quality: 'Transport', stats: 'Stats', off: 'D\u00e9sactiv\u00e9s', selected: 'Actuel',
      none: 'Une seule piste audio', loadingTracks: 'Chargement des pistes en cours', noText: 'Aucun sous-titre dans ce flux', track: 'Piste {0}',
      playing: 'Lecture', buffering: 'Mise en m\u00e9moire tampon', loading: 'Connexion', paused: 'En pause', reconnecting: 'Reconnexion',
      behind: '{0} s de retard sur le direct', latencyUnknown: 'latence inconnue', rung: 'via {0}', live: 'DIRECT',
      mono: 'Mono', stereo: 'St\u00e9r\u00e9o', surround: '{0} canaux',
      hint: 'Haut/Bas : choisir \u00b7 OK : valider \u00b7 Gauche/Droite : onglets \u00b7 Retour : fermer',
      hintStats: 'Info : retour aux r\u00e9glages \u00b7 Gauche/Droite : onglet \u00b7 Haut/Bas : d\u00e9filer \u00b7 Retour : fermer',
      changed: '{0} : {1}',
      auto: 'Auto', autoNote: 'Choisit le transport le plus rapide qui fonctionne', q_hls: 'HLS', q_hlsNote: 'Le plus compatible, environ 7 s de retard',
      q_moq: 'MoQ', q_moqNote: 'Faible latence, environ 1 s', q_webrtc: 'WebRTC', q_webrtcNote: 'Latence minimale, une piste audio', q_srt: 'SRT',
      notSupported: 'Pas sur ce t\u00e9l\u00e9viseur', qualityNow: 'Lecture via {0}', lockedTo: 'Fix\u00e9 sur {0}', notOffered: 'Le serveur ne propose pas {0} pour le moment',
      styleSize: 'Taille', styleBg: 'Fond', styleEdge: 'Contour',
      v_small: 'Petite', v_medium: 'Moyenne', v_large: 'Grande', v_xlarge: 'Tr\u00e8s grande',
      v_bgnone: 'Aucun', v_bgtrans: 'Translucide', v_bgsolid: 'Opaque', v_edgenone: 'Aucun', v_edgeoutline: 'Contour', v_edgeshadow: 'Ombre',
      sec_conn: 'Connexion', sec_latency: 'Latence', sec_buffer: 'Tampon', sec_video: 'Vid\u00e9o', sec_audio: 'Audio', sec_subs: 'Sous-titres', sec_sys: 'Syst\u00e8me', sec_steps: 'R\u00e9trogradations',
      noSteps: 'aucune', na: 'n/d',
      touchHint: 'Touchez une ligne \u00b7 Balayez gauche/droite : onglets \u00b7 Balayez vers le bas ou touchez ailleurs : fermer', close: 'Fermer',
      idleLine: 'Pr\u00eat \u00e0 diffuser', idleHint: 'Choisissez ce t\u00e9l\u00e9viseur dans le menu Cast de Conspect.',
      connecting: 'Connexion', slowHint: 'Cela prend plus de temps que d\u2019habitude. V\u00e9rifiez que le t\u00e9l\u00e9viseur joint le serveur Conspect.',
      e_foreign_t: 'Pas un flux Conspect', e_foreign: 'Ce r\u00e9cepteur ne lit que les flux Cast de Conspect.', e_foreign_n: 'Relancez la diffusion depuis l\u2019application Conspect.',
      e_ended_t: 'Diffusion termin\u00e9e', e_ended: 'Le flux est termin\u00e9 ou son lien a expir\u00e9.', e_ended_n: 'Relancez la diffusion depuis l\u2019application Conspect.',
      e_network_t: 'Pas de connexion', e_network: 'Le t\u00e9l\u00e9viseur ne joint pas le serveur Conspect.', e_network_n: 'V\u00e9rifiez le r\u00e9seau du t\u00e9l\u00e9viseur et que le serveur est en ligne. La lecture r\u00e9essaie seule.',
      e_decode_t: 'Vid\u00e9o illisible', e_decode: 'Ce t\u00e9l\u00e9viseur ne peut pas d\u00e9coder le flux', e_decode_n: 'Diffusez un autre flux ou r\u00e9duisez la qualit\u00e9 de sortie dans Conspect.',
      e_generic_t: 'Lecture arr\u00eat\u00e9e', e_generic: 'La lecture a \u00e9chou\u00e9', e_generic_n: 'Relancez la diffusion. Si cela persiste, donnez le code ci-dessous \u00e0 votre administrateur.'
    },
    es: {
      title: 'Ajustes de reproducci\u00f3n', audio: 'Audio', subtitles: 'Subt\u00edtulos', quality: 'Transporte', stats: 'Estad.', off: 'Desactivados', selected: 'Actual',
      none: 'Solo una pista de audio', loadingTracks: 'Las pistas a\u00fan se est\u00e1n cargando', noText: 'Sin subt\u00edtulos en esta emisi\u00f3n', track: 'Pista {0}',
      playing: 'Reproduciendo', buffering: 'Almacenando en b\u00fafer', loading: 'Conectando', paused: 'En pausa', reconnecting: 'Reconectando',
      behind: '{0} s por detr\u00e1s del directo', latencyUnknown: 'latencia desconocida', rung: 'v\u00eda {0}', live: 'DIRECTO',
      mono: 'Mono', stereo: 'Est\u00e9reo', surround: '{0} canales',
      hint: 'Arriba/Abajo: elegir \u00b7 OK: aplicar \u00b7 Izquierda/Derecha: pesta\u00f1as \u00b7 Atr\u00e1s: cerrar',
      hintStats: 'Info: volver a los ajustes \u00b7 Izquierda/Derecha: pesta\u00f1a \u00b7 Arriba/Abajo: desplazar \u00b7 Atr\u00e1s: cerrar',
      changed: '{0}: {1}',
      auto: 'Autom\u00e1tico', autoNote: 'Elige el transporte m\u00e1s r\u00e1pido que funcione', q_hls: 'HLS', q_hlsNote: 'El m\u00e1s compatible, unos 7 s de retraso',
      q_moq: 'MoQ', q_moqNote: 'Baja latencia, unos 1 s', q_webrtc: 'WebRTC', q_webrtcNote: 'Latencia m\u00ednima, una pista de audio', q_srt: 'SRT',
      notSupported: 'No en este televisor', qualityNow: 'Reproduciendo v\u00eda {0}', lockedTo: 'Fijado en {0}', notOffered: 'El servidor no ofrece {0} ahora',
      styleSize: 'Tama\u00f1o', styleBg: 'Fondo', styleEdge: 'Borde',
      v_small: 'Peque\u00f1o', v_medium: 'Mediano', v_large: 'Grande', v_xlarge: 'Muy grande',
      v_bgnone: 'Ninguno', v_bgtrans: 'Transl\u00facido', v_bgsolid: 'S\u00f3lido', v_edgenone: 'Ninguno', v_edgeoutline: 'Contorno', v_edgeshadow: 'Sombra',
      sec_conn: 'Conexi\u00f3n', sec_latency: 'Latencia', sec_buffer: 'B\u00fafer', sec_video: 'V\u00eddeo', sec_audio: 'Audio', sec_subs: 'Subt\u00edtulos', sec_sys: 'Sistema', sec_steps: 'Degradaciones',
      noSteps: 'ninguna', na: 'n/d',
      touchHint: 'Toca una fila \u00b7 Desliza izquierda/derecha: pesta\u00f1as \u00b7 Desliza hacia abajo o toca fuera: cerrar', close: 'Cerrar',
      idleLine: 'Listo para emitir', idleHint: 'Elige este televisor en el men\u00fa Cast de Conspect.',
      connecting: 'Conectando', slowHint: 'Tarda m\u00e1s de lo normal. Comprueba que el televisor llega al servidor de Conspect.',
      e_foreign_t: 'No es una emisi\u00f3n de Conspect', e_foreign: 'Este receptor solo reproduce emisiones Cast de Conspect.', e_foreign_n: 'Vuelve a emitir desde la aplicaci\u00f3n de Conspect.',
      e_ended_t: 'Emisi\u00f3n terminada', e_ended: 'La emisi\u00f3n ha terminado o su enlace ha caducado.', e_ended_n: 'Vuelve a emitir desde la aplicaci\u00f3n de Conspect.',
      e_network_t: 'Sin conexi\u00f3n', e_network: 'El televisor no llega al servidor de Conspect.', e_network_n: 'Revisa la red del televisor y que el servidor est\u00e9 en l\u00ednea. La reproducci\u00f3n se reintenta sola.',
      e_decode_t: 'No se puede reproducir el v\u00eddeo', e_decode: 'Este televisor no puede decodificar la emisi\u00f3n', e_decode_n: 'Emite otra se\u00f1al o baja la calidad de salida en Conspect.',
      e_generic_t: 'Reproducci\u00f3n detenida', e_generic: 'La reproducci\u00f3n ha fallado', e_generic_n: 'Vuelve a emitir. Si sigue fallando, da el c\u00f3digo de abajo a tu administrador.'
    }
  };
  var REMOTE_HIDE_MS = 30000;                 // the sheet closes after this long without a key
  var REMOTE_HIDE_STATS_MS = 90000;           // longer on the stats tab: people read it
  var REMOTE_TICK_MS = 500;                   // stats and header refresh while the sheet is open: 2 per second
  var LONG_PRESS_MS = 600;
  var TAB_IDS = ['audio', 'text', 'quality', 'stats'];
  var SUB_SIZES = [0.75, 1, 1.5, 2];
  var SUB_BGS = ['#00000000', '#000000A0', '#000000FF'];
  var SUB_EDGES = ['NONE', 'OUTLINE', 'DROP_SHADOW'];
  var SUB_SIZE_KEYS = ['v_small', 'v_medium', 'v_large', 'v_xlarge'];
  var SUB_BG_KEYS = ['v_bgnone', 'v_bgtrans', 'v_bgsolid'];
  var SUB_EDGE_KEYS = ['v_edgenone', 'v_edgeoutline', 'v_edgeshadow'];
  var RECEIVER_BUILD = 'ui2';                 // shown in stats and reports; bump with a receiver UI change
  var STATS_STEPS_MAX = 8;

  // <remote-pure>
  /** The catalog for a language tag such as "de-AT"; English when there is none. */
  function pickStrings(tag) {
    var base = String(tag || '').toLowerCase().split(/[-_]/)[0];
    return Object.prototype.hasOwnProperty.call(STRINGS, base) ? STRINGS[base] : STRINGS.en;
  }

  /** Fill {0}, {1} ... in a catalog string. */
  function fmt(text, args) {
    return String(text).replace(/\{(\d+)\}/g, function (m, i) { return args && args[+i] !== undefined ? String(args[+i]) : ''; });
  }

  /** Languages written right to left (a catalog for one only needs dir="rtl" on the page). */
  function isRtl(tag) { return /^(ar|he|fa|ur)(-|_|$)/i.test(String(tag || '')); }

  /**
   * What a key press means: 'open', 'close', 'up', 'down', 'left', 'right', 'select', 'stats' or null.
   * Handles DOM `key` names and the keyCodes of Android TV / Google TV remotes (DPAD 19-23, Back 4, Menu 82/93,
   * Info 457, Captions 460), webOS Back 461 and Tizen Back 10009. While the sheet is closed every D-pad, OK, Menu,
   * Settings key opens it ('open'; Captions 'open-text', Info 'open-stats'); Back while closed is left to the platform; while open, Info toggles the stats tab ('stats'), and
   * Back, Menu and the others close it.
   */
  function classifyKey(e, isOpen) {
    var k = e && typeof e.key === 'string' ? e.key : '';
    var c = e && typeof e.keyCode === 'number' ? e.keyCode : 0;
    if (k && k !== 'Unidentified') { c = 0; }     // a named key never also matches a legacy keyCode (82 is "r")
    var dir = null;
    if (k === 'ArrowUp' || c === 38 || c === 19) { dir = 'up'; }
    else if (k === 'ArrowDown' || c === 40 || c === 20) { dir = 'down'; }
    else if (k === 'ArrowLeft' || c === 37 || c === 21) { dir = 'left'; }
    else if (k === 'ArrowRight' || c === 39 || c === 22) { dir = 'right'; }
    var ok = k === 'Enter' || k === 'Select' || k === ' ' || k === 'Spacebar' || c === 13 || c === 23 || c === 32;
    var info = k === 'Info' || c === 457;
    var menu = k === 'ContextMenu' || k === 'Menu' || k === 'Settings' || k === 'ClosedCaptionToggle' ||
      k === 'Subtitle' || k === 'MediaTrackSelect' || c === 93 || c === 82 || c === 460;
    var back = k === 'Escape' || k === 'GoBack' || k === 'BrowserBack' || c === 27 || c === 4 || c === 461 || c === 10009;
    if (isOpen) {
      if (dir) { return dir; }
      if (ok) { return 'select'; }
      if (info) { return 'stats'; }
      if (c === 460 || k === 'ClosedCaptionToggle' || k === 'Subtitle') { return 'text'; }   // the captions key jumps to Subtitles
      if (k === 'Tab') { return 'tab'; }
      if (back || menu) { return 'close'; }
      return null;
    }
    if (c === 460 || k === 'ClosedCaptionToggle' || k === 'Subtitle') { return 'open-text'; }   // the captions key lands on Subtitles
    if (info) { return 'open-stats'; }                                                          // Info lands on the stats
    if (dir || menu || ok) { return 'open'; }   // the first press of any navigation key opens the sheet; the second acts
    return null;                                // Back while the sheet is closed is the platform's: it leaves the app as on any TV
  }

  /** "de" -> "Deutsch" in the language itself when the TV's engine has Intl.DisplayNames; else the code. */
  function langName(code) {
    try {
      if (typeof Intl !== 'undefined' && Intl.DisplayNames) {
        var n = new Intl.DisplayNames([code], { type: 'language' }).of(code);
        if (n && n !== code) { return n.charAt(0).toUpperCase() + n.slice(1); }
      }
    } catch (e) { /* unknown code or old engine */ }
    return code;
  }

  /** A readable label for a track: its name, else its language, else "Track N" (names come from the stream). */
  function trackLabel(track, index, S) {
    var name = cleanText(track && track.name);
    var lang = cleanText(track && track.language);
    if (name && lang && name.toLowerCase().indexOf(lang.toLowerCase()) < 0 && name.toLowerCase().indexOf(langName(lang).toLowerCase()) < 0) { return { label: name, sub: langName(lang) }; }
    if (name) { return { label: name, sub: '' }; }
    if (lang) { return { label: langName(lang), sub: '' }; }
    return { label: fmt(S.track, [index + 1]), sub: '' };
  }

  /** "Stereo" / "Mono" / "6 channels" for a channel count (the layout name of 5.1 and 7.1 is the count itself). */
  function channelLabel(n, S) {
    if (typeof n !== 'number' || !isFinite(n) || n < 1) { return ''; }
    if (n === 1) { return S.mono; }
    if (n === 2) { return S.stereo; }
    if (n === 6) { return '5.1'; }
    if (n === 8) { return '7.1'; }
    return fmt(S.surround, [n]);
  }

  /**
   * The two lists of the sheet from loadedTracks() output (or null): {audio: [row], text: [row]}; a row is
   * {id, label, sub, selected}. The subtitle list always starts with Off (id null). chOf(track) -> channel count|null
   * adds the channel layout to an audio row's sub line.
   */
  function buildRows(t, S, chOf) {
    var audio = [];
    var text = [{ id: null, label: S.off, sub: '', selected: true }];
    if (!t) { return { audio: audio, text: text }; }
    var i;
    for (i = 0; i < t.audio.length && i < MAX_TRACKS; i++) {
      var a = trackLabel(t.audio[i], i, S);
      var ch = chOf ? channelLabel(chOf(t.audio[i]), S) : '';
      audio.push({ id: t.audio[i].trackId, label: a.label, sub: a.sub && ch ? a.sub + ' \u00b7 ' + ch : (a.sub || ch), selected: t.audio[i].trackId === t.audioActive });
    }
    for (i = 0; i < t.text.length && i < MAX_TRACKS; i++) {
      var x = trackLabel(t.text[i], i, S);
      var on = t.textActive.indexOf(t.text[i].trackId) >= 0;
      text.push({ id: t.text[i].trackId, label: x.label, sub: x.sub, selected: on });
      if (on) { text[0].selected = false; }
    }
    return { audio: audio, text: text };
  }

  /**
   * Move the highlight. pos = {tab, row}: row -1 is the tab strip; lens = focusable rows per tab; landing = the row to
   * land on per tab when the tab changes (the selected one). Up/Down stay in the tab and stop at the ends (nothing
   * wraps, so a held key cannot lose its place); Left/Right change the tab; 'top'/'bottom'/'firsttab'/'lasttab'
   * are the long-press jumps. A tab with no rows keeps the focus on the strip.
   */
  function moveFocus(pos, dir, lens, landing) {
    var tab = pos.tab;
    var row = pos.row;
    var n = lens.length;
    function cnt(t) { return lens[t] > 0 ? lens[t] : 0; }
    if (dir === 'up') { row = row <= -1 ? -1 : row - 1; }
    else if (dir === 'down') { if (row < cnt(tab) - 1) { row += 1; } }
    else if (dir === 'top') { row = cnt(tab) ? 0 : -1; }
    else if (dir === 'bottom') { row = cnt(tab) ? cnt(tab) - 1 : -1; }
    else if (dir === 'left' || dir === 'right' || dir === 'firsttab' || dir === 'lasttab') {
      var next = dir === 'left' ? tab - 1 : (dir === 'right' ? tab + 1 : (dir === 'firsttab' ? 0 : n - 1));
      next = Math.max(0, Math.min(n - 1, next));
      if (next !== tab) {
        var onStrip = row === -1;
        tab = next;
        var want = landing && typeof landing[tab] === 'number' && landing[tab] >= 0 ? landing[tab] : 0;
        row = onStrip || !cnt(tab) ? -1 : Math.min(want, cnt(tab) - 1);
      }
    }
    if (row >= cnt(tab)) { row = cnt(tab) - 1; }
    if (row < -1) { row = -1; }
    return { tab: tab, row: row };
  }

  /** Where the sheet opens: the selected audio row, else (no audio rows) the selected subtitle row. */
  function initialFocus(rows) {
    var i;
    for (i = 0; i < rows.audio.length; i++) { if (rows.audio[i].selected) { return { tab: 0, row: i }; } }
    if (rows.audio.length) { return { tab: 0, row: 0 }; }
    for (i = 0; i < rows.text.length; i++) { if (rows.text[i].selected) { return { tab: 1, row: i }; } }
    return { tab: 1, row: 0 };
  }

  /** One-line stream status: "Playing \u00b7 6.8 s behind live \u00b7 1280x720 via HLS". */
  function statusLine(st, S) {
    var parts = [];
    var stateName = st.state === 'buffering' ? S.buffering : (st.state === 'loading' ? S.loading : S.playing);
    parts.push(stateName);
    parts.push(typeof st.latency === 'number' ? fmt(S.behind, [st.latency.toFixed(1)]) : S.latencyUnknown);
    if (st.width && st.height) {
      parts.push(st.width + '\u00d7' + st.height + (st.rung ? ' ' + fmt(S.rung, [String(st.rung).toUpperCase()]) : ''));
    } else if (st.rung) { parts.push(fmt(S.rung, [String(st.rung).toUpperCase()])); }
    return parts.join(' \u00b7 ');
  }

  function isNum(v) { return typeof v === 'number' && isFinite(v); }
  function f1(v) { return isNum(v) ? (Math.round(v * 10) / 10).toFixed(1) : null; }
  function kbps(v) { return isNum(v) ? (v >= 1e6 ? (v / 1e6).toFixed(2) + ' Mb/s' : Math.round(v / 1000) + ' kb/s') : null; }

  /**
   * The rows of the stats tab from a nerd object (see collectNerd) and extras {sid, caf, shaka, keys}: [{sec, k, v,
   * cls}] with cls '' | 'ok' | 'warn' | 'bad'. Missing figures read "n/a"; nothing here throws on a partial object.
   */
  function statsRows(n, S, x) {
    n = n || {}; x = x || {};
    var rows = [];
    function add(sec, k, v, cls) { rows.push({ sec: sec, k: k, v: v === null || v === undefined || v === '' ? S.na : String(v), cls: cls || '' }); }
    var lat = n.latency_ms; var buf = n.buffer_s; var br = n.bitrate_bps; var res = n.res; var fr = n.frames;
    var cn = S.sec_conn;
    add(cn, 'rung', n.rung ? String(n.rung).toUpperCase() + ' (' + (n.rung_mode || 'auto') + ')' : null);
    add(cn, 'state', n.conn, n.conn === 'playing' ? 'ok' : (n.conn === 'error' ? 'bad' : 'warn'));
    add(cn, 'RTT', isNum(n.rtt_ms) ? Math.round(n.rtt_ms) + ' ms' : null, isNum(n.rtt_ms) && n.rtt_ms > 400 ? 'warn' : '');
    add(cn, 'stream', x.sid);
    add(cn, 'build', n.env && n.env.build);
    var la = S.sec_latency;
    add(la, 'live', isNum(n.live_s) ? f1(n.live_s) + ' s' : null);
    add(la, 'target', isNum(n.lat_glass_s) ? f1(n.lat_glass_s) + ' s' : null);
    add(la, 'live margin', isNum(n.margin_s) ? '+' + f1(n.margin_s) + ' s' : null, isNum(n.margin_s) && n.margin_s > 0 ? 'warn' : '');
    add(la, 'glass med/p95', lat && isNum(lat.median) ? lat.median + ' / ' + lat.p95 + ' ms' : null,
      lat && isNum(n.lat_glass_s) && lat.median > n.lat_glass_s * 3000 ? 'warn' : '');
    var bf = S.sec_buffer;
    add(bf, 'video', buf && isNum(buf.video) ? f1(buf.video) + ' s' : null, buf && isNum(buf.video) && buf.video < 0.5 ? 'bad' : '');
    add(bf, 'audio', buf && isNum(buf.audio) ? f1(buf.audio) + ' s' : null, buf && isNum(buf.audio) && buf.audio < 0.5 ? 'bad' : '');
    add(bf, 'A/V skew', isNum(n.avsync_ms) ? (n.avsync_ms > 0 ? '+' : '') + Math.round(n.avsync_ms) + ' ms' : null);
    add(bf, 'seg fetch', isNum(n.seg_ms) ? Math.round(n.seg_ms) + ' ms (avg ' + Math.round(n.seg_avg_ms) + ')' : null);
    var vd = S.sec_video;
    add(vd, 'size', res && res.w ? res.w + '\u00d7' + res.h + (isNum(res.fps) ? ' @' + Math.round(res.fps) + ' fps' : '') : null);
    add(vd, 'codec', n.codec && n.codec.video);
    add(vd, 'bitrate', br ? [kbps(br.video), kbps(br.audio)].filter(function (s) { return !!s; }).join(' + ') : null);
    add(vd, 'network', br && kbps(br.net));
    add(vd, 'dropped', fr && isNum(fr.dropped) ? fr.dropped + ' / ' + fr.decoded : null, fr && fr.decoded > 0 && fr.dropped / fr.decoded > 0.02 ? 'warn' : '');
    add(vd, 'stalls', fr && isNum(fr.stalls) ? fr.stalls : null, fr && fr.stalls > 0 ? 'warn' : '');
    var ad = S.sec_audio;
    add(ad, 'codec', n.codec && n.codec.audio);
    add(ad, 'channels', n.audio && isNum(n.audio.ch) ? n.audio.ch : null);
    add(ad, 'sample rate', n.audio && isNum(n.audio.hz) ? n.audio.hz + ' Hz' : null);
    var sb = S.sec_subs;
    add(sb, 'format', n.sub && n.sub.fmt);
    add(sb, 'cues', n.sub && isNum(n.sub.cues) ? n.sub.cues : null);
    var sy = S.sec_sys;
    add(sy, 'CAF', x.caf);
    add(sy, 'Shaka', x.shaka);
    add(sy, 'Chrome', n.env && n.env.chrome);
    add(sy, 'keys', x.keys);
    var st = S.sec_steps;
    var steps = n.steps || [];
    if (!steps.length) { add(st, S.noSteps, ''); }
    for (var i = Math.max(0, steps.length - 4); i < steps.length; i++) {
      add(st, steps[i].from + '\u2192' + steps[i].to, steps[i].reason + ' ' + Math.max(0, Math.round((x.now - steps[i].at_ms) / 1000)) + 's', 'warn');
    }
    return rows;
  }

  /** The error screen's copy for an error kind: {title, cause, next}; `codec` and `code` complete decode/generic. */
  function errorCopy(kind, S, codec, code) {
    var k = Object.prototype.hasOwnProperty.call({ foreign: 1, ended: 1, network: 1, decode: 1, generic: 1 }, kind) ? kind : 'generic';
    var cause = S['e_' + k];
    if (k === 'decode') { cause += ' (' + (codec || 'H.264') + ').'; }
    else if (k === 'generic') { cause += ' (' + (code || 'unknown') + ').'; }
    return { title: S['e_' + k + '_t'], cause: cause, next: S['e_' + k + '_n'] };
  }
  // </remote-pure>

  var remoteEl = document.getElementById('remote');
  var remoteSheet = remoteEl ? remoteEl.querySelector('.remote-sheet') : null;
  var remoteOpen = false;
  var remotePos = { tab: 0, row: 0 };
  var remoteTabBefore = { tab: 0, row: 0 };                    // the tab Info returns to from the stats tab
  var remoteRows = { audio: [], text: [], quality: [] };
  var remoteHideTimer = null;
  var remoteTick = null;
  var remoteStrings = pickStrings(remoteLangTag());
  var remoteLang = pickStrings(remoteLangTag()) === STRINGS.en ? 'en' : String(remoteLangTag()).toLowerCase().split(/[-_]/)[0];
  var remoteButtons = [[], [], [], []];
  var remoteTabEls = [];
  var remoteReturnFocus = null;
  var remoteSig = '';
  var remoteStatsSig = '';
  var remoteStatsCells = [];
  var subStyle = { size: 1, bg: 1, edge: 1 };      // indexes into SUB_SIZES, SUB_BGS, SUB_EDGES; default medium, translucent, outline
  var remoteNote = '';                        // an in-sheet message (a refused transport choice), cleared on the next key
  try {
    var savedStyle = JSON.parse(window.localStorage.getItem('conspect.subStyle') || 'null');
    if (savedStyle && savedStyle.size >= 0 && savedStyle.size < SUB_SIZES.length && savedStyle.bg >= 0 && savedStyle.bg < SUB_BGS.length &&
        savedStyle.edge >= 0 && savedStyle.edge < SUB_EDGES.length) { subStyle = { size: savedStyle.size | 0, bg: savedStyle.bg | 0, edge: savedStyle.edge | 0 }; }
  } catch (eStyle) { /* no storage or bad value: defaults */ }
  try {
    document.documentElement.setAttribute('lang', remoteLang);
    if (isRtl(remoteLang)) { document.documentElement.setAttribute('dir', 'rtl'); }    // from the catalog actually used: an English fallback stays left to right
  } catch (eLang) { /* none */ }
  var remoteLive = document.getElementById('remote-live');
  var touchDevice = false;                    // the device reports touch_input_supported (smart displays)
  try {
    var caps0 = context.getDeviceCapabilities ? context.getDeviceCapabilities() : null;
    touchDevice = !!(caps0 && caps0.touch_input_supported);
  } catch (eCaps) { touchDevice = false; }
  if (touchDevice) { try { document.documentElement.className += ' is-touch'; } catch (eT) { /* none */ } }

  function remoteLangTag() {
    var n = typeof navigator !== 'undefined' ? navigator : {};
    return (n.languages && n.languages[0]) || n.language || 'en';
  }

  function remoteMake(tag, cls, text) {
    var el = document.createElement(tag);
    if (cls) { el.className = cls; }
    if (text !== undefined) { el.textContent = text; }
    return el;
  }

  // ---- the stats collector: cheap (a few property reads), run at most twice a second, only while someone looks ----
  var nerdCache = null;
  var nerdAt = 0;
  var statsWantedUntil = 0;                   // a sender asked for stats until then ({cmd:'stats'})
  var lastRttMs = null;                       // round trip of the last report POST
  var segSamples = [];                        // last segment fetch times (ms), at most 10
  var hookedShaka = null;

  function nerdWanted() { return remoteOpen || now() < statsWantedUntil; }

  function hookSegments(sp) {
    if (!sp || sp === hookedShaka) { return; }
    hookedShaka = sp;
    try {
      var ne = sp.getNetworkingEngine();
      ne.registerResponseFilter(function (type, response) {
        // RequestType.SEGMENT = 1; the filter runs for every response: one comparison and a bounded array.
        if (type === 1 && response && typeof response.timeMs === 'number') {
          segSamples.push(Math.round(response.timeMs));
          if (segSamples.length > 10) { segSamples.shift(); }
        }
      });
    } catch (e) { /* no networking engine */ }
  }

  function shakaPlayer() {
    try { return playerManager.getShakaPlayer ? playerManager.getShakaPlayer() : null; } catch (e) { return null; }
  }

  function chromeVersion() {
    var m = /Chrome\/([0-9.]+)/.exec(String(navigator.userAgent));
    return m ? m[1].split('.').slice(0, 3).join('.') : null;
  }

  function activeVariant(sp) {
    try {
      var list = sp.getVariantTracks();
      for (var i = 0; i < list.length; i++) { if (list[i].active) { return list[i]; } }
    } catch (e) { /* no tracks yet */ }
    return null;
  }

  function bufferedAhead(info, kind, t) {
    try {
      var ranges = info && info[kind];
      for (var i = 0; ranges && i < ranges.length; i++) {
        if (t >= ranges[i].start - 0.25 && t <= ranges[i].end) { return ranges[i].end - t; }
      }
    } catch (e) { /* none */ }
    return null;
  }

  /** The `nerd` part of a report (schema v1, all fields optional, <= ~700 bytes); null without a load. */
  function collectNerd(force) {
    if (!current) { return null; }
    var t0 = now();
    if (!force && nerdCache && t0 - nerdAt < 600) { return nerdCache; }   // remoteRenderStats never forces: the 500 ms tick reads the cache window edge
    var st = {};
    try { st = playerManager.getStats() || {}; } catch (e) { st = {}; }
    var video = mediaElement();
    var sp = shakaPlayer();
    hookSegments(sp);
    var tr = ladder('transport') || {};
    var run = null;
    try { run = window.ConspectProbe && window.ConspectProbe.ctx ? window.ConspectProbe.ctx() : null; } catch (e1) { run = null; }
    var win = run && run.latency && run.latency.last ? run.latency.last : null;
    var rung = rungs('rung') || tr.rung || 'hls';
    var lat = latency(st);
    var q = null;
    try { q = video && video.getVideoPlaybackQuality ? video.getVideoPlaybackQuality() : null; } catch (e2) { q = null; }
    var variant = sp ? activeVariant(sp) : null;
    var bi = null;
    try { bi = sp && sp.getBufferedInfo ? sp.getBufferedInfo() : null; } catch (e3) { bi = null; }
    var ct = video ? video.currentTime : 0;
    var bv = bi ? bufferedAhead(bi, 'video', ct) : (video ? bufferAhead(video) : null);
    var ba = bi ? bufferedAhead(bi, 'audio', ct) : null;
    var tracks = loadedTracks();
    var cues = 0;
    var textFmt = null;
    try {
      for (var ti = 0; video && ti < video.textTracks.length; ti++) {
        if (video.textTracks[ti].mode === 'showing') { cues += video.textTracks[ti].cues ? video.textTracks[ti].cues.length : 0; textFmt = 'WebVTT'; }
      }
    } catch (e4) { /* none */ }
    var segAvg = null;
    var segLast = segSamples.length ? segSamples[segSamples.length - 1] : null;
    if (segSamples.length) {
      var sum = 0;
      for (var si = 0; si < segSamples.length; si++) { sum += segSamples[si]; }
      segAvg = Math.round(sum / segSamples.length);
    }
    var w = num(st.width || (video && video.videoWidth));
    var h = num(st.height || (video && video.videoHeight));
    var caps = run && run.caps ? run.caps : null;
    var nerd = {
      v: 1, at_ms: t0, rung: rung, rung_mode: rungs('mode') || 'auto', conn: state,
      rtt_ms: lastRttMs,
      live_s: num(lat, 1),
      lat_glass_s: rung === 'hls' ? presentationDelay : 1,
      margin_s: rung === 'hls' && fast ? marginS : null,
      latency_ms: win && typeof win.median === 'number' ? { median: win.median, p95: win.p95 } : (typeof tr.latency_ms === 'number' ? { median: tr.latency_ms, p95: tr.latency_ms } : null),
      buffer_s: { video: num(bv, 1), audio: num(ba, 1) },
      bitrate_bps: { video: variant ? num(variant.videoBandwidth || variant.bandwidth) : num(st.streamBandwidth), audio: variant ? num(variant.audioBandwidth) : null, net: num(st.estimatedBandwidth) },
      res: w ? { w: w, h: h, fps: variant && variant.frameRate ? num(variant.frameRate, 1) : null } : null,
      frames: { decoded: num(q ? q.totalVideoFrames : st.decodedFrames), dropped: num(q ? q.droppedVideoFrames : st.droppedFrames), stalls: stalls },
      avsync_ms: null,
      codec: { video: variant ? String(variant.videoCodec || '').slice(0, 24) : (current.codec || null), audio: variant ? String(variant.audioCodec || '').slice(0, 24) : null },
      audio: variant ? { ch: variant.channelsCount || null, hz: variant.audioSamplingRate || null } : null,
      sub: { fmt: textFmt, cues: textFmt ? cues : null },
      seg_ms: segLast, seg_avg_ms: segAvg,
      steps: rungs('steps') || [],
      env: { chrome: chromeVersion(), wt: caps ? !!caps.wt : (typeof window.WebTransport === 'function'), mse: caps ? !!caps.mse : null, rtc: caps ? !!caps.rtc : (typeof window.RTCPeerConnection === 'function'), build: RECEIVER_BUILD }
    };
    if (tracks && tracks.audio.length) { nerd.audio_tracks = tracks.audio.length; }
    nerdCache = nerd; nerdAt = t0;
    return nerd;
  }

  function remoteStatusText(stats) {
    var tr = ladder('transport');
    stats = stats || {};
    return statusLine({ state: state, latency: stats.latency_s, width: stats.width, height: stats.height, rung: rungs('rung') || (tr && tr.rung) }, remoteStrings);
  }

  function setBadges(stats) {
    var S = remoteStrings;
    var live = document.getElementById('remote-badge');
    var rung = document.getElementById('remote-rung');
    stats = stats || {};
    var text = S.live + (typeof stats.latency_s === 'number' ? ' \u00b7 ' + stats.latency_s.toFixed(1) + ' s' : '');
    if (live.textContent !== text) { live.textContent = text; }
    live.className = 'remote-badge remote-badge-live' + (state === 'playing' ? '' : ' is-warn');
    var r = rungs('rung') || 'hls';
    var rt = String(r).toUpperCase() + (rungs('mode') === 'locked' ? ' \u00b7 \u25a0' : '');
    if (rung.textContent !== rt) { rung.textContent = rt; }
  }

  function qualityRows() {
    var S = remoteStrings;
    var run = null;
    try { run = window.ConspectProbe && window.ConspectProbe.ctx ? window.ConspectProbe.ctx() : null; } catch (e) { run = null; }
    var caps = run && run.caps ? run.caps : {};
    var lockedTo = rungs('locked');
    var cur = lockedTo || 'auto';
    function row(id, label, note, ok) { return { id: id, label: label, sub: ok === false ? S.notSupported : note, selected: cur === id, disabled: ok === false }; }
    return [
      row('auto', S.auto, S.autoNote, true),
      row('hls', S.q_hls, S.q_hlsNote, true),
      row('moq', S.q_moq, S.q_moqNote, !!(caps.wt && caps.mse)),
      row('webrtc', S.q_webrtc, S.q_webrtcNote, !!caps.rtc)
    ];
  }

  function subtitleStyleRows() {
    var S = remoteStrings;
    return [
      { style: 'size', label: S.styleSize, value: S[SUB_SIZE_KEYS[subStyle.size]], index: subStyle.size, count: SUB_SIZES.length },
      { style: 'bg', label: S.styleBg, value: S[SUB_BG_KEYS[subStyle.bg]], index: subStyle.bg, count: SUB_BGS.length },
      { style: 'edge', label: S.styleEdge, value: S[SUB_EDGE_KEYS[subStyle.edge]], index: subStyle.edge, count: SUB_EDGES.length }
    ];
  }

  function applySubStyle() {
    try {
      var s = new cast.framework.messages.TextTrackStyle();
      s.fontScale = SUB_SIZES[subStyle.size];
      s.backgroundColor = SUB_BGS[subStyle.bg];
      s.foregroundColor = '#FFFFFFFF';
      s.edgeType = SUB_EDGES[subStyle.edge];
      s.edgeColor = '#000000FF';
      playerManager.getTextTracksManager().setTextTrackStyle(s);
    } catch (e) { info('subtitle style not applied:', e && e.message); }
  }

  var channelCache = {};                      // trackId -> channel count, per load: the variant list never changes under it
  var channelCacheLoad = -1;
  function channelsOf(track) {
    if (channelCacheLoad !== loadGeneration) { channelCache = {}; channelCacheLoad = loadGeneration; }
    var id = track && track.trackId;
    if (channelCache[id] !== undefined) { return channelCache[id]; }
    var v = activeVariantForTrack(track);
    var n = v ? v.channelsCount || null : null;
    if (n !== null) { channelCache[id] = n; }
    return n;
  }

  function activeVariantForTrack(track) {
    var sp = shakaPlayer();
    if (!sp || !track) { return null; }
    try {
      var list = sp.getVariantTracks();
      var name = cleanText(track.name);
      for (var i = 0; i < list.length; i++) {
        if ((name && list[i].label === name) || (!name && list[i].language === track.language)) { return list[i]; }
      }
    } catch (e) { /* none */ }
    return null;
  }

  function remoteLandings() {
    var land = [0, 0, 0, -1];
    var k;
    var lists = [remoteRows.audio, remoteRows.text, remoteRows.quality];
    for (k = 0; k < 3; k++) {
      for (var i = 0; i < lists[k].length; i++) { if (lists[k][i].selected) { land[k] = i; break; } }
    }
    return land;
  }

  /** Rows per tab for moveFocus: audio, text (Off + tracks + 3 style rows), quality, stats (none: the pane scrolls). */
  function remoteLens() {
    return [remoteRows.audio.length, remoteRows.text.length + 3, remoteRows.quality.length, 0];
  }

  function remoteBuild(list, boxId, emptyText, valueRows) {
    var box = document.getElementById(boxId);
    while (box.firstChild) { box.removeChild(box.firstChild); }
    var out = [];
    var group = remoteMake('div', 'remote-group');
    group.setAttribute('role', 'radiogroup');
    group.setAttribute('aria-labelledby', 'remote-tab-' + ['remote-audio', 'remote-text', 'remote-quality'].indexOf(boxId));
    box.appendChild(group);
    for (var r = 0; r < list.length; r++) {
      var b = remoteMake('div', 'remote-row' + (list[r].selected ? ' is-selected' : '') + (list[r].disabled ? ' is-disabled' : ''));
      b.setAttribute('role', 'radio');
      b.setAttribute('aria-checked', list[r].selected ? 'true' : 'false');
      if (list[r].disabled) { b.setAttribute('aria-disabled', 'true'); }
      b.setAttribute('tabindex', '-1');
      var mark = remoteMake('span', 'remote-mark');
      mark.setAttribute('aria-hidden', 'true');
      b.appendChild(mark);
      var label = remoteMake('span', 'remote-label', list[r].label);
      label.setAttribute('dir', 'auto');
      b.appendChild(label);
      if (list[r].sub) { b.appendChild(remoteMake('span', 'remote-sub', list[r].sub)); }
      if (list[r].selected) {
        var tag = remoteMake('span', 'remote-tag', remoteStrings.selected);
        tag.setAttribute('aria-hidden', 'true');
        b.appendChild(tag);
      }
      group.appendChild(b);
      out.push(b);
    }
    if (emptyText) { box.appendChild(remoteMake('div', 'remote-empty', emptyText)); }
    for (var v = 0; valueRows && v < valueRows.length; v++) {
      var vr = remoteMake('div', 'remote-vrow' + (v === 0 ? ' is-sep' : ''));
      vr.setAttribute('role', 'button');
      vr.setAttribute('aria-label', valueRows[v].label + ': ' + valueRows[v].value);
      vr.setAttribute('tabindex', '-1');
      vr.appendChild(remoteMake('span', 'remote-label', valueRows[v].label));
      var val = remoteMake('span', 'remote-val');
      val.appendChild(remoteMake('span', 'remote-val-text', valueRows[v].value));
      val.appendChild(remoteMake('span', 'remote-val-arrow', '\u203a'));       // OK cycles to the next value
      vr.appendChild(val);
      vr.setAttribute('data-style', valueRows[v].style);
      box.appendChild(vr);
      out.push(vr);
    }
    return out;
  }

  function remoteRenderTabs() {
    var S = remoteStrings;
    var names = [S.audio, S.subtitles, S.quality, S.stats];
    var panes = ['remote-audio', 'remote-text', 'remote-quality', 'remote-stats'];
    for (var pi = 0; pi < 4; pi++) {
      var pe = document.getElementById(panes[pi]);
      pe.setAttribute('aria-labelledby', 'remote-tab-' + pi);
      pe.setAttribute('role', 'tabpanel');
    }
    var box = document.getElementById('remote-tabs');
    while (box.firstChild) { box.removeChild(box.firstChild); }
    remoteTabEls = [];
    for (var i = 0; i < 4; i++) {
      var t = remoteMake('div', 'remote-tab', names[i]);
      t.setAttribute('role', 'tab');
      t.setAttribute('aria-controls', 'remote-' + ['audio', 'text', 'quality', 'stats'][i]);
      t.id = 'remote-tab-' + i;
      t.setAttribute('tabindex', '-1');
      box.appendChild(t);
      remoteTabEls.push(t);
    }
  }

  /** Rebuild the rows only when the track set, the selection or a style changed; the header and stats refresh on their own. */
  function remoteRender(force) {
    if (!remoteEl || !remoteSheet) { return; }
    var S = remoteStrings;
    var rows = buildRows(loadedTracks(), S, channelsOf);
    rows.quality = qualityRows();
    var styleRows = subtitleStyleRows();
    var sig = JSON.stringify([rows.audio.map(function (r) { return [r.id, r.label, r.selected, r.sub]; }), rows.text, rows.quality.map(function (r) { return [r.id, r.selected, r.disabled]; }), styleRows, tracksReady, rungs('mode'), rungs('rung')]);
    var statusEl = document.getElementById('remote-status');
    var hdr = buildStats() || {};          // once per tick: status line and badges share it
    var text = remoteStatusText(hdr);
    if (statusEl.textContent !== text) { statusEl.textContent = text; }
    setBadges(hdr);
    var title = current && current.title ? current.title : S.title;
    var titleEl = document.getElementById('remote-title');
    if (titleEl.textContent !== title) { titleEl.textContent = title; }
    if (remotePos.tab === 3) { remoteRenderStats(); }
    if (!force && sig === remoteSig) { return; }
    remoteSig = sig;
    remoteRows = rows;
    remotePos = moveFocus(remotePos, null, remoteLens(), remoteLandings());
    remoteEl.setAttribute('lang', remoteLang);
    document.getElementById('remote-hint').textContent = hintText();
    document.getElementById('remote-close').setAttribute('aria-label', S.close);
    if (!remoteTabEls.length || force) { remoteRenderTabs(); }
    remoteButtons[0] = remoteBuild(rows.audio, 'remote-audio', !tracksReady && rows.audio.length <= 1 ? S.loadingTracks : (rows.audio.length <= 1 ? S.none : ''), null);
    remoteButtons[1] = remoteBuild(rows.text, 'remote-text', !tracksReady && rows.text.length <= 1 ? S.loadingTracks : (rows.text.length <= 1 ? S.noText : ''), styleRows);
    remoteButtons[2] = remoteBuild(rows.quality, 'remote-quality', '', null);
    var q = document.getElementById('remote-quality');
    var note = remoteMake('div', 'remote-note', remoteNote || fmt(rungs('mode') === 'locked' ? S.lockedTo : S.qualityNow, [String(rungs('rung') || 'hls').toUpperCase()]));
    q.insertBefore(note, q.firstChild);
    remoteFocus();
  }

  /** The stats tab: sections of key/value rows, rebuilt only when the set of rows changes, else only the values. */
  function remoteRenderStats() {
    var S = remoteStrings;
    var box = document.getElementById('remote-stats');
    var tr = ladder('transport') || {};
    var keys = keyLog.length ? keyLog.slice(-3).map(function (k) { return (k.k || k.kc) + (k.a ? ':' + k.a : ''); }).join(' ') : null;
    var rows = statsRows(collectNerd(false), S, { sid: current && current.tag, caf: String(cast.framework.VERSION || ''), shaka: shakaVersion(), keys: keys, debug: !!(current && current.customData && current.customData.debug), now: now(), tr: tr });
    var sig = rows.map(function (r) { return r.sec + '|' + r.k; }).join('\n');
    var i;
    if (sig !== remoteStatsSig) {
      remoteStatsSig = sig;
      remoteStatsCells = [];
      while (box.firstChild) { box.removeChild(box.firstChild); }
      var sec = null;
      var lastSec = null;
      for (i = 0; i < rows.length; i++) {
        if (rows[i].sec !== lastSec) {
          lastSec = rows[i].sec;
          sec = remoteMake('div', 'remote-st-sec');
          sec.appendChild(remoteMake('div', 'remote-st-head', lastSec));
          box.appendChild(sec);
        }
        var line = remoteMake('div', 'remote-st-row');
        line.appendChild(remoteMake('span', 'remote-st-k', rows[i].k));
        var v = remoteMake('span', 'remote-st-v');
        line.appendChild(v);
        sec.appendChild(line);
        remoteStatsCells.push(v);
      }
    }
    for (i = 0; i < rows.length; i++) {
      var cell = remoteStatsCells[i];
      if (cell.textContent !== rows[i].v) { cell.textContent = rows[i].v; }
      var cls = 'remote-st-v' + (rows[i].cls ? ' is-' + rows[i].cls : '');
      if (cell.className !== cls) { cell.className = cls; }
    }
  }

  /** Spoken confirmation through the one live region. */
  function remoteSay(text) {
    if (remoteLive) { remoteLive.textContent = ''; setTimeout(function () { remoteLive.textContent = text; }, 60); }
  }

  /** The hint line: touch wording on a touch display, key wording otherwise (a touch display often has no remote). */
  function hintText() {
    var S = remoteStrings;
    return touchDevice ? S.touchHint : (remotePos.tab === 3 ? S.hintStats : S.hint);
  }

  function remoteFocus() {
    var tabNames = ['audio', 'text', 'quality', 'stats'];
    remoteSheet.setAttribute('data-tab', tabNames[remotePos.tab]);
    for (var t = 0; t < remoteTabEls.length; t++) {
      var activeTab = t === remotePos.tab;
      var onStrip = activeTab && remotePos.row === -1;
      remoteTabEls[t].className = 'remote-tab' + (activeTab ? ' is-active' : '') + (onStrip ? ' is-focus' : '');
      remoteTabEls[t].setAttribute('aria-selected', activeTab ? 'true' : 'false');
      remoteTabEls[t].setAttribute('tabindex', onStrip ? '0' : '-1');
    }
    for (var c = 0; c < remoteButtons.length; c++) {
      for (var r = 0; r < remoteButtons[c].length; r++) {
        var on = c === remotePos.tab && r === remotePos.row;
        remoteButtons[c][r].classList.toggle ? remoteButtons[c][r].classList.toggle('is-focus', on) : null;
        remoteButtons[c][r].setAttribute('tabindex', on ? '0' : '-1');
      }
    }
    document.getElementById('remote-hint').textContent = hintText();
    if (remotePos.tab === 3 && remotePos.row === 0) { return; }     // the stats pane itself holds the focus (see remoteMove)
    var cur = remotePos.row === -1 ? remoteTabEls[remotePos.tab] : (remoteButtons[remotePos.tab] && remoteButtons[remotePos.tab][remotePos.row]);
    if (cur) {
      try { cur.focus(); } catch (e) { /* not focusable */ }
      if (remotePos.row !== -1 && cur.scrollIntoView) { try { cur.scrollIntoView({ block: 'nearest' }); } catch (e2) { /* old engine */ } }
    }
  }

  function remoteArmHide() {
    remoteHideTimer = clear(remoteHideTimer);
    remoteHideTimer = setTimeout(remoteClose, remotePos.tab === 3 ? REMOTE_HIDE_STATS_MS : REMOTE_HIDE_MS);
  }

  function remoteShow() {
    if (!remoteEl || !current || (state !== 'playing' && state !== 'buffering' && state !== 'loading')) { return; }
    remoteOpen = true;
    remoteReturnFocus = document.activeElement;
    remoteRows = buildRows(loadedTracks(), remoteStrings, channelsOf);
    remoteRows.quality = qualityRows();
    remotePos = initialFocus(remoteRows);
    remoteEl.removeAttribute('hidden');
    remoteEl.setAttribute('data-open', 'true');
    remoteRender(true);
    remoteArmHide();
    remoteTick = remoteTick || setInterval(function () { if (remoteOpen) { remoteRender(); } }, REMOTE_TICK_MS);
  }

  function remoteClose() {
    remoteHideTimer = clear(remoteHideTimer);
    if (remoteTick !== null) { clearInterval(remoteTick); remoteTick = null; }
    if (!remoteOpen) { return; }
    remoteOpen = false;
    nerdCache = null;
    heldKeys = {};
    consumedKeys = {};
    if (remoteEl) { remoteEl.setAttribute('hidden', ''); remoteEl.setAttribute('data-open', 'false'); }
    try {
      if (remoteReturnFocus && remoteReturnFocus.focus && remoteReturnFocus !== document.body) { remoteReturnFocus.focus(); }
      else if (document.activeElement && document.activeElement.blur) { document.activeElement.blur(); }
    } catch (e) { /* none */ }
    remoteReturnFocus = null;
  }

  /** setState hook: the sheet only exists over a picture. */
  function remoteStateChanged() {
    if (remoteOpen && state !== 'playing' && state !== 'buffering' && state !== 'loading') { remoteClose(); }
  }

  /** The focused row's meaning, for OK and for Left/Right on a value row: {kind, index}. */
  function remoteRowAt() {
    if (remotePos.row < 0) { return null; }
    var tab = remotePos.tab;
    if (tab === 0) { return { kind: 'audio', row: remoteRows.audio[remotePos.row] }; }
    if (tab === 1) {
      if (remotePos.row < remoteRows.text.length) { return { kind: 'text', row: remoteRows.text[remotePos.row] }; }
      return { kind: 'style', style: ['size', 'bg', 'edge'][remotePos.row - remoteRows.text.length] };
    }
    if (tab === 2) { return { kind: 'quality', row: remoteRows.quality[remotePos.row] }; }
    return null;
  }

  function cycleStyle(style, delta) {
    var counts = { size: SUB_SIZES.length, bg: SUB_BGS.length, edge: SUB_EDGES.length };
    subStyle[style] = (subStyle[style] + delta + counts[style]) % counts[style];
    try { window.localStorage.setItem('conspect.subStyle', JSON.stringify(subStyle)); } catch (e) { /* no storage */ }
    applySubStyle();
    remoteSig = '';
    remoteRender();
    remoteSay(fmt(remoteStrings.changed, [remoteStrings[{ size: 'styleSize', bg: 'styleBg', edge: 'styleEdge' }[style]], subtitleStyleRows()[{ size: 0, bg: 1, edge: 2 }[style]].value]));
  }

  /** The selected row: apply it with CAF's own track managers (as an EDIT_TRACKS_INFO would), the ladder, or the style. */
  function remoteSelect() {
    var at = remoteRowAt();
    if (!at) { return; }
    if (at.kind === 'style') { cycleStyle(at.style, 1); return; }
    var row = at.row;
    if (!row) { return; }
    if (at.kind === 'quality') {
      if (row.disabled) { remoteSay(remoteStrings.notSupported); return; }
      var S = remoteStrings;
      applyRungChoice(row.id === 'auto' ? 'auto' : 'lock', row.id, function (ok) {
        if (!remoteOpen) { return; }
        remoteSay(ok ? fmt(S.changed, [S.quality, row.label]) : fmt(S.notOffered, [row.label]));
        remoteNote = ok ? '' : fmt(S.notOffered, [row.label]);
        remoteSig = ''; remoteRender();
      });
      return;
    }
    if (!tracksReady) { remoteSay(remoteStrings.loadingTracks); return; }
    try {
      if (at.kind === 'audio') {
        playerManager.getAudioTracksManager().setActiveById(row.id);
      } else {
        playerManager.getTextTracksManager().setActiveByIds(row.id === null ? [] : [row.id]);
      }
      info('remote: ' + at.kind + ' ->', row.label);
    } catch (e) { info('remote: track not applied:', e && e.message); return; }
    var list = at.kind === 'audio' ? remoteRows.audio : remoteRows.text;
    for (var i = 0; i < list.length; i++) { list[i].selected = i === remotePos.row; }
    remoteSay(fmt(remoteStrings.changed, [at.kind === 'audio' ? remoteStrings.audio : remoteStrings.subtitles, row.label]));
    remoteSig = '';
    remoteRender();
    scheduleCapture();            // remembers language + name, reports to the senders, then re-renders from CAF's truth
  }

  /** Manual transport choice (TV sheet or the web sender): mode 'auto' | 'lock'. cb(ok). */
  function applyRungChoice(mode, rung, cb) {
    var l = window.ConspectLadder;
    try {
      if (l && typeof l.setMode === 'function') { l.setMode(mode, rung, cb); return; }
    } catch (e) { info('rung choice failed:', e && e.message); }
    if (cb) { cb(false); }
  }

  // ---------------------------------------------------------------- key probe (P6)
  // CAF's own player bar is never shown and nothing else is drawn during playback: the sheet opens only on a key.
  var keyReportTimer = null;

  /** Remember what a key press looked like (key, code, keyCode, which), for the report's `keys`. */
  function logKey(e, action) {
    var entry = {
      k: String(e && e.key !== undefined ? e.key : '').slice(0, 24),
      c: String(e && e.code !== undefined ? e.code : '').slice(0, 24),
      kc: e && typeof e.keyCode === 'number' ? e.keyCode : null,
      w: e && typeof e.which === 'number' ? e.which : null,
      a: action || null,
      t: now()
    };
    keyLog.push(entry);
    if (keyLog.length > KEY_LOG_MAX) { keyLog.shift(); }
    info('key', JSON.stringify(entry));
    if (keyReportTimer === null) {
      keyReportTimer = setTimeout(function () { keyReportTimer = null; report('key'); }, POST_MIN_GAP_MS);
    }
  }

  var BACK_GRACE_MS = 4000;
  var lastBackCloseAt = 0;
  function isBackKey(e) {
    var k = e && typeof e.key === 'string' ? e.key : '';
    var c = e && typeof e.keyCode === 'number' ? e.keyCode : 0;
    if (k && k !== 'Unidentified') { c = 0; }
    return k === 'Escape' || k === 'GoBack' || k === 'BrowserBack' || c === 27 || c === 4 || c === 461 || c === 10009;
  }

  var heldKeys = {};                          // keyId -> {at, fired}: a long press fires once, after LONG_PRESS_MS of repeats

  function remoteMove(action) {
    var before = remotePos.tab;
    if ((action === 'up' || action === 'down') && remotePos.tab === 3) {
      var box = document.getElementById('remote-stats');
      if (action === 'down' && remotePos.row === -1) { remotePos = { tab: 3, row: 0 }; box.setAttribute('tabindex', '0'); try { box.focus(); } catch (eF) { /* none */ } return; }
      if (action === 'up' && box.scrollTop <= 0) { remotePos = { tab: 3, row: -1 }; remoteFocus(); return; }
      box.scrollTop += (action === 'down' ? 1 : -1) * box.clientHeight * 0.8;
      return;
    }
    remotePos = moveFocus(remotePos, action, remoteLens(), remoteLandings());
    if (remotePos.tab !== before) { remoteStatsSig = ''; remoteArmHide(); }
    remoteFocus();
  }

  /** Info: toggle the stats tab (back to the tab it came from). */
  function remoteToggleStats() {
    if (remotePos.tab === 3) { remotePos = { tab: remoteTabBefore.tab, row: remoteTabBefore.row }; }
    else { remoteTabBefore = { tab: remotePos.tab, row: remotePos.row }; remotePos = { tab: 3, row: -1 }; }
    remoteStatsSig = '';
    remoteRender(true);
    remoteArmHide();
  }

  /**
   * Every key goes through here first, in the capture phase on window: CAF's own key handling (which shows its bar)
   * never sees a key we take. The first navigation key opens the sheet; the next ones act on it.
   */
  function onRemoteKey(e) {
    if (e && e.repeat) {
      if (!remoteOpen || !classifyKey(e, true)) { return; }     // media and volume keys pass through, held or not
      consumedKeys[keyId(e)] = true; e.preventDefault(); e.stopPropagation();
      var h = heldKeys[keyId(e)] || (heldKeys[keyId(e)] = { at: now(), fired: false });
      if (!h.fired && now() - h.at >= LONG_PRESS_MS) {
        var held = classifyKey(e, true);
        var jump = held === 'up' ? 'top' : (held === 'down' ? 'bottom' : (held === 'left' ? 'firsttab' : (held === 'right' ? 'lasttab' : null)));
        if (jump) { h.fired = true; remotePos = moveFocus(remotePos, jump, remoteLens(), remoteLandings()); remoteArmHide(); remoteFocus(); }
      }
      return;   // a held key never opens, then selects
    }
    var action = classifyKey(e, remoteOpen);
    heldKeys[keyId(e)] = { at: now(), fired: false };
    if (action) { logKey(e, action); }          // unhandled keys (volume, media) are not logged or reported
    // Back must always be able to leave the app: it opens the sheet once, and a second Back soon after closing it is left alone.
    if (action === 'close' && isBackKey(e)) { lastBackCloseAt = now(); }
    if (!action) { return; }
    if (action === 'open' || action === 'open-text' || action === 'open-stats') {
      if (!current) { return; }
      remoteShow();
      if (remoteOpen && action === 'open-text') { remotePos = { tab: 1, row: -1 }; remoteRender(true); }
      if (remoteOpen && action === 'open-stats') { remoteToggleStats(); }
      if (remoteOpen) { consumedKeys[keyId(e)] = true; e.preventDefault(); e.stopPropagation(); }
      return;
    }
    consumedKeys[keyId(e)] = true;
    e.preventDefault();
    e.stopPropagation();
    if (action === 'close') { remoteClose(); return; }
    remoteArmHide();
    if (remoteNote) { remoteNote = ''; remoteSig = ''; }
    if (action === 'tab') { remoteMove(e.shiftKey ? 'up' : 'down'); return; }     // keyboard Tab walks the sheet and never leaves it
    if (action === 'text') { remotePos = { tab: 1, row: -1 }; remoteStatsSig = ''; remoteRender(true); return; }
    if (action === 'stats') { remoteToggleStats(); return; }
    if (action === 'select') { remoteSelect(); return; }
    remoteMove(action);
  }

  // ---- touch and pointer: tap the picture to open, tap a row to choose, swipe to change tab or close (WCAG 2.5.1/2.5.7:
  // every gesture has a plain tap or key equivalent). A pointer is tracked from down to up; a move under TAP_PX is a tap.
  var TAP_PX = 14;
  var SWIPE_PX = 56;
  var SWIPE_MS = 900;
  var pointerStart = null;

  function elIndexOf(list, el) {
    for (var i = 0; i < list.length; i++) { if (list[i] === el || (list[i].contains && list[i].contains(el))) { return i; } }
    return -1;
  }

  function onPointerDown(e) {
    if (!e || (e.pointerType === 'mouse' && e.button !== 0)) { return; }
    pointerStart = { x: e.clientX, y: e.clientY, t: now(), target: e.target, inPanes: !!(e.target && e.target.closest && e.target.closest('.remote-panes')) };
    if (remoteOpen) { remoteArmHide(); }
  }

  function swipeTab(delta) {
    var rtl = document.documentElement.getAttribute('dir') === 'rtl';
    var next = remotePos.tab + (rtl ? -delta : delta);
    if (next < 0 || next > 3) { return; }
    remotePos = moveFocus(remotePos, null, remoteLens(), remoteLandings());
    remotePos = { tab: next, row: -1 };
    remoteStatsSig = '';
    remoteFocus();
  }

  function tapAt(target) {
    if (!remoteOpen) {
      if (current) { remoteShow(); }
      return;
    }
    if (!target || !target.closest || !target.closest('.remote-sheet')) { remoteClose(); return; }      // outside the sheet
    if (target.closest('#remote-close')) { remoteClose(); return; }
    var ti = elIndexOf(remoteTabEls, target);
    if (ti >= 0) {
      if (ti !== remotePos.tab) { remoteTabBefore = { tab: remotePos.tab, row: remotePos.row }; }
      remotePos = { tab: ti, row: -1 };
      remoteStatsSig = '';
      remoteFocus();
      return;
    }
    for (var c = 0; c < 3; c++) {
      var ri = elIndexOf(remoteButtons[c], target);
      if (ri >= 0) { remotePos = { tab: c, row: ri }; remoteFocus(); remoteSelect(); return; }
    }
  }

  function onPointerUp(e) {
    var st = pointerStart;
    pointerStart = null;
    if (!st || !e) { return; }
    var dx = e.clientX - st.x;
    var dy = e.clientY - st.y;
    var ax = Math.abs(dx);
    var ay = Math.abs(dy);
    var dt = now() - st.t;
    logKey({ key: 'Pointer:' + (e.pointerType || '?'), code: '', keyCode: null, which: null }, ax < TAP_PX && ay < TAP_PX ? 'tap' : 'swipe');
    if (ax < TAP_PX && ay < TAP_PX) { tapAt(e.target); return; }
    if (dt > SWIPE_MS) { return; }
    if (!remoteOpen) {
      if (dy < -SWIPE_PX && ay > ax && current) { remoteShow(); }       // swipe up from the picture: the sheet rises
      return;
    }
    if (ax > SWIPE_PX && ax > ay * 1.5) { swipeTab(dx < 0 ? 1 : -1); return; }
    var pane = document.getElementById('remote-' + ['audio', 'text', 'quality', 'stats'][remotePos.tab]);
    var atTop = !st.inPanes || !pane || pane.scrollTop <= 0;
    if (dy > SWIPE_PX && ay > ax && atTop) { remoteClose(); }
  }

  if (window.PointerEvent) {
    window.addEventListener('pointerdown', onPointerDown, true);
    window.addEventListener('pointerup', onPointerUp, true);
    window.addEventListener('pointercancel', function () { pointerStart = null; }, true);
  }
  window.addEventListener('keydown', onRemoteKey, true);
  // CAF may also act on keyup/keypress; while we own a key it must not see those either.
  // Only the keys whose keydown WE consumed lose their keyup/keypress: Back left to the platform, media and volume keys
  // are never eaten, whatever the sheet is doing.
  var consumedKeys = {};
  function keyId(e) { return String(e && e.key) + '/' + String(e && e.keyCode); }
  function eatKeyUp(e) {
    var id = keyId(e);
    if (e.type === 'keyup') { delete heldKeys[id]; }
    if (consumedKeys[id]) {
      e.preventDefault(); e.stopPropagation();
      if (e.type === 'keyup') { delete consumedKeys[id]; }
    }
  }
  window.addEventListener('keyup', eatKeyUp, true);
  window.addEventListener('keypress', eatKeyUp, true);

  /**
   * Take the native UI away (CAF 3.x): no default control slots, a hidden touch/keyboard bar and no CC button. Each step
   * is guarded: an SDK without it is skipped, and the capture listener above is the backstop.
   */
  function disableNativeUi() {
    try {
      var controls = cast.framework.ui && cast.framework.ui.Controls && cast.framework.ui.Controls.getInstance();
      if (controls) {
        if (typeof controls.clearDefaultSlotAssignments === 'function') { controls.clearDefaultSlotAssignments(); }
        if (typeof controls.setTouchControlsEnabled === 'function') { controls.setTouchControlsEnabled(false); }
      }
    } catch (e) { info('native controls not cleared:', e && e.message); }
    try {
      var el = document.getElementById('player');
      if (el && el.style) {
        el.style.setProperty('--progress-color', 'transparent');
        el.style.setProperty('--playback-logo-image', 'none');
        el.style.setProperty('--logo-image', 'none');
      }
      var root = el && el.shadowRoot;
      if (root && !root.getElementById('conspect-hide')) {
        var st = document.createElement('style');
        st.id = 'conspect-hide';
        st.textContent = 'cast-media-controls, .controls, .controls-container, .bottom-controls { display: none !important; visibility: hidden !important; }';
        root.appendChild(st);
      }
    } catch (e2) { info('native ui not hidden:', e2 && e2.message); }
  }

  // ---------------------------------------------------------------- start

  playerManager.setMessageInterceptor(messages.MessageType.LOAD, onLoad);
  playerManager.setMessageInterceptor(messages.MessageType.EDIT_TRACKS_INFO, onEditTracks);
  // A status of a MoQ / WebRTC picture carries the rung's blob: or placeholder URL: senders see the cast URL (a copy;
  // writing into CAF's own object made it load that URL, ADR-0114 "Cast media status" rule 3).
  playerManager.setMessageInterceptor(messages.MessageType.MEDIA_STATUS, function (status) {
    try {
      var url = rungs('senderUrl') || (current && current.url) || null;
      var media = status && status.media;
      var shown = media && typeof media.contentUrl === 'string' ? media.contentUrl : '';
      // Only the ladder's own URLs are rewritten: a blob: URL or the WebRTC placeholder (also in a final IDLE).
      if (!url || !shown || (shown.indexOf('blob:') !== 0 && shown.indexOf('/cast/receiver/rtc-') < 0)) { return status; }
      var copy = {};
      for (var k in status) { if (Object.prototype.hasOwnProperty.call(status, k)) { copy[k] = status[k]; } }
      var m = {};
      for (var j in media) { if (Object.prototype.hasOwnProperty.call(media, j)) { m[j] = media[j]; } }
      m.contentUrl = url;
      copy.media = m;
      return copy;
    } catch (e) { return status; }
  });
  playerManager.setMessageInterceptor(messages.MessageType.EDIT_AUDIO_TRACKS, onEditAudioTracks);
  playerManager.setMediaPlaybackInfoHandler(playbackInfo);
  playerManager.addEventListener(EventType.PLAYER_LOAD_COMPLETE, function () { tracksReady = true; applyChoice(); report('loaded'); });
  playerManager.addEventListener(EventType.PLAYER_LOADING, onLoading);
  playerManager.addEventListener(EventType.BUFFERING, onBuffering);
  playerManager.addEventListener(EventType.PLAYING, onPlaying);
  playerManager.addEventListener(EventType.PAUSE, onPause);
  playerManager.addEventListener(EventType.MEDIA_FINISHED, onFinished);
  playerManager.addEventListener(EventType.ERROR, onError);

  context.addCustomMessageListener(NS, function (e) {
    var d = e && e.data;
    if (d && d.type === 'ping') { broadcast(buildReport(), e.senderId); return; }
    if (!d || d.v !== 1) { return; }
    if (d.cmd === 'stats') {
      // The web Cast page asks for the nerd block for a while (it re-asks to keep it alive); never more than 60 s.
      statsWantedUntil = d.on === false ? 0 : now() + 60000;
      broadcast(buildReport(), e.senderId);
    } else if (d.cmd === 'rung' && (d.mode === 'auto' || d.mode === 'lock') && /^(hls|moq|webrtc|srt)$/.test(String(d.rung || 'hls'))) {
      applyRungChoice(d.mode, d.rung || 'hls', function () { nerdCache = null; report('rung'); });
    }
  });
  context.addEventListener(cast.framework.system.EventType.VISIBILITY_CHANGED, onVisibility);
  context.addEventListener(cast.framework.system.EventType.SENDER_DISCONNECTED, function (e) {
    info('sender disconnected:', e && e.reason, 'senders left:', context.getSenders().length);
  });
  // CAF's default closes the app when the LAST sender disconnects explicitly ("requested_by_sender"). A live cast
  // must outlive its sender (a closed tab, a phone leaving), so replace that: a cast ends by the platform STOP
  // (the sender's endSession(true)), by its token ending, or by our idle timer.
  if (typeof context.setLastSenderDisconnectedHandler === 'function') {
    context.setLastSenderDisconnectedHandler(function () {
      if (current && !terminal) { info('last sender left: the stream keeps playing'); return; }
      stopApp('last sender left and nothing is playing');
    });
  }

  var options = new cast.framework.CastReceiverOptions();
  options.useShakaForHls = true;
  options.disableIdleTimeout = true;
  options.customNamespaces = {};
  options.customNamespaces[NS] = cast.framework.system.MessageType.JSON;
  // Google's debug overlay (loaded only for customData.debug) listens here; namespaces cannot be added after start().
  options.customNamespaces[DEBUG_NS] = cast.framework.system.MessageType.JSON;
  options.supportedCommands = messages.Command.STREAM_VOLUME | messages.Command.STREAM_MUTE;
  // The mask is advertised to senders (they hide pause and seek); a PAUSE or SEEK sent anyway (voice) is still
  // executed, and this file then returns to the live edge. enforceSupportedCommands is NOT set: measured, it also
  // refuses this file's own playerManager.seek() and CAF's own pause when the TV hides the app.
  options.playbackConfig = new cast.framework.PlaybackConfig();
  options.playbackConfig.autoResumeDuration = 4;
  options.playbackConfig.initialBandwidth = 6e6;
  options.playbackConfig.shakaConfig = SHAKA_CONFIG;

  // Smart displays (Nest Hub, Lenovo Smart Display) report device capability touch_input_supported. Declaring the app touch
  // optimised stops CAF drawing its own touch controls over ours; the sheet below handles touch itself (pointer events).
  options.touchScreenOptimizedApp = true;
  setState('idle', 'start');
  disableNativeUi();
  context.start(options);
  setTimeout(disableNativeUi, 1500);
  var nativeSweeps = 0;
  var nativeSweep = setInterval(function () { disableNativeUi(); if (++nativeSweeps >= 6) { clearInterval(nativeSweep); } }, 10000);   // a minute is enough: CAF builds its bar once
  setInterval(tick, REPORT_EVERY_MS);
  setInterval(sync, 500);
  armIdleStop();
  info('receiver started: CAF', cast.framework.VERSION, 'namespace', NS);
}());
