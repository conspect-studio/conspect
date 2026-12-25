//! A self-contained file → interleaved-`f32` audio decode primitive (the
//! `ffmpeg` feature).
//!
//! [`AudioFileDecoder`] composes the crate's existing safe wrappers — a
//! [`Demuxer`] feeding a [`StreamAudioDecoder`] whose frames are converted to
//! 32-bit-float planar at a caller-chosen sample rate and channel count by a
//! [`Resampler`] — and yields
//! **pure-Rust** [`AudioSamplesF32`] blocks: interleaved `f32` plus the rate,
//! channel count, and an input-time PTS in nanoseconds. **No libav type appears
//! in this module's public API**, so a pure-Rust crate (e.g. `multiview-audio`)
//! can drive a real decode without ever touching the binding or `unsafe`.
//!
//! ## Why this seam exists
//! The lower-level [`Resampler`] / [`StreamAudioDecoder`] operate on
//! `ffmpeg_next::frame::Audio`. Extracting samples from such a frame requires
//! reading its planes — knowledge that must live in the one crate allowed raw
//! libav access (CLAUDE.md §7). This module is that boundary: it owns the frame
//! and exposes only plain numbers.
//!
//! ## Timestamps are *input* time (invariants #1/#3)
//! [`AudioSamplesF32::pts_nanos`] is the source PTS rebased through the stream
//! time-base only — still input time. The engine rebases cross-source and the
//! output clock re-stamps from the tick counter; nothing here is fed to a muxer.
//!
//! ## Licensing
//! Decode uses whatever LGPL software decoder the linked `FFmpeg` provides for
//! the input codec; nothing here pulls a GPL encoder.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use ffmpeg::format::sample::Type as SampleType;
use ffmpeg::format::Sample;
use ffmpeg::util::frame::Audio;
use ffmpeg::ChannelLayout;
use ffmpeg_next as ffmpeg;

use multiview_core::time::MediaTime;

use crate::convert::MediaKind;
use crate::decode_stream::StreamAudioDecoder;
use crate::demux::{CancelToken, DemuxOptions, Demuxer, HttpHeaders};
use crate::error::{FfmpegError, Result};
use crate::resample::{ResampleSpec, Resampler};

/// How long one live read may block before the input counts as dead. Longer
/// than video's socket timeout because this also bounds a whole `av_read_frame`,
/// which on HLS spans the playlist wait plus a segment fetch (seen at 27 s on a
/// slow origin).
pub const LIVE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// One decoded + resampled audio block as pure interleaved `f32`.
///
/// Frame-major interleave: for stereo, `[l0, r0, l1, r1, …]`. The length is
/// always `frames * channels`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct AudioSamplesF32 {
    /// Interleaved 32-bit-float samples, length `frames * channels`.
    pub interleaved: Vec<f32>,
    /// Sample rate in Hz (the resample target).
    pub rate: u32,
    /// Channel count (the resample target).
    pub channels: u16,
    /// Presentation time on the internal nanosecond timeline (input time).
    pub pts_nanos: i64,
}

impl AudioSamplesF32 {
    /// Number of audio frames (samples per channel) in this block.
    #[must_use]
    pub fn frame_count(&self) -> usize {
        self.interleaved
            .len()
            .checked_div(usize::from(self.channels.max(1)))
            .unwrap_or(0)
    }
}

