/*
 * Conspect Cast receiver: MoQ rung player (ADR-0114 slice 4). Plain script, ES5 syntax only. Loaded on demand by
 * ladder.js after the engine offered `moq`, together with moq-vendor.js (global MoqVendor: @moq/net's WebTransport
 * client and the hang CMAF segment writers, built by tools/cast-proof/moq-vendor).
 *
 * What it does: one WebTransport session per lease (authorized by the lease URL), subscribes to the `video` track and
 * the chosen audio track of the lease's broadcast, wraps every received frame in a one-sample CMAF fragment
 * (tfdt = timestamp - B, B = the first video keyframe's timestamp of the attachment; timescale 1 us) and appends it to
 * the SourceBuffers of a MediaSource that CAF plays as a blob: URL in its own element. Bounded everywhere
 * (decision 6, "Receiver buffers"): pending 60 fragments / 4 MiB / 1 s per track (soft reset), 2 s behind and 3 s
 * ahead of the playhead and 16 MiB by the player's account (hard reset), one append at a time, 2 s without updateend
 * (hard reset), one QuotaExceeded retry. No secrets: the lease URL is never logged.
 *
 * API: ConspectMoq.open(lease, opts) -> player. opts: {audioIndex, video: fn -> media element, onReady(), onFail(stage,
 * detail), onSoft(cause), onHard(cause), onClosed(session)}. player: {url, mediaSource, B (us or null),
 * setAudio(index), counts(), renew(lease), close(), engineTime(mediaTimeSec)}.
 */
