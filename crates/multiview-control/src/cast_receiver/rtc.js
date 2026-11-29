/*
 * Conspect Cast receiver: WebRTC rung player (ADR-0114 slice 5). Plain script, ES5 syntax only. Loaded on demand by
 * ladder.js after the engine named `webrtc`.
 *
 * WHEP: one RTCPeerConnection (receive-only video + audio), the SDP offer posted to /cast/<token>/whep, the answer
 * applied; DELETE on close. CAF has no call that takes a MediaStream, so (as ADR-0114 decision 3 pins) a `src`
 * property is defined on the ONE media element instance: when CAF assigns the placeholder URL ladder.js put in its
 * LOAD, the setter assigns srcObject instead; when CAF removes `src`, srcObject is cleared. If, 1 s after the LOAD,
 * the element has no srcObject (or CAF loaded the placeholder itself) ladder.js ends the attempt with stage `hook`.
 * Audio is one Opus track (the engine encodes the program once per cast output). jitterBufferTarget is set to 0 where
 * the attribute exists. The frame watchdog and latency live in probe.js, never here; `wallUs` maps a presented frame's
 * RTP timestamp (requestVideoFrameCallback metadata) to engine wall time, unwrapped against the engine clock, and is
 * null (latency unavailable, no latency step-down) when the metadata has no rtpTimestamp.
 * API: ConspectRtc.open({base, whep, video: fn, placeholder, onTracks(), onFail(stage, detail), onClosed()}) ->
 * {hooked(), wallUs(md, presentUs, probe), close()}.
 */
