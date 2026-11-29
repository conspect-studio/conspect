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
  // Fast preset, for the engine's `[cast] segment_ms = 1000` (video.m3u8 lists ~1.0 s EXTINFs): presentation delay 3 s (3 segments), rebufferingGoal and autoResumeDuration 1.5 s, bufferingGoal 6 s. The
  // engine keeps a 10-segment window = 10 s seekable, above every goal (6 segments under CAF's 10 s goal loops).
  var PRESENTATION_DELAY_S = 6.5;
  var RETRY = { maxAttempts: 6, baseDelay: 500, backoffFactor: 1.5, fuzzFactor: 0.5, timeout: 8000 };
  var SHAKA_CONFIG = {
    streaming: {
      bufferingGoal: 12, rebufferingGoal: 4, bufferBehind: 16, stallThreshold: 3, retryParameters: RETRY
    },
    manifest: { retryParameters: RETRY, defaultPresentationDelay: PRESENTATION_DELAY_S }
  };
  var FAST_PRESENTATION_DELAY_S = 3;
  var FAST_AUTO_RESUME_S = 1.5;
  var FAST_SHAKA_CONFIG = {
    streaming: {
      bufferingGoal: 6, rebufferingGoal: 1.5, bufferBehind: 10, stallThreshold: 3, retryParameters: RETRY
    },
    manifest: { retryParameters: RETRY, defaultPresentationDelay: FAST_PRESENTATION_DELAY_S }
  };
  var FAST_SEGMENT_MAX_S = 1.5;               // every listed EXTINF at most this long = the engine's 1 s segments (2 s: 2.0+)
  var PRESET_TIMEOUT_MS = 1500;               // the one extra GET of video.m3u8 before LOAD proceeds; failure = default preset
  var fast = false;                           // the current stream uses the 1 s preset
  var presentationDelay = PRESENTATION_DELAY_S;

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
    brandStateChanged();
    var title = current && current.title ? current.title : '';
    elBusyTitle.textContent = title;
    elBusyLine.textContent = next === 'buffering' ? 'Buffering' : (retryCount > 0 ? 'Reconnecting' : 'Connecting');
    if (next === 'error' && lastError) {
      elErrSentence.textContent = lastError.message;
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
      if (fast) { copy.autoResumeDuration = FAST_AUTO_RESUME_S; }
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

  /** POST the report to <token base>report: at most one per second, dropped (not queued) when too soon. */
  function post(report) {
    if (!current || terminal) { return; }
    var generation = loadGeneration;
    var t = now();
    if (t - lastPostAt < POST_MIN_GAP_MS) { return; }
    lastPostAt = t;
    var body = JSON.stringify(report);
    // Over the engine's limit (in UTF-8 bytes, as the engine counts): the tracks go first (the sender has them in
    // MEDIA_STATUS), then the device string.
    if (utf8Length(body) > MAX_REPORT_BODY && report.keys) { report.keys = report.keys.slice(-3); body = JSON.stringify(report); }
    if (utf8Length(body) > MAX_REPORT_BODY && report.tracks) { report.tracks = null; body = JSON.stringify(report); }
    if (utf8Length(body) > MAX_REPORT_BODY && report.keys) { report.keys = null; body = JSON.stringify(report); }
    if (utf8Length(body) > MAX_REPORT_BODY) { report.device = report.device.slice(0, 60); body = JSON.stringify(report); }
    if (utf8Length(body) > MAX_REPORT_BODY) { return; }
    try {
      var xhr = new XMLHttpRequest();
      xhr.open('POST', current.base + 'report', true);
      xhr.setRequestHeader('Content-Type', 'application/json');
      xhr.timeout = 4000;
      xhr.onload = function () {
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

  function onBuffering(e) {
    if (!current || terminal || retryTimer !== null) { return; }
    if (e && e.isBuffering === false) { onPlaying(); return; }
    if (state === 'buffering') { return; }
    if (hadPlaying && state === 'playing') { stalls += 1; }
    playingResetTimer = clear(playingResetTimer);
    setState('buffering', 'player buffering');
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
    elBusyLine.textContent = 'Paused';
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
    var lat = r.stats ? r.stats.latency_s : null;
    var behind = behindLive();
    if (state !== 'playing' || lat === null || behind === null || now() - liveSeekAt < 60000) { return; }
    // (1) Far behind (a long pause): at once. Both figures must agree, because a wrong TV clock inflates `lat`.
    //     With a 20 s playlist window Shaka itself moves the playhead before this can happen (measured).
    // (2) A stall leaves the player that much later for good (measured: 7.5 s -> 16 s after one 12 s stall). The
    //     extra buffer is kept while the network is unsteady and given back after 2 minutes of clean playback.
    var far = lat > LATENCY_SEEK_S && behind > LATENCY_SEEK_S - presentationDelay - 4;
    var late = behind > CATCH_UP_BEHIND_S && now() - playingSince > CATCH_UP_AFTER_PLAYING_MS;
    if (far || late) {
      var range = playerManager.getLiveSeekableRange();
      liveSeekAt = now();
      // The range end is already presentationDelay behind the newest segment; stay 1 s inside it.
      var target = Math.max(range.start || 0, range.end - 1);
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
        presentationDelay = isFast ? FAST_PRESENTATION_DELAY_S : PRESENTATION_DELAY_S;
        info('segment preset:', isFast ? '1 s (fast)' : '2 s (default)');
        resolve(request);
      });
    });
  }

  // ---------------------------------------------------------------- on-TV remote panel (P1)
  // A 10-foot panel opened with a remote key: current audio + subtitles + stream status, and lists to pick both.
  // The pure part (key classification, rows, focus moves, status line) sits between the markers below and is
  // unit-tested by tools/cast-proof/test-receiver-remote-unit.mjs; the DOM part after it is covered by
  // tools/cast-proof/test-receiver-remote.mjs (synthetic key events in the real CAF page).

  // Strings by language (UI language = navigator.language prefix, English when unknown). Track names come from the
  // stream and are never translated. {0}, {1} are replaced in order.
  var STRINGS = {
    en: {
      title: 'Playback settings', audio: 'Audio', subtitles: 'Subtitles', off: 'Off', selected: 'Selected',
      none: 'Only one audio track', loadingTracks: 'Tracks are still loading', noText: 'No subtitles in this stream', track: 'Track {0}',
      status: 'Status',playing: 'Playing', buffering: 'Buffering', loading: 'Connecting',
      behind: '{0} s behind live', latencyUnknown: 'latency unknown',rung: 'via {0}',
      hint: 'Up/Down: choose \u00b7 Left/Right: audio or subtitles \u00b7 OK: apply \u00b7 Back: close',
      changed: '{0}: {1}',
      pressOk: 'Press OK or any arrow for audio & subtitles'
    },
    de: {
      title: 'Wiedergabe-Einstellungen', audio: 'Audio', subtitles: 'Untertitel', off: 'Aus', selected: 'Ausgew\u00e4hlt',
      none: 'Nur eine Tonspur', loadingTracks: 'Spuren werden noch geladen', noText: 'Keine Untertitel in diesem Stream', track: 'Spur {0}',
      status: 'Status',playing: 'Wiedergabe', buffering: 'Puffern', loading: 'Verbinden',
      behind: '{0} s hinter Live', latencyUnknown: 'Latenz unbekannt',rung: 'via {0}',
      hint: 'Hoch/Runter: w\u00e4hlen \u00b7 Links/Rechts: Audio oder Untertitel \u00b7 OK: \u00fcbernehmen \u00b7 Zur\u00fcck: schlie\u00dfen',
      changed: '{0}: {1}',
      pressOk: 'OK oder Pfeiltaste: Audio & Untertitel'
    },
    fr: {
      title: 'Param\u00e8tres de lecture', audio: 'Audio', subtitles: 'Sous-titres', off: 'D\u00e9sactiv\u00e9s', selected: 'S\u00e9lectionn\u00e9',
      none: 'Une seule piste audio', loadingTracks: 'Chargement des pistes en cours', noText: 'Aucun sous-titre dans ce flux', track: 'Piste {0}',
      status: '\u00c9tat',playing: 'Lecture', buffering: 'Mise en m\u00e9moire tampon', loading: 'Connexion',
      behind: '{0} s de retard sur le direct', latencyUnknown: 'latence inconnue',rung: 'via {0}',
      hint: 'Haut/Bas : choisir \u00b7 Gauche/Droite : audio ou sous-titres \u00b7 OK : valider \u00b7 Retour : fermer',
      changed: '{0} : {1}',
      pressOk: 'OK ou fl\u00e8che : audio et sous-titres'
    },
    es: {
      title: 'Ajustes de reproducci\u00f3n', audio: 'Audio', subtitles: 'Subt\u00edtulos', off: 'Desactivados', selected: 'Seleccionado',
      none: 'Solo una pista de audio', loadingTracks: 'Las pistas a\u00fan se est\u00e1n cargando', noText: 'Sin subt\u00edtulos en esta emisi\u00f3n', track: 'Pista {0}',
      status: 'Estado',playing: 'Reproduciendo', buffering: 'Almacenando en b\u00fafer', loading: 'Conectando',
      behind: '{0} s por detr\u00e1s del directo', latencyUnknown: 'latencia desconocida',rung: 'v\u00eda {0}',
      hint: 'Arriba/Abajo: elegir \u00b7 Izquierda/Derecha: audio o subt\u00edtulos \u00b7 OK: aplicar \u00b7 Atr\u00e1s: cerrar',
      changed: '{0}: {1}',
      pressOk: 'OK o flecha: audio y subt\u00edtulos'
    }
  };
  var REMOTE_HIDE_MS = 15000;                 // the panel closes after this long without a key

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

  /**
   * What a key press means: 'open', 'close', 'up', 'down', 'left', 'right', 'select', 'toggle' or null.
   * Handles DOM `key` names and the keyCodes of Android TV / Google TV remotes (DPAD 19-23, Back 4, Menu 82/93,
   * Info 457, Captions 460), webOS Back 461 and Tizen Back 10009. While the panel is closed every
   * D-pad, OK, Menu, Info, Settings, Captions and Back key opens it ('open'); while open, Back and Menu close it.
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
    var menu = k === 'ContextMenu' || k === 'Menu' || k === 'Info' || k === 'Settings' || k === 'ClosedCaptionToggle' ||
      k === 'Subtitle' || k === 'MediaTrackSelect' || c === 93 || c === 82 || c === 457 || c === 460;
    var back = k === 'Escape' || k === 'GoBack' || k === 'BrowserBack' || c === 27 || c === 4 || c === 461 || c === 10009;
    if (isOpen) {
      if (dir) { return dir; }
      if (ok) { return 'select'; }
      if (back || menu) { return 'close'; }
      return null;
    }
    if (dir || menu || ok) { return 'open'; }   // the first press of any navigation key opens the panel; the second acts
    if (back) { return 'open'; }                // Back also opens it (Google TV may deliver Back to the page); Back again closes
    return null;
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

  /**
   * The two lists of the panel from loadedTracks() output (or null): {audio: [row], text: [row]}; a row is
   * {id, label, sub, selected}. The subtitle list always starts with Off (id null).
   */
  function buildRows(t, S) {
    var audio = [];
    var text = [{ id: null, label: S.off, sub: '', selected: true }];
    if (!t) { return { audio: audio, text: text }; }
    var i;
    for (i = 0; i < t.audio.length && i < MAX_TRACKS; i++) {
      var a = trackLabel(t.audio[i], i, S);
      audio.push({ id: t.audio[i].trackId, label: a.label, sub: a.sub, selected: t.audio[i].trackId === t.audioActive });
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
   * Move the highlight. pos = {col: 0 audio | 1 subtitles, row}; lens = [audio rows, subtitle rows]. Up/Down stay in
   * the list (they stop at the ends: nothing wraps, so a held key cannot lose its place), Left/Right change list and
   * land on the row nearest the same height. An empty list is skipped.
   */
  function moveFocus(pos, dir, lens) {
    var col = pos.col;
    var row = pos.row;
    if (dir === 'up') { row = Math.max(0, row - 1); }
    else if (dir === 'down') { row = Math.min(lens[col] - 1, row + 1); }
    else if (dir === 'left' || dir === 'right') {
      var other = dir === 'left' ? 0 : 1;
      if (other !== col && lens[other] > 0) { col = other; row = Math.min(row, lens[col] - 1); }
    }
    if (lens[col] <= 0) { col = lens[0] > 0 ? 0 : 1; row = 0; }
    return { col: col, row: Math.max(0, Math.min(row, Math.max(0, lens[col] - 1))) };
  }

  /** The row to highlight when the panel opens: the selected audio row, else the selected subtitle row. */
  function initialFocus(rows) {
    for (var i = 0; i < rows.audio.length; i++) { if (rows.audio[i].selected) { return { col: 0, row: i }; } }
    return { col: rows.audio.length ? 0 : 1, row: 0 };
  }

  /** One-line stream status: "Playing \u00b7 6.8 s behind live \u00b7 1280x720 via hls". */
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
  // </remote-pure>

  var remoteEl = document.getElementById('remote');
  var remoteOpen = false;
  var remotePos = { col: 0, row: 0 };
  var remoteRows = { audio: [], text: [] };
  var remoteHideTimer = null;
  var remoteTick = null;
  var remoteStrings = pickStrings(remoteLangTag());
  var remoteLang = pickStrings(remoteLangTag()) === STRINGS.en ? 'en' : String(remoteLangTag()).toLowerCase().split(/[-_]/)[0];
  var remoteButtons = [[], []];
  var remoteReturnFocus = null;

  function remoteMake(tag, cls, text) {
    var el = document.createElement(tag);
    if (cls) { el.className = cls; }
    if (text !== undefined) { el.textContent = text; }
    return el;
  }

  function remoteActive(rows) {
    for (var i = 0; i < rows.length; i++) { if (rows[i].selected) { return rows[i].label; } }
    return remoteStrings.off;
  }

  var remoteSig = '';
  try { document.documentElement.setAttribute('lang', remoteLang); } catch (eLang) { /* none */ }
  var hintShownForLoad = false;
  var remoteLive = document.getElementById('remote-live');

  function remoteLangTag() {
    var n = typeof navigator !== 'undefined' ? navigator : {};
    return (n.languages && n.languages[0]) || n.language || 'en';
  }

  function remoteStatusText() {
    var tr = ladder('transport');
    var stats = buildStats() || {};
    return remoteStrings.status + ': ' + statusLine({
      state: state, latency: stats.latency_s, width: stats.width, height: stats.height, rung: tr && tr.rung
    }, remoteStrings);
  }

  /** Rebuild the rows only when the track set or the selection changed; the status text is refreshed on its own. */
  function remoteRender(force) {
    if (!remoteEl || !document.getElementById('remote-status') || !document.getElementById('remote-audio') || !document.getElementById('remote-text')) { return; }
    var S = remoteStrings;
    var rows = buildRows(loadedTracks(), S);
    var sig = JSON.stringify(rows);
    var statusEl = document.getElementById('remote-status');
    var text = remoteStatusText();
    if (statusEl.textContent !== text) { statusEl.textContent = text; }
    if (!force && sig === remoteSig) { return; }
    remoteSig = sig;
    remoteRows = rows;
    remotePos = moveFocus(remotePos, null, [rows.audio.length, rows.text.length]);
    remoteEl.setAttribute('lang', remoteLang);
    document.getElementById('remote-title').textContent = S.title;
    document.getElementById('remote-hint').textContent = S.hint;
    var cols = [['remote-audio', S.audio, rows.audio, S.none], ['remote-text', S.subtitles, rows.text, S.noText]];
    remoteButtons = [[], []];
    for (var c = 0; c < 2; c++) {
      var box = document.getElementById(cols[c][0]);
      while (box.firstChild) { box.removeChild(box.firstChild); }
      var head = remoteMake('div', 'remote-col-title', cols[c][1]);
      head.id = cols[c][0] + '-title';
      box.appendChild(head);
      box.setAttribute('aria-labelledby', head.id);
      var list = cols[c][2];
      var body = remoteMake('div', 'remote-col-body');
      for (var r = 0; r < list.length; r++) {
        var b = remoteMake('div', 'remote-row' + (list[r].selected ? ' is-selected' : ''));
        b.setAttribute('role', 'radio');
        b.setAttribute('aria-checked', list[r].selected ? 'true' : 'false');
        b.setAttribute('tabindex', '-1');
        var mark = remoteMake('span', 'remote-mark', list[r].selected ? '\u25cf' : '\u25cb');
        mark.setAttribute('aria-hidden', 'true');
        b.appendChild(mark);
        var label = remoteMake('span', 'remote-label', list[r].label);
        label.setAttribute('dir', 'auto');
        b.appendChild(label);
        if (list[r].sub) { b.appendChild(remoteMake('span', 'remote-sub', list[r].sub)); }
        if (list[r].selected) {
          var tag = remoteMake('span', 'remote-tag', S.selected);
          tag.setAttribute('aria-hidden', 'true');
          b.appendChild(tag);
        }
        body.appendChild(b);
        remoteButtons[c].push(b);
      }
      if (!tracksReady && list.length <= 1) { body.appendChild(remoteMake('div', 'remote-empty', S.loadingTracks)); }
      else if (c === 0 && list.length <= 1) { body.appendChild(remoteMake('div', 'remote-empty', cols[c][3])); }
      box.appendChild(body);
    }
    remoteFocus();
  }


  /** Spoken confirmation through the one live region. */
  function remoteSay(text) {
    if (remoteLive) { remoteLive.textContent = ''; setTimeout(function () { remoteLive.textContent = text; }, 60); }
  }

  function remoteFocus() {
    for (var c = 0; c < 2; c++) {
      for (var r = 0; r < remoteButtons[c].length; r++) {
        var on = c === remotePos.col && r === remotePos.row;
        if (on) { remoteButtons[c][r].classList.add('is-focus'); } else { remoteButtons[c][r].classList.remove('is-focus'); }
        remoteButtons[c][r].setAttribute('tabindex', on ? '0' : '-1');
      }
    }
    document.getElementById('remote-audio').className = 'remote-col' + (remotePos.col === 0 ? ' is-active' : '');
    document.getElementById('remote-text').className = 'remote-col' + (remotePos.col === 1 ? ' is-active' : '');
    var cur = remoteButtons[remotePos.col] && remoteButtons[remotePos.col][remotePos.row];
    if (cur) {
      try { cur.focus(); } catch (e) { /* not focusable */ }
      if (cur.scrollIntoView) { try { cur.scrollIntoView({ block: 'nearest' }); } catch (e2) { /* old engine */ } }
    }
  }

  function remoteArmHide() {
    remoteHideTimer = clear(remoteHideTimer);
    remoteHideTimer = setTimeout(remoteClose, REMOTE_HIDE_MS);
  }

  function remoteShow() {
    if (!remoteEl || !current || (state !== 'playing' && state !== 'buffering' && state !== 'loading')) { return; }
    remoteOpen = true;
    remoteReturnFocus = document.activeElement;
    remoteRows = buildRows(loadedTracks(), remoteStrings);
    remotePos = initialFocus(remoteRows);
    remoteEl.removeAttribute('hidden');
    remoteEl.setAttribute('data-open', 'true');
    remoteRender(true);
    remoteArmHide();
    remoteTick = remoteTick || setInterval(function () { if (remoteOpen) { remoteRender(); } }, 1000);
  }

  function remoteClose() {
    remoteHideTimer = clear(remoteHideTimer);
    if (remoteTick !== null) { clearInterval(remoteTick); remoteTick = null; }
    if (!remoteOpen) { return; }
    remoteOpen = false;
    if (remoteEl) { remoteEl.setAttribute('hidden', ''); remoteEl.setAttribute('data-open', 'false'); }
    try {
      if (remoteReturnFocus && remoteReturnFocus.focus && remoteReturnFocus !== document.body) { remoteReturnFocus.focus(); }
      else if (document.activeElement && document.activeElement.blur) { document.activeElement.blur(); }
    } catch (e) { /* none */ }
    remoteReturnFocus = null;
  }

  /** setState hook: the panel only exists over a picture. */
  function remoteStateChanged() {
    if (remoteOpen && state !== 'playing' && state !== 'buffering' && state !== 'loading') { remoteClose(); }
  }

  /** The selected row: apply it with CAF's own track managers (as an EDIT_TRACKS_INFO would), then remember + report. */
  function remoteSelect() {
    var rows = remotePos.col === 0 ? remoteRows.audio : remoteRows.text;
    var row = rows[remotePos.row];
    if (!row) { return; }
    if (!tracksReady) { remoteSay(remoteStrings.loadingTracks); return; }
    try {
      if (remotePos.col === 0) {
        playerManager.getAudioTracksManager().setActiveById(row.id);
      } else {
        playerManager.getTextTracksManager().setActiveByIds(row.id === null ? [] : [row.id]);
      }
      info('remote: ' + (remotePos.col === 0 ? 'audio' : 'text') + ' ->', row.label);
    } catch (e) { info('remote: track not applied:', e && e.message); return; }
    for (var i = 0; i < rows.length; i++) { rows[i].selected = i === remotePos.row; }
    remoteSay(fmt(remoteStrings.changed, [remotePos.col === 0 ? remoteStrings.audio : remoteStrings.subtitles, row.label]));
    remoteSig = '';
    remoteRender();
    scheduleCapture();            // remembers language + name, reports to the senders, then re-renders from CAF's truth
  }

  // ---------------------------------------------------------------- branding + key hint + key probe (P6)
  // CAF's own player bar (LIVE, [CC], no audio choice) is never ours to show: the panel above is the only control.
  // The wordmark stays in a corner while a picture plays; the hint appears for a few seconds at the start of a
  // picture and after every key, then fades.
  var HINT_MS = 6000;
  var brandEl = document.getElementById('brand');
  var brandHint = document.getElementById('brand-hint');
  var hintTimer = null;
  var keyReportTimer = null;

  function brandStateChanged() {
    if (!brandEl) { return; }
    var show = state === 'playing' || state === 'buffering';
    brandEl.setAttribute('data-show', show ? 'true' : 'false');
    if (state === 'playing' && !hintShownForLoad) { hintShownForLoad = true; hintShow(); }
    if (state === 'idle' || state === 'error') { hintShownForLoad = false; hintHide(); }
  }

  function hintShow() {
    if (!brandHint || remoteOpen || !current) { return; }
    brandHint.textContent = remoteStrings.pressOk;
    brandHint.setAttribute('lang', remoteLang);
    brandHint.setAttribute('data-on', 'true');
    hintTimer = clear(hintTimer);
    hintTimer = setTimeout(hintHide, HINT_MS);
  }

  function hintHide() {
    hintTimer = clear(hintTimer);
    if (brandHint) { brandHint.setAttribute('data-on', 'false'); }
  }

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

  /** Whether a key event belongs to the platform (volume, power, media transport) and must not be consumed. */
  function isSystemKey(e) {
    var c = e && typeof e.keyCode === 'number' ? e.keyCode : 0;
    var k = e && typeof e.key === 'string' ? e.key : '';
    return k.indexOf('Audio') === 0 || k.indexOf('Media') === 0 && k !== 'MediaTrackSelect' || k === 'Power' || k === 'Shift' || k === 'Control' || k === 'Alt' || k === 'Meta' ||
      c === 24 || c === 25 || c === 164 || c === 165 || c === 166 || c === 175 || c === 174 || c === 173;
  }

  /**
   * Every key goes through here first, in the capture phase on window: CAF's own key handling (which shows its bar)
   * never sees a key we take. The first navigation key opens the panel; the next ones act on it.
   */
  function onRemoteKey(e) {
    if (e && e.repeat) { if (remoteOpen) { consumedKeys[keyId(e)] = true; e.preventDefault(); e.stopPropagation(); } return; }   // a held key never opens, then selects
    var action = classifyKey(e, remoteOpen);
    logKey(e, action);
    // Back must always be able to leave the app: it opens the panel once, and a second Back soon after closing it is left alone.
    if (action === 'open' && isBackKey(e)) {
      if (now() - lastBackCloseAt < BACK_GRACE_MS) { return; }
    }
    if (action === 'close' && isBackKey(e)) { lastBackCloseAt = now(); }
    if (!action) { if (current && !remoteOpen && !isSystemKey(e)) { hintShow(); } return; }
    if (action === 'open') {
      if (!current) { return; }
      remoteShow();
      if (remoteOpen) { hintHide(); consumedKeys[keyId(e)] = true; e.preventDefault(); e.stopPropagation(); }
      return;
    }
    consumedKeys[keyId(e)] = true;
    e.preventDefault();
    e.stopPropagation();
    if (action === 'close') { remoteClose(); hintShow(); return; }
    remoteArmHide();
    if (action === 'select') { remoteSelect(); return; }
    var lens = [remoteRows.audio.length, remoteRows.text.length];
    remotePos = moveFocus(remotePos, action, lens);
    remoteFocus();
  }

  window.addEventListener('keydown', onRemoteKey, true);
  // CAF may also act on keyup/keypress; while we own a key it must not see those either.
  // Only the keys whose keydown WE consumed lose their keyup/keypress: Back left to the platform, media and volume keys
  // are never eaten, whatever the panel is doing.
  var consumedKeys = {};
  function keyId(e) { return String(e && e.key) + '/' + String(e && e.keyCode); }
  function eatKeyUp(e) {
    var id = keyId(e);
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
    if (e && e.data && e.data.type === 'ping') { broadcast(buildReport(), e.senderId); }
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

  options.touchScreenOptimizedApp = false;
  setState('idle', 'start');
  disableNativeUi();
  context.start(options);
  setTimeout(disableNativeUi, 1500);
  setInterval(disableNativeUi, 10000);
  setInterval(tick, REPORT_EVERY_MS);
  setInterval(sync, 500);
  armIdleStop();
  info('receiver started: CAF', cast.framework.VERSION, 'namespace', NS);
}());