/// A file-backed audio decoder yielding interleaved-`f32` blocks resampled to a
/// fixed target rate and channel count.
///
/// `Send + !Sync`: it owns libav contexts (a [`Demuxer`], a
/// [`StreamAudioDecoder`], and a lazily-built [`Resampler`]) that must not be
/// shared across threads unsynchronized (CLAUDE.md §7).
#[allow(clippy::struct_excessive_bools)] // reason: independent decoder-state flags (finished/eof/live/pinned), not a state machine.
pub struct AudioFileDecoder {
    demuxer: Demuxer,
    decoder: StreamAudioDecoder,
    stream_index: usize,
    target_rate: u32,
    target_channels: u16,
    target_layout: ChannelLayout,
    /// Built from the first decoded frame (whose format/layout/rate are then
    /// known); rebuilt if a mid-stream source change is observed.
    resampler: Option<Resampler>,
    /// The source `(format, layout-channels, rate)` the current resampler was
    /// built for, used to detect a mid-stream change.
    source_spec: Option<(Sample, u16, u32)>,
    /// Set once the demuxer is drained and the decoder flushed.
    finished: bool,
    /// Pending input packets have all been sent; only draining remains.
    eof_sent: bool,
    /// The input is multi-program and the audio is pinned to one program: a
    /// move is followed only onto a stream of the same program.
    pinned_program: bool,
    /// Live inputs only: follow the audio onto a new stream when it moves, and
    /// report a connection that has lost its audio ([`FfmpegError::AudioStarved`]).
    live: bool,
    /// Consecutive packets read since the last packet of the selected stream.
    since_ours: u32,
    /// Per other audio stream within the current `since_ours` run: packets, the
    /// media time (ns) it has advanced by (small forward PTS steps only) and its
    /// latest PTS (ns).
    other_audio: Vec<(usize, u32, i64, i64)>,
    /// The packets of those streams, in arrival order, at most
    /// [`MAX_HELD_BYTES`]. A move is only certain seconds after it happened;
    /// the audio of those seconds is decoded once it is (#734).
    held: std::collections::VecDeque<crate::demux::ReadPacket>,
    held_bytes: usize,
    /// Audio streams there when the source opened: they may be other tracks, so
    /// a move to one takes [`VANISHED_AFTER_NS`].
    known: Vec<usize>,
    /// Audio streams heard in between ours: other tracks of the same feed. One
    /// can replace ours when it vanishes, but its past audio is not ours.
    beside: Vec<usize>,
    /// The held packets of the stream just moved to, still to be decoded.
    moved: std::collections::VecDeque<crate::demux::ReadPacket>,
    /// Media time (ns) elapsed on non-audio streams since the last audio
    /// packet, with the latest PTS per stream it was measured from.
    quiet_ns: i64,
    quiet_last: Vec<(usize, i64)>,
    /// Every non-audio packet cannot reset the selected-audio starvation clock.
    last_audio_packet: std::time::Instant,
}

/// A live audio stream that delivers no packet for this many reads while
/// another audio stream delivers [`SWITCH_AFTER`] has moved (an ad splice or
/// origin switch onto new PIDs).
const SWITCH_AFTER: u32 = 100;

/// Media time another audio stream must advance with none of ours before the
/// pinned stream counts as vanished. Packet counts alone are not enough: an HLS
/// master with several audio renditions delivers each in bursts (TWC flipped
/// 58-76 times per 3 h), and a flip is a re-open of the resampler/decoder.
const VANISHED_AFTER_NS: i64 = 10_000_000_000;

/// The same for a stream that was not there when the source opened nor heard
/// between our packets. It is not another track, so there is no burst to mistake
/// for a move. The video side decides after as long.
const MOVED_AFTER_NS: i64 = 4_000_000_000;

/// Most coded audio held while a move is not certain yet: well over
/// [`VANISHED_AFTER_NS`] of several streams at any usual rate.
const MAX_HELD_BYTES: usize = 2 * 1024 * 1024;

/// Stream time (other streams' packet PTS) with no audio on any stream before a
/// live input counts as having lost its audio. Measured in media time, not
/// wall time or packet count, so a slow origin or a low frame rate cannot
/// trigger it.
const STARVED_AFTER_NS: i64 = 30_000_000_000;

/// Bound selected-audio starvation even when continuing video has no usable
/// timestamps. The per-read I/O timeout alone resets on every video packet.
const STARVED_AFTER_WALL: std::time::Duration = std::time::Duration::from_secs(30);

/// The largest PTS step between two packets of one stream that still counts
/// as elapsed time (well over a frame at any rate; far under a splice).
const MAX_PTS_STEP_NS: i64 = 1_000_000_000;

/// `ticks` of `time_base` in nanoseconds.
fn nanos(ticks: i64, time_base: multiview_core::time::Rational) -> i64 {
    let ns = multiview_core::time::Rational::new(1, 1_000_000_000);
    multiview_core::time::rescale(ticks, time_base, ns)
}

fn audio_starved(media_ns: i64, elapsed: std::time::Duration) -> bool {
    media_ns >= STARVED_AFTER_NS || elapsed >= STARVED_AFTER_WALL
}