(function (root) {
  'use strict';

  var LOG = '[conspect-cast]';
  var RTP_PERIOD = 4294967296;   // 2^32
  var OFFER_TIMEOUT_MS = 2500;

  function info() {
    var a = Array.prototype.slice.call(arguments).map(function (x) {
      return typeof x === 'string' ? x.replace(/ticket=[^&\s"']*/g, 'ticket=…').replace(/\/cast\/[A-Za-z0-9_-]{6}[A-Za-z0-9_-]*/g, '/cast/…').slice(0, 120) : x;
    });
    a.unshift(LOG);
    try { console.info.apply(console, a); } catch (e) { /* console missing */ }
  }

  /** The engine media time (us) of RTP time `r` (90 kHz): the congruent value nearest `expectedUs`. */
  function unwrap(r, expectedUs) {
    var us = r * 1e6 / 90000;
    var period = RTP_PERIOD * 1e6 / 90000;
    var k = Math.round((expectedUs - us) / period);
    return us + k * period;
  }

  function Rtc(opts) {
    var self = this;
    this.opts = opts; this.closed = false; this.pc = null; this.stream = null; this.url = null;
    this.el = null; this.hookInstalled = false; this.tracks = 0; this.told = false;
    this.pc = new root.RTCPeerConnection({ iceServers: [] });
    this.stream = new root.MediaStream();
    this.pc.addTransceiver('video', { direction: 'recvonly' });
    this.pc.addTransceiver('audio', { direction: 'recvonly' });
    this.pc.ontrack = function (e) {
      try { self.stream.addTrack(e.track); } catch (x) { /* ignore */ }
      try { if (e.receiver && 'jitterBufferTarget' in e.receiver) { e.receiver.jitterBufferTarget = 0; } } catch (y) { /* absent */ }
      self.tracks += 1;
      if (!self.told) { self.told = true; self.installHook(); if (opts.onTracks) { opts.onTracks(); } }
    };
    this.pc.onconnectionstatechange = function () {
      var s = self.pc && self.pc.connectionState;
      if (!self.closed && (s === 'failed' || s === 'closed' || s === 'disconnected')) {
        if (s === 'disconnected') { setTimeout(function () { if (!self.closed && self.pc && self.pc.connectionState === 'disconnected') { self.dead('disconnected'); } }, 2000); }
        else { self.dead(s); }
      }
    };
    this.negotiate();
  }

  Rtc.prototype.dead = function (why) {
    if (this.closed) { return; }
    if (this.opts.onClosed) { this.opts.onClosed(why); }
  };

  Rtc.prototype.negotiate = function () {
    var self = this;
    this.pc.createOffer().then(function (offer) { return self.pc.setLocalDescription(offer); }).then(function () {
      // Complete the candidates (host only, no STUN) so one POST carries everything; bounded.
      return new Promise(function (resolve) {
        if (self.pc.iceGatheringState === 'complete') { resolve(); return; }
        var t = setTimeout(resolve, 500);
        self.pc.onicegatheringstatechange = function () { if (self.pc.iceGatheringState === 'complete') { clearTimeout(t); resolve(); } };
      });
    }).then(function () {
      if (self.closed) { return; }
      var xhr = new XMLHttpRequest();
      xhr.open('POST', self.opts.base + self.opts.whep, true);
      xhr.setRequestHeader('Content-Type', 'application/sdp');
      xhr.timeout = OFFER_TIMEOUT_MS;
      xhr.onload = function () {
        if (self.closed) { return; }
        if (xhr.status !== 201 && xhr.status !== 200) { self.opts.onFail('connect', 'whep ' + xhr.status); return; }
        self.pc.setRemoteDescription({ type: 'answer', sdp: xhr.responseText }).then(null, function (e) {
          if (!self.closed) { self.opts.onFail('connect', 'answer refused'); }
        });
      };
      xhr.onerror = function () { if (!self.closed) { self.opts.onFail('connect', 'whep network'); } };
      xhr.ontimeout = xhr.onerror;
      xhr.send(self.pc.localDescription.sdp);
    }).then(null, function (e) { if (!self.closed) { self.opts.onFail('connect', 'offer failed'); } });
  };

  /** Define `src` on the element instance: the placeholder URL becomes srcObject (ADR decision 3). */
  Rtc.prototype.installHook = function () {
    var self = this;
    var el = this.opts.video();
    if (!el || this.hookInstalled) { return; }
    this.el = el;
    this.hookInstalled = true;
    var proto = root.HTMLMediaElement && root.HTMLMediaElement.prototype;
    var desc = proto ? Object.getOwnPropertyDescriptor(proto, 'src') : null;
    try {
      Object.defineProperty(el, 'src', {
        configurable: true,
        get: function () { return desc && desc.get ? desc.get.call(el) : ''; },
        set: function (v) {
          if (!self.closed && String(v) === self.opts.placeholder) {
            try { el.srcObject = self.stream; } catch (e) { /* ignore */ }
            self.nudge(el);
            return;
          }
          if (desc && desc.set) { desc.set.call(el, v); }
        }
      });
      var remove = el.removeAttribute;
      el.removeAttribute = function (name) {
        if (String(name).toLowerCase() === 'src' && el.srcObject === self.stream) { try { el.srcObject = null; } catch (e) { /* ignore */ } }
        return remove.apply(el, arguments);
      };
      this.undo = function () {
        try { delete el.src; delete el.removeAttribute; } catch (e) { /* ignore */ }
      };
    } catch (e2) { info('element hook not installed:', e2 && e2.message); }
  };

  /**
   * Measured in the harness: in about half the loads the element took the stream but stayed at readyState 0 although
   * RTP was decoded (CAF's own load() raced the assignment). If it has not woken within 800 ms, assign the stream
   * again and play, once more after another 800 ms.
   */
  Rtc.prototype.nudge = function (el) {
    var self = this;
    var tries = 0;
    (function check() {
      setTimeout(function () {
        if (self.closed || tries >= 2) { return; }
        if (el.srcObject === self.stream && el.readyState === 0) {
          tries += 1;
          try { el.srcObject = null; el.srcObject = self.stream; var p = el.play(); if (p && p.catch) { p.catch(function () { /* autoplay policy: CAF plays */ }); } } catch (e) { /* ignore */ }
          check();
        }
      }, 800);
    }());
  };

  Rtc.prototype.hooked = function () {
    var el = this.opts.video();
    if (!el || el.srcObject !== this.stream) { return false; }
    var cur = '';
    try { cur = String(el.currentSrc || ''); } catch (e) { cur = ''; }
    return cur !== this.opts.placeholder;
  };

  /** Engine wall time (us) of a presented frame from its RTP timestamp, or null (see the header). */
  Rtc.prototype.wallUs = function (md, presentUs, P) {
    if (!md || typeof md.rtpTimestamp !== 'number') { return null; }
    var expected = P.expectedEngineTimeUs(presentUs);
    if (expected === null) { return null; }
    return P.wallUsForEngineTime(unwrap(md.rtpTimestamp, expected));
  };

  Rtc.prototype.close = function () {
    if (this.closed) { return; }
    this.closed = true;
    try { if (this.undo) { this.undo(); } } catch (e) { /* ignore */ }
    try { if (this.el && this.el.srcObject === this.stream) { this.el.srcObject = null; } } catch (e1) { /* ignore */ }
    try { if (this.pc) { this.pc.close(); } } catch (e2) { /* ignore */ }
    try {
      var xhr = new XMLHttpRequest();
      xhr.open('DELETE', this.opts.base + this.opts.whep, true);
      xhr.timeout = 3000;
      xhr.send();
    } catch (e3) { /* the engine fences a dead session anyway */ }
  };

  root.ConspectRtc = {
    open: function (opts) { return new Rtc(opts); },
    unwrap: unwrap
  };
}(this));