(function (root) {
  'use strict';

  var MAX_PENDING_FRAGMENTS = 60;
  var MAX_PENDING_BYTES = 4 * 1024 * 1024;
  var MAX_PENDING_SPAN_US = 1000000;
  // Before the element opens the MediaSource: at most this much waits, from the newest keyframe on.
  var MAX_PREROLL_FRAGMENTS = 120;
  var MAX_PREROLL_SPAN_US = 2500000;
  var MAX_RETAINED_BYTES = 16 * 1024 * 1024;
  var BACK_S = 2;
  var AHEAD_JUMP_S = 1.5;
  var AHEAD_HARD_S = 3;
  var TARGET_S = 0.4;
  var CATCH_UP_S = 0.8;
  var APPEND_DEADLINE_MS = 2000;
  // Allow a cold QUIC connection and in-band MoQ SETUP to finish before giving up.
  var OPEN_DEADLINE_MS = 5000;
  var GROUP_DEADLINE_MS = 3000;
  var HOUSEKEEP_MS = 250;
  var RING = 512;
  var AUDIO_REANCHOR_US = 250000;
  var AUDIO_REORDER_US = 120000;
  var LOG = '[conspect-cast]';

  function info() {
    var a = Array.prototype.slice.call(arguments).map(function (x) {
      return typeof x === 'string' ? x.replace(/ticket=[^&\s"']*/g, 'ticket=…').replace(/\/cast\/[A-Za-z0-9_-]{6}[A-Za-z0-9_-]*/g, '/cast/…').slice(0, 120) : x;
    });
    a.unshift(LOG);
    try { console.info.apply(console, a); } catch (e) { /* console missing */ }
  }
  function now() { return root.performance && root.performance.now ? root.performance.now() : Date.now(); }

  function b64hex(b64) {
    if (!b64) { return undefined; }
    var bin = root.atob(b64);
    var out = '';
    for (var i = 0; i < bin.length; i++) { var h = bin.charCodeAt(i).toString(16); out += h.length < 2 ? '0' + h : h; }
    return out;
  }

  /**
   * An HEVC init segment from the writer's AVC one: the VisualSampleEntry layout of `hvc1` is the `avc1` one, and the
   * configuration box carries the engine's record verbatim, so only two box types change. The box tree is walked
   * (moov/trak/mdia/minf/stbl/stsd): the `avc1` sample entry becomes `hvc1` and its `avcC` child `hvcC`; no other byte
   * is touched, so a record that happens to contain those letters is never altered. Any other codec is unchanged.
   */
  function sampleEntry(init, codec) {
    if (!/^hvc1\./.test(codec || '')) { return init; }
    var out = new Uint8Array(init);
    var CONTAINERS = { moov: 1, trak: 1, mdia: 1, minf: 1, stbl: 1 };
    function type(at) { return String.fromCharCode(out[at + 4], out[at + 5], out[at + 6], out[at + 7]); }
    function size(at) { return ((out[at] << 24) >>> 0) + (out[at + 1] << 16) + (out[at + 2] << 8) + out[at + 3]; }
    function setType(at, t) { for (var k = 0; k < 4; k++) { out[at + 4 + k] = t.charCodeAt(k); } }
    var done = 0;
    function walk(from, to) {
      var at = from;
      while (at + 8 <= to) {
        var n = size(at);
        if (n < 8 || at + n > to) { throw new Error('hevc init segment: bad box at ' + at); }
        var t = type(at);
        if (CONTAINERS[t]) { walk(at + 8, at + n); }
        else if (t === 'stsd') {
          // FullBox (4) + entry_count (4), then the sample entries.
          var entry = at + 16;
          if (entry + 8 > at + n || type(entry) !== 'avc1') { throw new Error('hevc init segment: no avc1 entry'); }
          setType(entry, 'hvc1'); done++;
          // VisualSampleEntry fields: 8 (SampleEntry) + 70 (visual) bytes after the entry header, then child boxes.
          var child = entry + 8 + 78;
          var end = entry + size(entry);
          while (child + 8 <= end) {
            if (type(child) === 'avcC') { setType(child, 'hvcC'); done++; break; }
            var cn = size(child);
            if (cn < 8) { break; }
            child += cn;
          }
        }
        at += n;
      }
    }
    walk(0, out.length);
    if (done !== 2) { throw new Error('hevc init segment: unexpected layout'); }
    return out;
  }

  function concat(list, total) {
    var out = new Uint8Array(total);
    var o = 0;
    for (var i = 0; i < list.length; i++) { out.set(list[i], o); o += list[i].length; }
    return out;
  }

  // ---------------------------------------------------------------- per-track SourceBuffer queue

  function Track(kind, mime, init, player) {
    this.kind = kind; this.mime = mime; this.init = init; this.player = player;
    this.sb = null; this.queue = []; this.bytes = 0; this.firstTs = null; this.lastTs = null;
    this.inflight = null; this.timer = null; this.retry = null; this.quota = false; this.needKey = true;
    this.ring = [];       // appended and not removed: {ts, size}
    this.retained = 0;
    this.lastDur = 33300;
  }
  Track.prototype.attach = function (ms) {
    var self = this;
    this.sb = ms.addSourceBuffer(this.mime);
    try { this.sb.mode = 'segments'; } catch (e) { /* default */ }
    this.sb.addEventListener('updateend', function () { if (!self.retired) { self.updateEnd(); } });
    this.sb.addEventListener('error', function () { if (!self.retired) { self.player.hard(self.kind + ' sourcebuffer error'); } });
    // Frames that arrived before the element opened the MediaSource are kept (pre-roll): the init segment goes first.
    this.queue.unshift(this.init); this.bytes += this.init.length;
    this.inflight = null; this.retry = null; this.quota = false; this.ring = []; this.retained = 0;
    this.pump();
  };
  /** A remove() has the same 2 s to end as an append (hard reset otherwise). */
  Track.prototype.armDeadline = function (what) {
    var self = this;
    this.clearTimer();
    this.timer = setTimeout(function () { self.timer = null; if (!self.retired) { self.player.hard('no updateend for 2 s (' + what + ' ' + self.kind + ')'); } }, APPEND_DEADLINE_MS);
  };
  Track.prototype.clearTimer = function () { if (this.timer !== null) { clearTimeout(this.timer); this.timer = null; } };
  Track.prototype.push = function (frag, ts) {
    if (this.typeAfter) {
      // A codec change waits for the old codec's audio to drain: the new track's media waits behind it, under the
      // same bounds as any pending queue.
      var ta = this.typeAfter;
      ta.held.push(frag); ta.heldBytes += frag.length;
      if (ta.heldFirst === null) { ta.heldFirst = ts; }
      if (ta.held.length > MAX_PENDING_FRAGMENTS || ta.heldBytes > MAX_PENDING_BYTES || ts - ta.heldFirst > MAX_PENDING_SPAN_US) {
        this.player.hard('audio switch: codec change did not drain');
      }
      return;
    }
    this.queue.push(frag); this.bytes += frag.length;
    if (this.firstTs === null) { this.firstTs = ts; }
    this.lastTs = ts;
    if (this.sb === null) {
      // Before the element opened the MediaSource: not a reset, just wait for the next keyframe.
      if (this.queue.length > MAX_PREROLL_FRAGMENTS || this.bytes > MAX_PENDING_BYTES || this.lastTs - this.firstTs > MAX_PREROLL_SPAN_US) {
        // Both tracks: the audio left behind would overflow alone and lose the next keyframe too.
        var pl = this.player;
        pl.vt.dropPending(); if (pl.at) { pl.at.dropPending(); }
        pl.needKey = true; pl.audioFloor = null; pl.aq = []; pl.aTs = null; pl.aNext = null;
      }
      return;
    }
    if (this.queue.length > MAX_PENDING_FRAGMENTS || this.bytes > MAX_PENDING_BYTES ||
        (this.firstTs !== null && this.lastTs - this.firstTs > MAX_PENDING_SPAN_US)) {
      this.player.soft('pending overflow ' + this.kind + '');
      return;
    }
    this.pump();
  };
  /**
   * Switch this track to another stream of the same kind in place (an audio track change): the same SourceBuffer,
   * a new initialization segment queued ahead of the new stream's media, `changeType` first when the codec string
   * differs. A SourceBuffer is never removed or added while playing: Cast firmware refuses addSourceBuffer on a
   * MediaSource that already started, which turned every audio change into a full reload. False when the codec
   * differs and the browser has no `changeType` (the caller resets instead).
   */
  Track.prototype.reinit = function (init, mime) {
    var sb = this.sb;
    if (this.typeAfter) {
      // A transition is already waiting for the old codec to drain: retarget it (whatever the codecs), and forget the
      // media held for the superseded selection. Only the old codec's drain stays queued.
      this.typeAfter.mime = mime; this.typeAfter.init = init; this.typeAfter.held = []; this.typeAfter.heldBytes = 0; this.typeAfter.heldFirst = null;
      this.mime = mime; this.init = init;
      return true;
    }
    if (mime !== this.mime && !(sb && typeof sb.changeType === 'function')) { return false; }
    // What is queued is the old track's audio, laid down before the switch: it is appended first, then the new
    // init (a queued codec change applies at that boundary), then the new track's media.
    if (mime !== this.mime) {
      if (this.queue.length || this.inflight || this.retry) { this.typeAfter = { mime: mime, init: init, held: [], heldBytes: 0, heldFirst: null }; this.mime = mime; this.init = init; return true; }
      this.pendingType = mime; this.mime = mime;
    }
    this.init = init;
    this.queue.push(init); this.bytes += init.length;
    this.pump();
    return true;
  };
  Track.prototype.dropPending = function () {
    this.queue = []; this.bytes = 0; this.firstTs = null; this.lastTs = null;
    if (this.typeAfter) { this.typeAfter.held = []; this.typeAfter.heldBytes = 0; this.typeAfter.heldFirst = null; }
  };
  Track.prototype.pump = function () {
    var sb = this.sb;
    if (!sb || sb.updating || this.inflight || this.player.ms.readyState !== 'open') { return; }
    var buf;
    var ts = this.lastTs;
    if (this.pendingType) {
      try { sb.changeType(this.pendingType); } catch (e0) { this.player.hard('changeType failed'); return; }
      this.pendingType = null;
    }
    if (this.retry) { buf = this.retry; this.retry = null; } else {
      if (!this.queue.length && this.typeAfter) {
        // The old codec's audio is appended (nothing queued, in flight or retried): switch type, then the new init,
        // then the new track's media that waited.
        var after = this.typeAfter; this.typeAfter = null;
        try { sb.changeType(after.mime); } catch (e1) { this.player.hard('changeType failed'); return; }
        this.queue.push(after.init); this.bytes += after.init.length;
        for (var h = 0; h < after.held.length; h++) { this.queue.push(after.held[h]); this.bytes += after.held[h].length; }
      }
      if (!this.queue.length) { return; }
      buf = concat(this.queue, this.bytes);
      this.queue = []; this.bytes = 0; this.firstTs = null; this.lastTs = null;
    }
    this.inflight = buf;
    var self = this;
    this.clearTimer();
    this.timer = setTimeout(function () { self.timer = null; if (!self.retired) { self.player.hard('no updateend for 2 s (' + self.kind + ')'); } }, APPEND_DEADLINE_MS);
    try {
      sb.appendBuffer(buf);
      this.ring.push({ ts: ts, size: buf.length }); this.retained += buf.length;
      if (this.ring.length > RING) { this.retained -= this.ring.shift().size; }
    } catch (e) {
      this.clearTimer();
      if (e && e.name === 'QuotaExceededError' && !this.quota) {
        this.quota = true; this.retry = buf; this.inflight = null;
        var ct = this.player.currentTime();
        try { sb.remove(0, Math.max(0, ct - 0.5)); } catch (e2) { this.player.hard('quota remove failed'); return; }
        this.armDeadline('quota remove');
        return;
      }
      this.inflight = null;
      this.player.hard('append failed: ' + (e && e.name));
    }
  };
  Track.prototype.updateEnd = function () {
    this.clearTimer();
    var wasRetry = this.retry !== null;
    this.inflight = null;
    if (!wasRetry) { this.quota = false; }
    this.player.afterUpdate(this);
    this.pump();
  };
  Track.prototype.trim = function (ct) {
    var sb = this.sb;
    if (!sb || sb.updating || this.inflight || this.retry || ct - BACK_S <= 0.5) { return; }
    try {
      if (sb.buffered.length && sb.buffered.start(0) < ct - BACK_S - 0.5) {
        sb.remove(0, ct - BACK_S);
        this.armDeadline('trim');
        // The account: forget what was removed (appended before the playhead minus the back buffer).
        var limit = ct - BACK_S;
        while (this.ring.length > 1 && this.player.mediaSeconds(this.ring[0].ts) < limit) { this.retained -= this.ring.shift().size; }
      }
    } catch (e) { /* the next housekeeping tries again */ }
  };

  // ---------------------------------------------------------------- one transport session

  function Session(player, lease, id) {
    this.player = player; this.lease = lease; this.id = id; this.closed = false; this.conn = null;
    this.abort = typeof AbortController === 'function' ? new AbortController() : null;
    this.held = [];       // frames of a successor session, held until activation: {kind, ts, data, key}
    this.heldBytes = 0;
    this.firstKeyTs = null;
    this.gotGroup = false;
  }
  Session.prototype.close = function () {
    if (this.closed) { return; }
    this.closed = true;
    try { if (this.abort) { this.abort.abort(); } } catch (e) { /* ignore */ }
    try { if (this.conn) { this.conn.close(); } } catch (e2) { /* ignore */ }
    if (this.origin) { try { this.origin.close(); } catch (e3) { /* ignore */ } }
  };
  Session.prototype.open = function (cb) {
    var self = this;
    var V = root.MoqVendor;
    var done = false;
    function fail(why) { if (!done) { done = true; cb(why); } }
    var timer = setTimeout(function () { fail('connect timeout'); }, OPEN_DEADLINE_MS);
    try {
      this.origin = new V.Origin.Producer();
      V.Connection.connect({
        url: new URL(this.lease.url), websocket: { enabled: false }, consume: this.origin,
        signal: this.abort ? this.abort.signal : undefined
      }).then(function (conn) {
        clearTimeout(timer);
        if (self.closed) { try { conn.close(); } catch (e) { /* ignore */ } fail('closed'); return; }
        self.conn = conn;
        conn.closed.then(function () { if (!self.closed) { self.player.sessionClosed(self); } });
        if (!done) { done = true; cb(null); }
      }, function () { clearTimeout(timer); fail('connect refused or unreachable'); });
    } catch (e) { clearTimeout(timer); fail('connect failed'); }
  };
  Session.prototype.subscribe = function () {
    var self = this;
    var V = root.MoqVendor;
    var req = this.origin.request(V.Path.from(this.lease.broadcast));
    var started = now();
    function begin(bc) {
      self.readTrack('video', bc.track('video'));
      var idx = self.player.audioIndex;
      var a = self.lease.audio && self.lease.audio[idx];
      if (a) { self.audioName = a.track; self.readTrack('audio', bc.track(a.track)); }
    }
    var cur = req.active.peek();
    if (cur) { begin(cur); } else {
      var off = req.active.changed(function (bc) { if (bc && !self.closed) { begin(bc); } });
      this.offActive = off;
    }
    this.req = req;
    setTimeout(function () {
      if (self.closed || self.gotGroup || self.player.failed) { return; }
      if (self.player.active === self) { self.player.fail('first-frame', 'no group within ' + GROUP_DEADLINE_MS + ' ms'); }
      else { self.player.dropSession(self); }      // a successor that never delivers costs nothing: the old session runs on
    }, GROUP_DEADLINE_MS - (now() - started));
  };
  Session.prototype.readTrack = function (kind, track) {
    var self = this;
    var V = root.MoqVendor;
    var sub = track.subscribe(kind === 'audio' ? { maxAge: 1000 } : {});
    function deliver(f, first) {
      if (!f || !f.payload || f.payload.length === 0) { return; }
      var dec = V.Varint.decode(f.payload);
      var data = dec[1];
      if (data.length > 0) { self.gotGroup = true; self.player.onFrame(self, kind, dec[0], data, first); }
    }
    if (kind === 'audio') {
      // Audio: one MoQ group per few frames, delivered by independent QUIC streams that can overtake each other:
      // arrival order (recvGroup) loses none; ordered() would skip every group that arrives late. The player puts
      // the frames back in timestamp order (a small reorder window) before appending.
      this.audioSub = sub;
      // After an audio track change this subscription is closed, but reads already resolved still call back: only
      // the current subscription may deliver (an old track's frame after the new init would play the wrong audio).
      var current = function () { return !self.closed && self.audioSub === sub; };
      (function nextGroup() {
        if (!current()) { return; }
        sub.recvGroup().then(function (g) {
          if (!current()) { return; }
          if (!g) { return; }
          (function nextFrame() {
            if (!current()) { return; }
            g.readFrame().then(function (f) {
              if (!current()) { return; }
              if (!f) { nextGroup(); return; }
              try { deliver(f, false); } catch (e) { self.player.hard('frame decode: ' + (e && e.message)); }
              nextFrame();
            }, function () { nextGroup(); });
          }());
        }, function (e) { if (current()) { self.player.sessionClosed(self, e); } });
      }());
      return;
    }
    var ord = sub.ordered();
    this.videoSub = ord;
    function next() {
      if (self.closed) { return; }
      ord.readFrame().then(function (f) {
        if (self.closed) { return; }
        if (!f) { if (!self.closed) { self.player.sessionClosed(self); } return; }
        try { deliver(f, f.frame === 0); } catch (e) { self.player.hard('frame decode: ' + (e && e.message)); }
        next();
      }, function (e) { if (!self.closed) { self.player.sessionClosed(self, e); } });
    }
    next();
  };
  Session.prototype.setAudio = function (idx) {
    // Subscribe to another audio track on the same session; the old subscription is closed.
    if (this.audioSub) { try { this.audioSub.close(); } catch (e) { /* ignore */ } this.audioSub = null; }
    var a = this.lease.audio && this.lease.audio[idx];
    var bc = this.req && this.req.active.peek();
    if (a && bc) { this.audioName = a.track; this.readTrack('audio', bc.track(a.track)); }
  };

  // ---------------------------------------------------------------- the player

  function Player(lease, opts) {
    var V = root.MoqVendor;
    this.opts = opts; this.lease = lease;
    this.audioIndex = Math.max(0, Math.min((lease.audio || []).length - 1, opts.audioIndex || 0));
    this.B = null; this.aNext = null; this.aq = []; this.starve = 0; this.failed = false; this.closed = false; this.ready = false;
    this.soft_n = []; this.hard_n = []; this.softTotal = 0; this.hardTotal = 0; this.lastCause = null;
    this.sessions = []; this.active = null; this.successor = null; this.seq = 0; this.sid = 0;
    this.needKey = true; this.audioFloor = null; this.aTs = null;
    var vd = b64hex(lease.video && lease.video.description);
    this.vInit = sampleEntry(V.createVideoInitSegment({ codec: lease.video.codec, codedWidth: lease.video.coded_width,
      codedHeight: lease.video.coded_height, description: vd }), lease.video.codec);
    this.vMime = 'video/mp4; codecs="' + lease.video.codec + '"';
    this.aInits = [];
    for (var i = 0; i < (lease.audio || []).length; i++) {
      var a = lease.audio[i];
      this.aInits.push({ mime: 'audio/mp4; codecs="' + a.codec + '"', init: V.createAudioInitSegment({
        codec: a.codec, sampleRate: a.sample_rate, numberOfChannels: a.number_of_channels, description: b64hex(a.description) }) });
    }
    this.newMediaSource();
    var self = this;
    this.timer = setInterval(function () { self.housekeep(); }, HOUSEKEEP_MS);
  }

  Player.prototype.video = function () { return this.opts.video ? this.opts.video() : null; };
  Player.prototype.currentTime = function () { var v = this.video(); return v && isFinite(v.currentTime) ? v.currentTime : 0; };
  /** Media seconds (element timeline) of a timestamp in us. */
  Player.prototype.mediaSeconds = function (ts) { return this.B === null || ts === null ? 0 : (ts - this.B) / 1e6; };
  /** Engine media time (us) of an element media time (s). */
  Player.prototype.engineTime = function (sec) { return this.B === null ? null : sec * 1e6 + this.B; };

  Player.prototype.newMediaSource = function () {
    var self = this;
    if (this.url) { try { root.URL.revokeObjectURL(this.url); } catch (e) { /* ignore */ } }
    if (this.vt) { this.vt.retired = true; this.vt.clearTimer(); }
    if (this.at) { this.at.retired = true; this.at.clearTimer(); }
    var ms = new root.MediaSource();
    this.ms = ms;
    this.url = root.URL.createObjectURL(ms);
    this.vt = new Track('video', this.vMime, this.vInit, this);
    this.at = null;
    var ai = this.aInits[this.audioIndex];
    if (ai) { this.at = new Track('audio', ai.mime, ai.init, this); }
    this.needKey = true; this.audioFloor = null; this.aTs = null; this.aNext = null; this.aq = [];
    ms.addEventListener('sourceopen', function () {
      if (self.ms !== ms || self.closed) { return; }
      try {
        self.vt.attach(ms);
        if (self.at) { self.at.attach(ms); }
        try { ms.duration = Infinity; } catch (e) { /* live */ }
        if (self.onOpen) { self.onOpen(); }
      } catch (e2) { self.fail('connect', 'sourcebuffer: ' + (e2 && e2.message)); }
    });
    this.mediaSourceId = (this.mediaSourceId || 0) + 1;
  };
  Object.defineProperty(Player.prototype, 'mediaSource', { get: function () { return this.ms; } });

  Player.prototype.counts = function () { return { soft: this.softTotal, hard: this.hardTotal, last: this.lastCause }; };

  /**
   * What the player sees right now, for a failure report: video frames received from the transport and appended,
   * the element's playhead, ready state, buffered ranges ahead of it, the pending queues, the resets and the last
   * cause. Short keys, numbers only (bounded: at most 3 ranges).
   */
  Player.prototype.snapshot = function () {
    var v = this.video();
    var out = { vin: this.vIn || 0, vapp: this.vApp || 0, ain: this.aIn || 0, soft: this.softTotal, hard: this.hardTotal };
    try {
      if (v) {
        out.ct = Math.round(v.currentTime * 100) / 100;
        out.rs = v.readyState;
        out.pz = v.paused ? 1 : 0;
        if (v.error) { out.err = v.error.code; }
        var q = typeof v.getVideoPlaybackQuality === 'function' ? v.getVideoPlaybackQuality() : null;
        if (q) { out.dec = q.totalVideoFrames; out.drop = q.droppedVideoFrames; }
      }
      var sb = this.vt && this.vt.sb;
      if (sb) {
        var r = [];
        for (var i = 0; i < sb.buffered.length && r.length < 3; i++) {
          r.push(Math.round(sb.buffered.start(i) * 100) / 100 + '-' + Math.round(sb.buffered.end(i) * 100) / 100);
        }
        out.vb = r.join(',');
      }
      out.vq = this.vt ? this.vt.queue.length : 0;
      out.ms = this.ms ? this.ms.readyState : '';
    } catch (e) { out.x = 1; }
    return out;
  };

  function budget(list, limit, ms) {
    var t = now();
    list.push(t);
    while (list.length && t - list[0] > 60000) { list.shift(); }
    return list.length > limit;
  }

  Player.prototype.fail = function (stage, detail) {
    if (this.failed || this.closed) { return; }
    this.failed = true;
    info('moq failed:', stage, detail);
    if (this.opts.onFail) { this.opts.onFail(stage, detail); }
  };

  /** Soft reset: drop pending fragments of both tracks and resume at the next video keyframe. */
  Player.prototype.soft = function (cause) {
    if (this.closed || this.failed) { return; }
    this.softTotal += 1; this.lastCause = cause;
    info('moq soft reset:', cause);
    this.vt.dropPending(); if (this.at) { this.at.dropPending(); }
    this.needKey = true; this.audioFloor = null; this.aNext = null; this.aq = [];
    if (this.opts.onSoft) { this.opts.onSoft(cause); }
    if (budget(this.soft_n, 10)) { this.fail('stall', 'more than 10 soft resets in 60 s'); }
  };

  /** Hard reset: a new MediaSource, loaded by CAF again (ladder.js); the session is kept. */
  Player.prototype.hard = function (cause) {
    if (this.closed || this.failed) { return; }
    this.hardTotal += 1; this.lastCause = cause;
    info('moq hard reset:', cause);
    if (budget(this.hard_n, 3)) { this.fail('stall', 'more than 3 hard resets in 60 s'); return; }
    var ms = this.ms;
    this.newMediaSource();
    // The old MediaSource is released without endOfStream: that would end the item CAF is still replacing.
    try { void ms; } catch (e) { /* ignore */ }
    if (this.opts.onHard) { this.opts.onHard(cause); }
  };

  Player.prototype.onFrame = function (s, kind, ts, data, key) {
    if (this.closed || this.failed) { return; }
    if (kind === 'video') { this.vIn = (this.vIn || 0) + 1; } else { this.aIn = (this.aIn || 0) + 1; }
    if (s !== this.active) {
      if (s === this.successor) { this.holdFrame(s, kind, ts, data, key); }
      return;
    }
    // Right after a handover the new session still delivers frames the old one already appended (the same track,
    // read in lockstep): those are duplicates, not a reordered stream.
    if (kind === 'video' && s.dupThrough !== undefined) {
      if (ts <= s.dupThrough) { return; }
      s.dupThrough = undefined;
    }
    this.accept(kind, ts, data, key);
    this.checkSwitch(kind, ts);
  };

  Player.prototype.accept = function (kind, ts, data, key) {
    var V = root.MoqVendor;
    if (kind === 'video') {
      if (this.needKey) {
        if (!key) { return; }
        this.needKey = false;
        if (this.B === null) { this.B = ts; }
        this.audioFloor = ts - 21334;     // audio older than the keyframe minus one AAC frame is dropped
        this.vt.lastDur = 33300;
        this.lastVTs = null;
      }
      if (key && this.vt.sb === null && this.vt.queue.length && ts > this.lastVTs) {
        // The element has not opened the MediaSource yet: start it at this keyframe instead of an old one.
        this.vt.dropPending(); if (this.at) { this.at.dropPending(); }
        this.aq = []; this.aTs = null; this.aNext = null; this.audioFloor = ts - 21334;
      }
      if (this.lastVTs !== null && ts <= this.lastVTs) { this.soft('video frame out of order'); return; }
      // The sample's duration is a hair under the spacing of the previous pair (frame spacing alternates 33366/33367 us):
      // a duration that overruns the next frame's start makes the browser evict the frame it overlaps.
      var dur = this.lastVTs !== null ? Math.min(200000, Math.max(1000, ts - this.lastVTs - 2)) : this.vt.lastDur;
      this.vt.lastDur = dur;
      this.lastVTs = ts;
      this.vApp = (this.vApp || 0) + 1;
      var frag = V.encodeDataSegment({ kind: 'video', data: data, timestamp: ts - this.B, duration: dur, keyframe: !!key, sequence: ++this.seq });
      this.vt.push(frag, ts);
      if (!this.ready && this.vt.sb === null) { this.markReady(); }
      else if (!this.ready) { this.markReady(); }
    } else if (this.at) {
      if (this.needKey || this.audioFloor === null || ts < this.audioFloor || this.B === null) { return; }
      // The audio groups travel on independent QUIC streams and can overtake each other: frames wait in a reorder
      // window of AUDIO_REORDER_US (at most about 10 frames) and are laid down in timestamp order. A frame older than
      // one already laid down is dropped.
      if (this.aTs !== null && ts <= this.aTs) { return; }
      var q = this.aq;
      var k = q.length;
      while (k > 0 && q[k - 1].ts > ts) { k -= 1; }
      if (k > 0 && q[k - 1].ts === ts) { return; }
      q.splice(k, 0, { ts: ts, data: data });
      var newest = q[q.length - 1].ts;
      while (q.length && (q[0].ts <= newest - AUDIO_REORDER_US || q.length > 24)) { this.layAudio(q.shift()); }
    }
  };

  /** Put one audio frame on the gapless timeline: back to back, one AAC frame each (see AUDIO_REANCHOR_US). */
  Player.prototype.layAudio = function (f) {
    var V = root.MoqVendor;
    this.aTs = f.ts;
    var rate = (this.lease.audio[this.audioIndex] && this.lease.audio[this.audioIndex].sample_rate) || 48000;
    var step = 1024 * 1e6 / rate;
    if (this.aNext === null || Math.abs(f.ts - this.aNext) > AUDIO_REANCHOR_US) { this.aNext = f.ts; }
    var start = Math.floor(this.aNext);
    this.aNext += step;
    this.at.push(V.encodeDataSegment({ kind: 'audio', data: f.data, timestamp: Math.max(0, start - this.B), duration: Math.floor(this.aNext) - start, keyframe: true, sequence: ++this.seq }), start);
  };

  Player.prototype.markReady = function () {
    if (this.ready) { return; }
    this.ready = true;
    if (this.opts.onReady) { this.opts.onReady(); }
  };

  // -------- session management: open, renew (make-before-break), unexpected close

  Player.prototype.connect = function (lease, cb, asSuccessor) {
    var self = this;
    var s = new Session(this, lease, ++this.sid);
    this.sessions.push(s);
    s.open(function (err) {
      if (err) { self.dropSession(s); cb(err); return; }
      if (self.closed) { s.close(); return; }
      if (asSuccessor) { self.successor = s; } else { self.active = s; }
      try { s.subscribe(); } catch (e) { s.close(); cb('subscribe: ' + (e && e.message)); return; }
      cb(null);
    });
  };

  Player.prototype.start = function () {
    var self = this;
    this.connect(this.lease, function (err) { if (err) { self.fail('connect', err); } }, false);
  };

  /** A new lease: open a second session and hand over at its first video keyframe (no gap, no repeat). */
  Player.prototype.renew = function (lease, cb) {
    var self = this;
    if (this.closed || this.failed) { cb && cb('closed'); return; }
    if (this.successor) { this.successor.close(); this.successor = null; }
    this.connect(lease, function (err) { if (err) { cb && cb(err); } else { cb && cb(null); } }, true);
    setTimeout(function () {
      if (self.successor && !self.successor.activated && !self.closed) { /* handover still pending: the old session runs on */ }
    }, 0);
  };

  /** The active session ended (a take that ended the lease, the lease's expiry): continue on a new lease; a gap. */
  Player.prototype.adopt = function (lease, cb) {
    var self = this;
    if (this.closed || this.failed) { cb && cb('closed'); return; }
    var old = this.active;
    this.active = null;
    if (old) { old.close(); var i = this.sessions.indexOf(old); if (i >= 0) { this.sessions.splice(i, 1); } }
    if (this.successor) { this.successor.close(); this.successor = null; }
    this.needKey = true; this.audioFloor = null; this.aNext = null; this.aq = []; this.lastVTs = null; this.lease = lease;
    this.vt.dropPending(); if (this.at) { this.at.dropPending(); }
    this.connect(lease, function (err) { cb && cb(err); if (err) { self.fail('connect', err); } }, false);
  };

  /** Close a session that is not the active one and forget it. */
  Player.prototype.dropSession = function (s) {
    if (this.successor === s) { this.successor = null; }
    var i = this.sessions.indexOf(s);
    if (i >= 0) { this.sessions.splice(i, 1); }
    s.held = []; s.heldBytes = 0;
    s.close();
  };

  Player.prototype.holdFrame = function (s, kind, ts, data, key) {
    // A successor's frames wait until the old session has played past its own cutover keyframe (one that starts
    // after everything already appended): older ones are of no use.
    // Both sessions read the same published track, so they run in lockstep: the successor's keyframe usually arrives
    // after the old session already appended that very frame. Its chain from that keyframe is byte-identical to what
    // was appended, so it can take over right after lastVTs; waiting for a keyframe strictly above lastVTs never ends
    // while the old session keeps winning the race, and the old lease then expires under the player.
    if (kind === 'video' && key && s.cutover === undefined) { s.cutover = this.lastVTs !== null && ts <= this.lastVTs ? this.lastVTs : ts; s.firstKeyTs = ts; }
    if (this.lastVTs !== null && ts <= this.lastVTs && kind === 'video') { if (s.cutover !== undefined) { this.checkSwitch(null, null); } return; }
    if (s.firstKeyTs === null) {
      if (kind !== 'video' || !key) { return; }
    }
    if (s.cutover === undefined) { return; }
    s.held.push({ kind: kind, ts: ts, data: data, key: key });
    s.heldBytes += data.length;
    if (s.held.length > MAX_PENDING_FRAGMENTS * 2 || s.heldBytes > MAX_PENDING_BYTES) { this.dropSession(s); return; }
    this.checkSwitch(null, null);
  };

  /** Hand over at the successor's cutover keyframe once the old session has reached it: each timestamp is admitted from one session only. */
  Player.prototype.checkSwitch = function () {
    var s = this.successor;
    if (!s || s.cutover === undefined) { return; }
    // An old session that never appended video has nothing to finish: the successor takes over at its keyframe.
    if (this.lastVTs !== null && this.lastVTs < s.cutover - 100000) { return; }
    var old = this.active;
    this.active = s; this.successor = null; s.activated = true;
    var held = s.held; s.held = []; s.heldBytes = 0;
    // The old session appended up to lastVTs; the successor continues from its first keyframe above it.
    var floor = this.lastVTs;
    if (floor !== null) { s.dupThrough = floor; }
    for (var i = 0; i < held.length; i++) {
      if (held[i].kind === 'video' && floor !== null && held[i].ts <= floor) { continue; }
      if (held[i].kind === 'audio' && held[i].ts <= (this.aTs || 0)) { continue; }
      this.accept(held[i].kind, held[i].ts, held[i].data, held[i].key);
    }
    if (old) { var o = old; this.dropSession(o); }
    info('moq session handed over');
  };

  Player.prototype.sessionClosed = function (s, err) {
    if (this.closed || this.failed) { return; }
    if (s === this.successor) { this.dropSession(s); return; }
    if (s !== this.active) { return; }
    if (this.opts.onClosed) { this.opts.onClosed(s, err); }
  };

  Player.prototype.switchSessionAudio = function (sx, idx) {
    // Successor frames wait for handover. Keep its video, but discard old-codec audio before
    // changing subscriptions so checkSwitch cannot append it after the new init segment.
    if (sx.held && sx.held.length) {
      var keep = []; var bytes = 0;
      for (var i = 0; i < sx.held.length; i++) {
        if (sx.held[i].kind !== 'audio') { keep.push(sx.held[i]); bytes += sx.held[i].data.length; }
      }
      sx.held = keep; sx.heldBytes = bytes;
    }
    sx.lease.audio = this.lease.audio; sx.setAudio(idx);
  };

  Player.prototype.setAudio = function (idx) {
    if (!this.lease.audio || idx < 0 || idx >= this.lease.audio.length || idx === this.audioIndex) { return false; }
    var ai = this.aInits[idx];
    var at = this.at;
    // The old track's frames still in the reorder window are laid down first, at the OLD track's sample rate: its
    // audio stays contiguous up to the switch. aTs and aNext are kept, so the new track continues the same gapless
    // timeline right after them (its frames at or before aTs are already covered and dropped; a later start is laid
    // back to back, see layAudio).
    while (at && this.aq.length) { this.layAudio(this.aq.shift()); }
    this.audioIndex = idx;
    if (at && at.sb) {
      // Same MediaSource, same SourceBuffer: the new track's init segment after the queued old audio, then its
      // media. A SourceBuffer is never removed or added while playing: a cut, never a reload.
      if (!at.reinit(ai.init, ai.mime)) {
        // Keep the requested track selection across the hard reset. The reset recreates the
        // buffer with this.audioIndex; switch live sessions before returning so they refill it.
        this.aq = [];
        var fallbackSessions = this.sessions;
        for (var fi = 0; fi < fallbackSessions.length; fi++) {
          var fs = fallbackSessions[fi];
          if (fs.closed) { continue; }
          this.switchSessionAudio(fs, idx);
        }
        this.hard('audio switch: codec change without changeType'); return true;
      }
    } else if (at) {
      // Not attached yet (before sourceopen): nothing was appended; the attach uses the new init.
      at.dropPending(); at.init = ai.init; at.mime = ai.mime;
      this.aTs = null; this.aNext = null;
    }
    this.aq = [];
    var sessions = this.sessions;
    for (var i = 0; i < sessions.length; i++) {
      var sx = sessions[i];
      if (sx.closed) { continue; }
      this.switchSessionAudio(sx, idx);
    }
    return true;
  };

  // -------- the element: back buffer, playhead, ceilings

  Player.prototype.afterUpdate = function (track) {
    var v = this.video();
    if (!v || !track.sb) { return; }
    try {
      if (track.kind === 'video' && track.sb.buffered.length && v.currentTime < track.sb.buffered.start(0) - 0.001) {
        v.currentTime = track.sb.buffered.start(0);   // a new MediaSource starts at B-relative time, not at 0
      }
    } catch (e) { /* not ready */ }
  };

  Player.prototype.housekeep = function () {
    if (this.closed || this.failed) { return; }
    var v = this.video();
    if (!v) { return; }
    var ct = this.currentTime();
    this.vt.trim(ct); if (this.at) { this.at.trim(ct); }
    var retained = this.vt.retained + (this.at ? this.at.retained : 0);
    if (retained > MAX_RETAINED_BYTES) { this.hard('retained bytes ' + retained); return; }
    var sb = this.vt.sb;
    if (!sb) { return; }
    var end = null; var start = null;
    try { for (var i = 0; i < sb.buffered.length; i++) { if (ct >= sb.buffered.start(i) - 0.5 && ct <= sb.buffered.end(i) + 0.01) { start = sb.buffered.start(i); end = sb.buffered.end(i); } } } catch (e) { end = null; }
    // The playhead inside a hole of the video buffer (a skipped group's tail): the audio clock carries it across
    // while the video renderer starves and does not recover. Jump to the data.
    if (end !== null && ct < start - 0.001 && this.joined) { try { v.currentTime = start; } catch (e8) { /* ignore */ } return; }
    if (end === null) {
      try { for (var h = 0; h < sb.buffered.length; h++) { if (sb.buffered.start(h) > ct) { v.currentTime = sb.buffered.start(h); break; } } } catch (e6) { /* ignore */ }
      return;
    }
    var ahead = end - ct;
    if (v.readyState < 3 && sb.buffered.length > 1) {   // starving before a later range (a dropped window): jump the gap
      try {
        var last = sb.buffered.length - 1;
        if (sb.buffered.start(last) > end && sb.buffered.end(last) - sb.buffered.start(last) > 0.25 && this.starve++ >= 1) { this.starve = 0; v.currentTime = sb.buffered.start(last); return; }
      } catch (e7) { /* ignore */ }
    } else { this.starve = 0; }
    if (ahead < 0.05) {      // a gap (a soft reset, a new lease): data in a later range, jump to it
      try { for (var g = 0; g < sb.buffered.length; g++) { if (sb.buffered.start(g) > ct + 0.02) { v.currentTime = sb.buffered.start(g); break; } } } catch (e5) { /* ignore */ }
    }
    if (ahead > AHEAD_HARD_S) { this.hard('buffered ahead ' + ahead.toFixed(2) + ' s'); return; }
    if (ahead > AHEAD_JUMP_S || (!this.joined && ahead > 0.6)) {
      this.joined = true;
      try { v.currentTime = Math.max(0, end - TARGET_S); } catch (e2) { /* ignore */ }
    } else if (ahead > CATCH_UP_S) { try { v.playbackRate = 1.03; } catch (e3) { /* ignore */ } }
    else if (v.playbackRate !== 1) { try { v.playbackRate = 1; } catch (e4) { /* ignore */ } }
    if (ahead > 0.05) { this.joined = true; }
  };

  Player.prototype.close = function () {
    if (this.closed) { return; }
    this.closed = true;
    clearInterval(this.timer);
    for (var i = 0; i < this.sessions.length; i++) { this.sessions[i].close(); }
    this.sessions = [];
    try { this.vt.clearTimer(); if (this.at) { this.at.clearTimer(); } } catch (e) { /* ignore */ }
    var ms = this.ms; var url = this.url;
    // The element still holds the URL until CAF unloads it: revoke after a moment.
    setTimeout(function () { try { root.URL.revokeObjectURL(url); } catch (e2) { /* ignore */ } void ms; }, 2000);
  };

  root.ConspectMoq = {
    open: function (lease, opts) { var p = new Player(lease, opts); p.start(); return p; },
    Player: Player,
    Track: Track,
    Session: Session,
    sampleEntry: sampleEntry
  };
}(this));