impl AudioFileDecoder {
    /// Open `path`, select its best audio stream, and prepare to decode it to
    /// interleaved `f32` at `target_rate` Hz / `target_channels` channels.
    ///
    /// # Errors
    /// * [`FfmpegError::OpenInput`] — the container could not be opened/probed.
    /// * [`FfmpegError::StreamNotFound`] — no audio stream is present.
    /// * [`FfmpegError::OpenDecoder`] — a decoder could not be built.
    /// * [`FfmpegError::FrameMismatch`] — `target_channels` is zero, or the
    ///   stream parameters could not be resolved.
    pub fn open(path: &Path, target_rate: u32, target_channels: u16) -> Result<Self> {
        Self::from_demuxer(Demuxer::open(path)?, target_rate, target_channels)
    }

    /// Open a player clip's audio with the same cancellable, deadline-bound
    /// demux ownership as its video. The caller checks its generation between
    /// decoded blocks; the token aborts libav reads that poll the callback.
    ///
    /// # Errors
    ///
    /// As [`Self::open`], plus cancellation and per-read timeout.
    pub fn open_cancellable(
        path: &Path,
        target_rate: u32,
        target_channels: u16,
        options: &DemuxOptions,
        token: CancelToken,
    ) -> Result<Self> {
        Self::from_demuxer(
            Demuxer::open_cancellable(path, options, token)?,
            target_rate,
            target_channels,
        )
    }

    /// Disarm the load generation before this context becomes a committed
    /// audio source. The source remains stop- and deadline-interruptible.
    pub fn disarm_cancel(&self) {
        self.demuxer.disarm_cancel();
    }

    /// [`open`](Self::open) for a live network source: a stalled open or read
    /// aborts with [`FfmpegError::ReadTimeout`] within [`LIVE_READ_TIMEOUT`]
    /// instead of hanging the caller, and an `.m3u8` input also gets the video
    /// ingest's HLS options (`seg_max_retry`, `strict`, `protocol_whitelist`,
    /// `extension_picky=0` for extensionless segment URLs).
    ///
    /// # Errors
    /// As [`open`](Self::open), plus [`FfmpegError::ReadTimeout`].
    pub fn open_live(path: &Path, target_rate: u32, target_channels: u16) -> Result<Self> {
        Self::open_live_with_headers(path, target_rate, target_channels, &HttpHeaders::default())
    }

    /// [`open_live`](Self::open_live) sending operator HTTP `headers` on every
    /// request libav makes for the input.
    ///
    /// # Errors
    /// As [`open_live`](Self::open_live).
    pub fn open_live_with_headers(
        path: &Path,
        target_rate: u32,
        target_channels: u16,
        headers: &HttpHeaders,
    ) -> Result<Self> {
        let options = Self::live_demux_options(path, headers);
        let mut decoder = Self::from_demuxer(
            Demuxer::open_with_interrupt(path, &options)?,
            target_rate,
            target_channels,
        )?;
        decoder.live = true;
        Ok(decoder)
    }

    /// [`open_live_with_headers`](Self::open_live_with_headers) for a reader that
    /// can be told to stop: raising `stop` aborts the open or a blocked read at
    /// once instead of after [`LIVE_READ_TIMEOUT`].
    ///
    /// # Errors
    /// As [`open_live_with_headers`](Self::open_live_with_headers), plus
    /// [`FfmpegError::Cancelled`].
    pub fn open_live_stoppable(
        path: &Path,
        target_rate: u32,
        target_channels: u16,
        headers: &HttpHeaders,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        let options = Self::live_demux_options(path, headers);
        let token = CancelToken::new(Arc::default(), 0, stop);
        let mut decoder =
            Self::open_cancellable(path, target_rate, target_channels, &options, token)?;
        decoder.live = true;
        Ok(decoder)
    }

    fn live_demux_options(path: &Path, headers: &HttpHeaders) -> DemuxOptions {
        let is_hls = path
            .to_string_lossy()
            .split(['?', '#'])
            .next()
            .is_some_and(|base| base.to_ascii_lowercase().ends_with(".m3u8"));
        let mut options = DemuxOptions::new()
            .with_rw_timeout(LIVE_READ_TIMEOUT)
            .with_http_headers(headers.clone());
        if is_hls {
            options = options.with_options(&[
                // Replaces `LIVE_READ_TIMEOUT` as the limit for one request that
                // gets no data. That one still ends the whole read, so it leaves
                // time for about three attempts at a segment (#734).
                ("rw_timeout", "8000000"),
                ("strict", "normal"),
                ("seg_max_retry", "8"),
                ("protocol_whitelist", "file,http,https,tcp,tls,crypto,data"),
                // An audio-only rendition's segments can be extensionless
                // (CNN's CloudFront `/v1/segment/<id>/<n>`); libav's default
                // `extension_picky=1` rejects them ("is not in
                // allowed_segment_extensions") and the rail rides silence.
                // The scheme/protocol allowlist above still bounds what opens.
                ("extension_picky", "0"),
                // CNN HLS can fail when libav tries to reuse an HTTP connection across hosts.
                ("http_persistent", "0"),
            ]);
        }
        options
    }

    /// Select `demuxer`'s best audio stream and build the decoder.
    fn from_demuxer(demuxer: Demuxer, target_rate: u32, target_channels: u16) -> Result<Self> {
        if target_rate == 0 || target_channels == 0 {
            return Err(FfmpegError::FrameMismatch(
                "target rate and channel count must be non-zero",
            ));
        }
        // A multi-program input (an HLS master with one program per variant)
        // pins audio to the first program's audio stream: libav's "best" audio
        // stream can belong to any variant, and the other programs' audio
        // arrives in bursts that must never be mistaken for a move.
        let program_audio = demuxer.first_program_audio();
        let stream_index = program_audio
            // Single program with several audio streams (HLS audio renditions,
            // language / description tracks): libav's "best" pick can be any of
            // them. Pin the lowest-index audio stream, the playlist's default
            // order, so the choice is stable and never a later track.
            .or_else(|| {
                demuxer
                    .streams()
                    .into_iter()
                    .filter(|s| s.kind == MediaKind::Audio)
                    .map(|s| s.index)
                    .min()
            })
            .or_else(|| demuxer.best_stream(MediaKind::Audio))
            .ok_or(FfmpegError::StreamNotFound("audio"))?;
        let pinned_program = program_audio.is_some();

        // Read the chosen stream's parameters + time-base from the ALREADY-OPEN
        // demuxer. Re-opening the URL just for them (the old path) fails on
        // session-bound live playlists (an ad-insertion origin such as AWS
        // MediaTailor serves a variant URL once per session), leaving the source
        // silent; it also doubled every network open.
        let parameters = demuxer
            .stream_parameters(stream_index)
            .ok_or(FfmpegError::StreamNotFound("audio"))?;
        let time_base = demuxer
            .streams()
            .into_iter()
            .find(|s| s.index == stream_index)
            .map(|s| s.time_base)
            .ok_or(FfmpegError::StreamNotFound("audio"))?;
        let decoder = StreamAudioDecoder::new(parameters, time_base)?;

        let target_layout = ChannelLayout::default(i32::from(target_channels));
        let known = demuxer
            .streams()
            .into_iter()
            .filter(|s| s.kind == MediaKind::Audio)
            .map(|s| s.index)
            .collect();

        Ok(Self {
            demuxer,
            decoder,
            stream_index,
            pinned_program,
            target_rate,
            target_channels,
            target_layout,
            resampler: None,
            source_spec: None,
            finished: false,
            eof_sent: false,
            live: false,
            since_ours: 0,
            other_audio: Vec::new(),
            held: std::collections::VecDeque::new(),
            held_bytes: 0,
            known,
            beside: Vec::new(),
            moved: std::collections::VecDeque::new(),
            quiet_ns: 0,
            quiet_last: Vec::new(),
            last_audio_packet: std::time::Instant::now(),
        })
    }

    /// Read the next packet of the selected audio stream (live: following a
    /// move to another audio stream), or `None` at end-of-stream.
    fn next_audio_packet(&mut self) -> Result<Option<crate::demux::ReadPacket>> {
        if !self.live {
            return self.demuxer.read_packet_for(self.stream_index);
        }
        if let Some(pkt) = self.moved.pop_front() {
            return Ok(Some(pkt));
        }
        loop {
            let Some(pkt) = self.demuxer.read_packet()? else {
                return Ok(None);
            };
            if pkt.stream_index == self.stream_index {
                self.ours_arrived();
                return Ok(Some(pkt));
            }
            self.since_ours = self.since_ours.saturating_add(1);
            let stream = self
                .demuxer
                .streams()
                .into_iter()
                .find(|st| st.index == pkt.stream_index);
            // Another program's audio is a different variant, never a move of ours
            // (see `may_follow`); it is accounted like any non-audio packet, so a
            // vanished pinned stream still ends in `AudioStarved` and a reopen.
            let is_audio = stream
                .as_ref()
                .is_some_and(|st| st.kind == MediaKind::Audio)
                && self.may_follow(pkt.stream_index);
            if is_audio {
                self.quiet_ns = 0;
                self.quiet_last.clear();
                // A packet without a timestamp advances nothing (`None`).
                let ns = pkt
                    .pts()
                    .or_else(|| pkt.dts())
                    .zip(stream.as_ref())
                    .map(|(pts, st)| nanos(pts, st.time_base));
                let (count, span) = self.heard(pkt.stream_index, ns);
                let index = pkt.stream_index;
                self.hold(pkt);
                let after = if self.known.contains(&index) || self.beside.contains(&index) {
                    VANISHED_AFTER_NS
                } else {
                    MOVED_AFTER_NS
                };
                if count >= SWITCH_AFTER && span >= after && self.switch_to(index) {
                    self.last_audio_packet = std::time::Instant::now();
                    if let Some(first) = self.moved.pop_front() {
                        return Ok(Some(first));
                    }
                }
            } else if let (Some(st), Some(pts)) = (stream, pkt.pts()) {
                let ns = nanos(pts, st.time_base);
                // Count only small forward steps: a PTS jump (a splice, a
                // wrap, the next segment's offset) is not elapsed media time.
                match self
                    .quiet_last
                    .iter_mut()
                    .find(|(i, _)| *i == pkt.stream_index)
                {
                    Some((_, last)) => {
                        let step = ns.saturating_sub(*last);
                        if (0..=MAX_PTS_STEP_NS).contains(&step) {
                            self.quiet_ns = self.quiet_ns.saturating_add(step);
                        }
                        *last = ns;
                    }
                    None => self.quiet_last.push((pkt.stream_index, ns)),
                }
            }
            if audio_starved(self.quiet_ns, self.last_audio_packet.elapsed()) {
                return Err(FfmpegError::AudioStarved {
                    path: self.demuxer.source().to_owned(),
                    packets: self.since_ours,
                });
            }
        }
    }

    /// A packet of our stream arrived: it has not moved.
    fn ours_arrived(&mut self) {
        self.since_ours = 0;
        for (index, ..) in self.other_audio.drain(..) {
            if !self.beside.contains(&index) {
                self.beside.push(index);
            }
        }
        self.held.clear();
        self.held_bytes = 0;
        self.quiet_ns = 0;
        self.quiet_last.clear();
        self.last_audio_packet = std::time::Instant::now();
    }

    /// Count a packet at `ns` of audio stream `index`, not ours: its packets
    /// and media time since our last.
    fn heard(&mut self, index: usize, ns: Option<i64>) -> (u32, i64) {
        let Some((_, count, span, last)) = self.other_audio.iter_mut().find(|(i, ..)| *i == index)
        else {
            self.other_audio.push((index, 1, 0, ns.unwrap_or(0)));
            return (1, 0);
        };
        *count = count.saturating_add(1);
        if let Some(ns) = ns {
            let step = ns.saturating_sub(*last);
            if (0..=MAX_PTS_STEP_NS).contains(&step) {
                *span = span.saturating_add(step);
            }
            *last = ns;
        }
        (*count, *span)
    }

    /// Keep a packet of another audio stream, dropping the oldest over the
    /// bound. The newest always stays, so a move has a packet to start with.
    /// Of a track beside ours only the newest is kept.
    fn hold(&mut self, pkt: crate::demux::ReadPacket) {
        if self.beside.contains(&pkt.stream_index) {
            self.held
                .retain(|held| held.stream_index != pkt.stream_index);
            self.held_bytes = self.held.iter().map(crate::demux::ReadPacket::size).sum();
        }
        self.held_bytes = self.held_bytes.saturating_add(pkt.size());
        self.held.push_back(pkt);
        while self.held_bytes > MAX_HELD_BYTES && self.held.len() > 1 {
            if let Some(oldest) = self.held.pop_front() {
                self.held_bytes = self.held_bytes.saturating_sub(oldest.size());
            }
        }
    }

    /// Whether a move onto audio stream `index` may be followed. In a
    /// multi-program input another program's audio is a different variant, not
    /// a move: only a stream of the pinned stream's own program qualifies.
    fn may_follow(&self, index: usize) -> bool {
        // Only a stream of the same codec and language is the same audio: a
        // different language / audio-description track is a different variant.
        let streams = self.demuxer.streams();
        let ours = streams.iter().find(|s| s.index == self.stream_index);
        let theirs = streams.iter().find(|s| s.index == index);

        if let (Some(a), Some(b)) = (ours, theirs) {
            let lang = |l: &Option<String>| l.clone().filter(|l| l != "und");
            if a.codec_name != b.codec_name || lang(&a.language) != lang(&b.language) {
                return false;
            }
        }
        if !self.pinned_program {
            return true;
        }
        self.demuxer
            .program_stream_indices()
            .iter()
            .any(|p| p.contains(&self.stream_index) && p.contains(&index))
    }

    /// Move decoding onto audio stream `index`; `false` if it cannot be
    /// decoded (the caller keeps looking).
    fn switch_to(&mut self, index: usize) -> bool {
        let Some(parameters) = self.demuxer.stream_parameters(index) else {
            return false;
        };
        let Some(time_base) = self
            .demuxer
            .streams()
            .into_iter()
            .find(|st| st.index == index)
            .map(|st| st.time_base)
        else {
            return false;
        };
        let Ok(decoder) = StreamAudioDecoder::new(parameters, time_base) else {
            return false;
        };
        tracing::info!(
            from = self.stream_index,
            to = index,
            "live audio: audio moved to another stream; following it"
        );
        self.decoder = decoder;
        self.stream_index = index;
        self.resampler = None;
        self.source_spec = None;
        self.since_ours = 0;
        self.other_audio.clear();
        self.moved = std::mem::take(&mut self.held);
        self.moved.retain(|pkt| pkt.stream_index == index);
        self.held_bytes = 0;
        self.beside.clear();
        true
    }

    /// The target sample rate in Hz.
    #[must_use]
    pub fn rate(&self) -> u32 {
        self.target_rate
    }

    /// The target channel count.
    #[must_use]
    pub fn channels(&self) -> u16 {
        self.target_channels
    }

    /// Decode and resample the next available block, or `Ok(None)` at
    /// end-of-stream.
    ///
    /// Pumps coded packets into the decoder until a frame emerges (handling
    /// `EAGAIN`), then flushes at end-of-input. Each decoded frame is resampled
    /// to the target `FLTP`/rate/layout and interleaved to `f32`.
    ///
    /// # Errors
    /// * [`FfmpegError::Decode`] — a real libav decode error.
    /// * [`FfmpegError::Convert`] — libswresample failed.
    /// * [`FfmpegError::FrameMismatch`] — the resampled frame was not the
    ///   expected planar-`f32` shape.
    pub fn next_block(&mut self) -> Result<Option<AudioSamplesF32>> {
        loop {
            if self.finished {
                return Ok(None);
            }

            // Try to pull an already-buffered frame first.
            if let Some(frame) = self.decoder.receive_frame()? {
                return self.convert(frame.frame, frame.pts).map(Some);
            }

            if self.eof_sent {
                // Decoder fully drained after EOF.
                self.finished = true;
                return Ok(None);
            }

            // Need more input: feed the next packet for our stream, or signal
            // EOF when the demuxer is exhausted.
            if let Some(pkt) = self.next_audio_packet()? {
                self.decoder.send_packet(&pkt.packet)?;
            } else {
                self.decoder.send_eof()?;
                self.eof_sent = true;
            }
        }
    }

    /// Resample one decoded frame to the target FLTP/rate/layout and interleave
    /// it to `f32`.
    ///
    /// Takes the frame by value so it can normalize an unspecified-order channel
    /// layout in place (see [`normalize_layout`]) before the resampler sees it.
    fn convert(&mut self, mut decoded: Audio, pts: MediaTime) -> Result<AudioSamplesF32> {
        // Give the frame a concrete native layout if the demuxer left it
        // unspecified, so both the resampler's input definition and the frame
        // libswresample receives agree (else it errors "Input changed").
        let normalized = normalize_layout(decoded.channel_layout(), decoded.channels());
        decoded.set_channel_layout(normalized);

        self.ensure_resampler(&decoded)?;
        let resampler = self
            .resampler
            .as_mut()
            .ok_or(FfmpegError::FrameMismatch("resampler unexpectedly absent"))?;
        let converted = resampler.run(&decoded)?;
        let interleaved = interleave_fltp(&converted, self.target_channels)?;
        Ok(AudioSamplesF32 {
            interleaved,
            rate: self.target_rate,
            channels: self.target_channels,
            pts_nanos: pts.as_nanos(),
        })
    }

    /// Build (or rebuild on a source change) the resampler from a decoded
    /// frame's actual format/layout/rate to the fixed `FLTP` target.
    ///
    /// The frame's channel layout has already been normalized by
    /// [`Self::convert`].
    fn ensure_resampler(&mut self, decoded: &Audio) -> Result<()> {
        let src_format = decoded.format();
        let src_channels = decoded.channels();
        let src_rate = decoded.rate();
        let spec = (src_format, src_channels, src_rate);
        if self.source_spec == Some(spec) && self.resampler.is_some() {
            return Ok(());
        }

        let src_layout = normalize_layout(decoded.channel_layout(), src_channels);
        let src = ResampleSpec::new(src_format, src_layout, src_rate.max(1));
        let dst = ResampleSpec::new(
            Sample::F32(SampleType::Planar),
            self.target_layout,
            self.target_rate,
        );
        self.resampler = Some(Resampler::new(src, dst)?);
        self.source_spec = Some(spec);
        Ok(())
    }
}

/// Replace an unspecified-order channel layout with the default native layout
/// for `channels`, leaving a concrete layout untouched. Gives libswresample a
/// stable input definition for sources (WAV/PCM) that omit the layout.
fn normalize_layout(layout: ChannelLayout, channels: u16) -> ChannelLayout {
    if layout.is_empty() || layout.channels() <= 0 {
        ChannelLayout::default(i32::from(channels.max(1)))
    } else {
        layout
    }
}

/// Interleave a planar-`f32` (`FLTP`) audio frame into a single `Vec<f32>`,
/// frame-major. Validates the frame really is planar `f32` with the expected
/// channel count first, so the underlying plane access cannot trip libav's
/// out-of-bounds / wrong-type guards (no panic on the decode path, CLAUDE.md §7).
///
/// Crate-internal: shared with the packet-fed [`OpusDecoder`](crate::opus::OpusDecoder)
/// (ADR-T014 §5), which emits the same [`AudioSamplesF32`] block shape.
///
/// # Errors
/// Returns [`FfmpegError::FrameMismatch`] if the frame is not planar `f32` or
/// its plane count disagrees with `channels`.
pub(crate) fn interleave_fltp(frame: &Audio, channels: u16) -> Result<Vec<f32>> {
    if frame.format() != Sample::F32(SampleType::Planar) {
        return Err(FfmpegError::FrameMismatch(
            "resampled frame is not planar f32 (FLTP)",
        ));
    }
    let ch = usize::from(channels);
    // For planar audio `planes() == channels`; guard so each `plane()` index is
    // valid and the per-plane element type (`f32`) check inside libav passes.
    if frame.planes() != ch || ch == 0 {
        return Err(FfmpegError::FrameMismatch(
            "planar audio plane count does not match the channel count",
        ));
    }
    let samples = frame.samples();
    let mut out = vec![0.0f32; samples.saturating_mul(ch)];
    for c in 0..ch {
        let plane: &[f32] = frame.plane(c);
        for (i, &v) in plane.iter().enumerate().take(samples) {
            // dst index = i * ch + c, always < out.len() by construction.
            if let Some(slot) = out.get_mut(i.saturating_mul(ch).saturating_add(c)) {
                *slot = v;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod live_options_tests {
    use super::*;

    #[test]
    fn hls_live_options_disable_http_persistence() {
        let headers = HttpHeaders::default();
        let hls =
            AudioFileDecoder::live_demux_options(Path::new("live.m3u8?token=example"), &headers);
        assert!(hls.extra().contains(&("http_persistent", "0")));

        let non_hls = AudioFileDecoder::live_demux_options(Path::new("live.aac"), &headers);
        assert_eq!(non_hls.extra(), []);
    }
}

#[cfg(test)]
mod starvation_tests {
    use super::*;

    #[test]
    fn continuing_video_without_timestamps_cannot_extend_selected_audio_deadline() {
        assert!(!audio_starved(
            0,
            STARVED_AFTER_WALL
                .checked_sub(std::time::Duration::from_nanos(1))
                .unwrap()
        ));
        assert!(audio_starved(0, STARVED_AFTER_WALL));
        assert!(audio_starved(STARVED_AFTER_NS, std::time::Duration::ZERO));
    }
}

// `AudioFileDecoder` owns libav contexts that must not be shared across threads
// without synchronization; like the other decoders here it is `Send` (it may
// move to a decode thread) but intentionally `!Sync`. The wrapped
// `ffmpeg_next` contexts are already `Send` and not `Sync`.
