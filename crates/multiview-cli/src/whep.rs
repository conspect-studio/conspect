//! The engine-backed **live WHEP preview egress** provider (ADR-P006), gated
//! behind the cli `webrtc-native` feature.
//!
//! This wires the native `multiview_webrtc::whep_egress::WhepEgress` transport
//! (the single str0m owner, ADR-0048) into the control plane's
//! [`multiview_control::WhepProvider`] seam so a browser can WHEP-play a live
//! preview tap over real DTLS/SRTP, with audio, on all scopes:
//!
//! * **program** — sampled from the wait-free [`ProgramSlot`] the engine loop
//!   publishes the composited NV12 canvas into (a *pre-encode canvas approx*,
//!   ADR-P005), encoded with a real low-latency H.264 (preferred) or VP8 encoder;
//! * **input** — sampled from the per-source last-good [`TileStore`] the JPEG
//!   preview already reads; and
//! * **output** — the same sampling seam (a canvas-approx tap of the rendition's
//!   source frame); the real-encoded-bitstream fan-out tap is the ADR-P006 PRV-5b
//!   upgrade, not required for the live egress to function.
//!
//! Optional **Opus audio** rides the same seam when the offer negotiates it: a
//! shared program Opus rendition with independent receiver feeds.
//!
//! ## Isolation (invariant #10 — the cardinal preview rule)
//!
//! Every media source here **samples** a wait-free latest-frame slot / lock-free
//! store; it never blocks, paces, or back-pressures the engine. The encode +
//! egress run on separate threads joined only by bounded **drop-oldest**
//! `SampleFeed`s — a stalled or absent
//! browser merely loses the oldest samples and can never stall the program path
//! or other sessions. The driver never `.await`s a client.

use multiview_clocksys::SpawnAs as _;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use multiview_compositor::pipeline::Nv12Image;
use multiview_control::{WhepAnswer, WhepProvider, WhepReject, WhepScope};
use multiview_core::time::MediaTime;
use multiview_engine::{MonotonicTimeSource, TimeSource};
use multiview_ffmpeg::codec::VideoCodec;
use multiview_ffmpeg::encode::{VideoEncodeTarget, VideoEncoder};
use multiview_ffmpeg::encode_options::{
    preview_gop_frames, preview_h264_options, preview_vp8_options,
};
use multiview_preview::whep::transport::{
    sample_feed, EncodedSample, PreviewMediaSource, SampleFeed, SampleKind, SampleSink, SessionId,
    WhepTransport,
};
use multiview_preview::whep::PreviewCodec;
use multiview_webrtc::config::EndpointConfig;
use multiview_webrtc::transport::WebRtcEndpoint;
use multiview_webrtc::turn::TurnRelayDriver;
use multiview_webrtc::whep_egress::WhepEgress;

use crate::live_sources::SharedStores;
use crate::preview::ProgramSlot;

/// The preview egress frame rate cap (ADR-P006: ≤ 15 fps).
const PREVIEW_FPS: u32 = 15;
/// The longest-edge cap for the preview encode (ADR-P006: ≤ 1280).
const PREVIEW_LONGEST_EDGE: u32 = 1280;
/// The preview video bitrate budget (bits/sec).
const PREVIEW_BITRATE: usize = 1_500_000;
/// The 90 kHz video RTP clock tick per preview frame (90000 / 15).
const VIDEO_TS_STEP: u32 = 90_000 / PREVIEW_FPS;
/// The driver tick: ≤ preview cadence, so a session pumps at least per frame and
/// ICE/DTLS timers advance promptly.
const DRIVER_TICK: Duration = Duration::from_millis(20);
/// Default silence horizon for a connected preview viewer (see
/// `webrtc.preview_session_timeout`).
const DEFAULT_SILENCE_TIMEOUT: Duration = Duration::from_secs(8);

/// A slot is spent even if the source is empty or encoding fails. Production
/// has one pump; the clock is never advanced by a socket wake or packet count.
#[derive(Default)]
struct VideoClock {
    epoch: Option<Instant>,
    next: u128,
}

impl VideoClock {
    fn poll(&mut self, now: Instant) -> (Option<u32>, Instant) {
        const NS: u128 = 1_000_000_000;
        let epoch = *self.epoch.get_or_insert(now);
        let fps = u128::from(PREVIEW_FPS);
        let slot = now.saturating_duration_since(epoch).as_nanos() * fps / NS;
        let timestamp = (slot >= self.next).then(|| {
            self.next = slot + 1;
            let wrapped = (slot * u128::from(VIDEO_TS_STEP)) % (1_u128 << 32);
            u32::try_from(wrapped).unwrap_or_default()
        });
        // Use only the remaining fraction, not an accumulating rounded period.
        let deadline = (self.next * NS).div_ceil(fps);
        let remaining = deadline.saturating_sub(now.saturating_duration_since(epoch).as_nanos());
        (
            timestamp,
            now.checked_add(Duration::from_nanos(
                u64::try_from(remaining).unwrap_or(u64::MAX),
            ))
            .unwrap_or(now),
        )
    }
}

/// The mutable encode state behind [`PreviewVideoEncoder`]'s mutex.
#[derive(Default)]
struct PreviewEncodeState {
    encoder: Option<VideoEncoder>,
    /// The size `encoder` was opened at.
    encoder_dims: (u32, u32),
    fitter: FrameFitter,
}

/// Fits a native-size NV12 frame to the encoder's size (whole frame, no crop).
///
/// * At or under the cap (`image` already at `dst`) no scaler exists and the frame
///   is only repackaged — the common small-canvas case pays nothing for scaling.
/// * Otherwise one libswscale NV12→NV12 context is built per source geometry and
///   reused across frames; it is rebuilt only when the source or target geometry
///   changes (e.g. a layout change). Bilinear (not Lanczos, the wrapper default)
///   because this runs per rendition per tick on a shared box: it is a cheap two-tap
///   filter that still averages the 1.5–3× downscale (unlike point sampling or
///   fast-bilinear's aliasing), which is plenty for a ≤1.5 Mbit/s monitor.
/// * Colour is passed through untouched: source and destination are both NV12 with
///   libswscale's default (identical) range on both sides, so no range/matrix
///   conversion is implied and no RGB round trip happens.
///
/// A scaler fault yields `None` (best-effort preview), never a panic.
#[derive(Default)]
struct FrameFitter {
    scaler: Option<multiview_ffmpeg::Scaler>,
}

impl FrameFitter {
    fn fit(
        &mut self,
        image: &Nv12Image,
        dst: (u32, u32),
    ) -> Option<ffmpeg_next::util::frame::Video> {
        use ffmpeg_next::format::Pixel;
        use multiview_ffmpeg::ScaleSpec;
        let video = nv12_to_video(image).ok()?;
        if (image.width(), image.height()) == dst {
            self.scaler = None;
            return Some(video);
        }
        let src = ScaleSpec::new(Pixel::NV12, image.width(), image.height());
        let want = ScaleSpec::new(Pixel::NV12, dst.0, dst.1);
        let stale = self
            .scaler
            .as_ref()
            .is_none_or(|s| s.source() != src || s.destination() != want);
        if stale {
            self.scaler = multiview_ffmpeg::Scaler::with_flags(
                src,
                want,
                ffmpeg_next::software::scaling::Flags::BILINEAR,
            )
            .ok();
        }
        self.scaler.as_mut()?.run(&video).ok()
    }
}

/// A real preview video encoder (H.264 preferred, VP8 fallback) behind a mutex so
/// the `&self` `PreviewMediaSource` pump can drive its `&mut`-only libav context.
///
/// Lazily opened on the first frame (when the frame geometry is known), scaled to
/// the preview longest-edge cap and re-stamped on the 90 kHz RTP clock.
struct PreviewVideoEncoder {
    codec: PreviewCodec,
    inner: Mutex<PreviewEncodeState>,
    /// Whether the first emitted access unit (the keyframe) has been produced.
    first_done: AtomicBool,
    /// Set when the encoder failed to open: the session stays video-less
    /// instead of re-opening a libav encoder on every preview tick.
    open_failed: AtomicBool,
}

impl PreviewVideoEncoder {
    fn new(codec: PreviewCodec) -> Self {
        Self {
            codec,
            inner: Mutex::new(PreviewEncodeState::default()),
            first_done: AtomicBool::new(false),
            open_failed: AtomicBool::new(false),
        }
    }

    /// The scaled (longest-edge-capped, even) preview dimensions for `image`.
    ///
    /// Integer-only scaling (the workspace bans silent `as` conversions): scale
    /// each dimension by `PREVIEW_LONGEST_EDGE / longest` using `u64` math, then
    /// floor to an even value (NV12 chroma) with a floor of 2.
    fn target_dims(&self, image: &Nv12Image) -> (u32, u32) {
        let (w, h) = (image.width().max(2), image.height().max(2));
        Self::bounded_dims(w, h, self.codec == PreviewCodec::H264)
    }

    fn bounded_dims(w: u32, h: u32, h264: bool) -> (u32, u32) {
        let longest = w.max(h).max(2);
        let mut cap = longest.min(PREVIEW_LONGEST_EDGE) & !1;
        loop {
            let scale = |value: u32| {
                let scaled = u64::from(value).saturating_mul(u64::from(cap)) / u64::from(longest);
                u32::try_from(scaled).unwrap_or(2).max(2) & !1
            };
            let (width, height) = (scale(w), scale(h));
            // H.264 level 3.1 MaxFS=3600 macroblocks, including padded edges.
            if !h264 || width.div_ceil(16) * height.div_ceil(16) <= 3600 || cap <= 2 {
                return (width, height);
            }
            cap -= 2;
        }
    }

    /// Encode one NV12 frame into an [`EncodedSample`] (or `None` if the encoder
    /// buffered it). libav encoders do **not** scale: the frame handed to the
    /// encoder must already be at the encoder's configured size, so a frame larger
    /// than the preview cap is first scaled (whole frame, aspect preserved) to
    /// [`Self::target_dims`] by [`FrameFitter`]. Best-effort: an open, scale or
    /// encode fault yields `None` (preview never propagates a failure).
    ///
    /// Runs on the `whep-encode-pump` thread (`spawn_encode_pump` →
    /// `pump_media`), once per matching rendition per preview tick — never on
    /// the output-clock/frame thread.
    fn encode(&self, image: &Nv12Image, ts: u32) -> Option<EncodedSample> {
        let Ok(mut guard) = self.inner.lock() else {
            return None;
        };
        let state = &mut *guard;
        let dims = self.target_dims(image);
        if state.encoder.is_none() || state.encoder_dims != dims {
            // A failed open is sticky for these dimensions (never re-opened per
            // tick); a layout change to another size re-arms one attempt.
            if state.encoder.is_none()
                && state.encoder_dims == dims
                && self.open_failed.load(Ordering::Acquire)
            {
                return None;
            }
            // First frame, or the layout changed to a different capped size:
            // reopen at the new size (the new stream starts with a keyframe).
            state.encoder = self.open(dims);
            state.encoder_dims = dims;
            self.open_failed
                .store(state.encoder.is_none(), Ordering::Release);
            self.first_done.store(false, Ordering::Release);
        }
        let video = state.fitter.fit(image, dims)?;
        let encoder = state.encoder.as_mut()?;
        encoder.send_frame(&video).ok()?;
        let packet = encoder.receive_packet().ok()??;
        let data = packet.data()?;
        let first = !self.first_done.swap(true, Ordering::AcqRel);
        Some(EncodedSample {
            data: Arc::from(data),
            rtp_timestamp: ts,
            keyframe: first || packet.is_key(),
            kind: SampleKind::Video,
        })
    }

    /// Open the libav encoder for `image`'s (scaled) geometry with the fixed
    /// low-latency preview profile (zerolatency, B-frames off, repeat-headers,
    /// 2 s GOP — ADR-P006), choosing a runtime-resolved encoder.
    fn open(&self, (w, h): (u32, u32)) -> Option<VideoEncoder> {
        use ffmpeg_next::format::Pixel;
        use multiview_core::time::Rational;
        // The preview cadence as an exact rational (invariant #3: never float fps).
        let fps = Rational::new(i64::from(PREVIEW_FPS), 1);
        let (encoder_name, options) = match self.codec {
            PreviewCodec::H264 => {
                let name = preview_encoder(VideoCodec::H264)?;
                (name, preview_h264_options(name, fps))
            }
            PreviewCodec::Vp8 => {
                let name = preview_encoder(VideoCodec::Vp8)?;
                (name, preview_vp8_options(fps))
            }
            // A future preview codec with no encoder wired here yields no encoder
            // (the session was already rejected at negotiate if unsupported).
            _ => return None,
        };
        let target = VideoEncodeTarget {
            codec_name: encoder_name.to_owned(),
            width: w,
            height: h,
            format: Pixel::NV12,
            // The encoder time-base is the reciprocal of the cadence (1/fps).
            time_base: Rational::new(1, i64::from(PREVIEW_FPS)),
            bit_rate: PREVIEW_BITRATE,
            gop: preview_gop_frames(fps),
            cuda_device: None,
            color: None,
        };
        VideoEncoder::new_with_options(&target, &options).ok()
    }
}

/// One 48 kHz stereo rendition per provider, owned solely by the encode thread.
#[derive(Default)]
struct PreviewOpusEncoder {
    inner: Option<multiview_ffmpeg::OpusEncoder>,
    tried_open: bool,
    #[cfg(test)]
    opens: usize,
}

impl PreviewOpusEncoder {
    fn drain<'a>(
        &mut self,
        tap: &crate::preview::ProgramAudioSlot,
        sessions: impl IntoIterator<Item = &'a SlotMediaSource>,
    ) {
        self.drain_for(tap, sessions, |media| media.audio_return.is_none());
    }

    /// Drain `tap` into the sessions `hears` selects (the program tap's
    /// sessions, or one return's). One encoder per tap, shared by all of them.
    fn drain_for<'a>(
        &mut self,
        tap: &crate::preview::ProgramAudioSlot,
        sessions: impl IntoIterator<Item = &'a SlotMediaSource>,
        hears: impl Fn(&SlotMediaSource) -> bool,
    ) {
        let sinks: Vec<_> = sessions
            .into_iter()
            .filter(|media| hears(media))
            .filter_map(|media| media.audio_sink.as_ref())
            .collect();
        if sinks.is_empty() {
            // Never carry a partial frame through an observed idle interval.
            self.inner = None;
            self.tried_open = false;
        }
        // Snapshot the bound so continuous publication cannot starve video.
        for block in (0..tap.len()).map_while(|_| tap.pop()) {
            if sinks.is_empty() {
                continue;
            }
            for sample in self.encode(block.interleaved()) {
                for sink in &sinks {
                    let _ = sink.push(sample.clone());
                }
            }
        }
    }

    fn encode(&mut self, interleaved: &[f32]) -> Vec<EncodedSample> {
        if !self.tried_open {
            self.tried_open = true;
            self.inner = multiview_ffmpeg::OpusEncoder::new(96_000).ok();
            #[cfg(test)]
            if self.inner.is_some() {
                self.opens += 1;
            }
        }
        let Some(encoder) = self.inner.as_mut() else {
            return Vec::new();
        };
        if encoder.push_interleaved_f32(interleaved).is_err() {
            return Vec::new();
        }
        let mut out = Vec::new();
        while let Ok(Some(packet)) = encoder.receive_packet() {
            // The packet PTS is the running 48 kHz sample counter (RFC 7587 fixes
            // the Opus RTP clock at 48 kHz); narrow it to the wire u32 RTP stamp.
            let rtp_timestamp = packet
                .pts()
                .and_then(|p| u32::try_from(p & i64::from(u32::MAX)).ok())
                .unwrap_or(0);
            let owned = packet.to_owned_packet();
            let Some(data) = owned.data() else { continue };
            if data.is_empty() {
                continue;
            }
            out.push(EncodedSample {
                data: Arc::from(data),
                rtp_timestamp,
                keyframe: false, // audio is independently decodable (no gate).
                kind: SampleKind::Audio,
            });
        }
        out
    }
}

/// One lazily opened Opus encoder per mix-minus return (#1070), owned by the
/// encode thread. Each return's tap is always drained (bounded); its encoder
/// opens only while a session hears that return and closes when none does,
/// exactly as the program's. No return declared = no slot, no work.
#[derive(Default)]
struct ReturnOpusEncoders {
    encoders: Vec<(crate::preview::ProgramAudioSlot, PreviewOpusEncoder)>,
}

impl ReturnOpusEncoders {
    fn drain(&mut self, taps: &crate::preview::ReturnAudioTaps, sessions: &[&SlotMediaSource]) {
        let slots = taps.slots();
        // A new run publishes new slots: keep each encoder only while its slot
        // is still current (its sample counter belongs to that stream).
        if self.encoders.len() != slots.len()
            || !self
                .encoders
                .iter()
                .zip(&slots)
                .all(|((a, _), b)| a.same(b))
        {
            self.encoders = slots
                .into_iter()
                .map(|slot| (slot, PreviewOpusEncoder::default()))
                .collect();
        }
        for (slot, encoder) in &mut self.encoders {
            encoder.drain_for(slot, sessions.iter().copied(), |media| {
                media.audio_return.as_ref().is_some_and(|r| r.same(slot))
            });
        }
    }
}

/// A [`PreviewMediaSource`] that samples a wait-free NV12 latest-frame slot,
/// encodes each sampled frame with a real preview encoder, and pushes the encoded
/// sample into a bounded **drop-oldest** feed the transport drains.
///
/// The slot is the engine's program/preview slot (program scope) or a per-input
/// last-good store snapshot (input/output scope). Sampling is non-blocking and
/// drop-oldest at both ends — invariant #10.
struct SlotMediaSource {
    video: Arc<FocusVideo>,
    sink: SampleSink,
    feed: Mutex<Option<SampleFeed>>,
    codec: PreviewCodec,
    /// The consumer end of the Opus audio feed, handed to the transport exactly
    /// once. Present only when the session negotiated Opus AND this scope has a
    /// program-audio source wired (ADR-P006: a feed that can never be fed is never
    /// held). `None` ⇒ the session is video-only.
    audio: Mutex<Option<SampleFeed>>,
    /// Independent bounded receiver queue; no session owns program PCM or a codec.
    audio_sink: Option<SampleSink>,
    /// The mix-minus return this session hears instead of the program
    /// (#1070): an `Output(id)` whose output declares `exclude`. `None` =
    /// the program tap.
    audio_return: Option<crate::preview::ProgramAudioSlot>,
}

/// How a [`SlotMediaSource`] reads its latest NV12 frame — wait-free for every
/// scope (a slot load or a lock-free store read).
enum SlotReader {
    /// The program/preview slot the engine loop publishes the composited canvas
    /// into (program scope).
    Program(ProgramSlot),
    /// A per-input last-good store, read at the current wall-clock instant
    /// (input/output scope).
    Input {
        stores: SharedStores,
        id: String,
        clock: MonotonicTimeSource,
    },
    /// Generation-fenced whole-system wall. A changed layout ends this focus.
    Wall {
        slot: crate::preview::WallPictureSlot,
        generation: u64,
    },
}

impl SlotReader {
    /// Load the latest NV12 frame, or `None` if none is available yet.
    fn load(&self) -> Option<Arc<Nv12Image>> {
        match self {
            Self::Program(slot) => slot.load(),
            Self::Wall { slot, generation } => slot
                .load()
                .filter(|picture| picture.generation == *generation)
                .map(|picture| Arc::clone(&picture.image)),
            Self::Input { stores, id, clock } => {
                let stores = stores.load();
                let store = stores.get(id)?;
                let now = MediaTime::from_nanos(clock.now_nanos());
                let read = store.read_at(now);
                read.frame().map(Arc::clone)
            }
        }
    }
}

struct FocusVideo {
    clock: Mutex<VideoClock>,
    encoder: PreviewVideoEncoder,
    slot: SlotReader,
}

impl FocusVideo {
    fn new(codec: PreviewCodec, slot: SlotReader) -> Self {
        Self {
            clock: Mutex::default(),
            encoder: PreviewVideoEncoder::new(codec),
            slot,
        }
    }

    fn pump(&self, now: Instant, sinks: impl Iterator<Item = SampleSink>) -> Instant {
        let (timestamp, next) = self
            .clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .poll(now);
        if let Some(ts) = timestamp {
            if let Some(image) = self.slot.load() {
                if let Some(sample) = self.encoder.encode(&image, ts) {
                    for sink in sinks {
                        let _ = sink.push(sample.clone());
                    }
                }
            }
        }
        next
    }
}

/// Build groups only from the live snapshot. No pending offer gets media, and
/// the weak video index never owns a sink. Identity is stable while the snapshot lives.
fn pump_media(
    sessions: &[Arc<SlotMediaSource>],
    mut next: Instant,
    mut now: impl FnMut() -> Instant,
) -> Instant {
    let mut groups = HashMap::new();
    for media in sessions {
        let (_, sinks) = groups
            .entry(Arc::as_ptr(&media.video))
            .or_insert_with(|| (media.video.as_ref(), Vec::new()));
        sinks.push(media.sink.clone());
    }
    for (video, sinks) in groups.into_values() {
        next = next.min(video.pump(now(), sinks.into_iter()));
    }
    next
}

impl SlotMediaSource {
    #[cfg(test)]
    fn new(codec: PreviewCodec, slot: SlotReader, audio: bool) -> Self {
        Self::subscribe(Arc::new(FocusVideo::new(codec, slot)), audio)
    }

    fn subscribe(video: Arc<FocusVideo>, audio: bool) -> Self {
        let (sink, feed) = sample_feed(3);
        let (audio_sink, audio_feed) = audio.then(|| sample_feed(8)).unzip();
        Self {
            codec: video.encoder.codec,
            video,
            sink,
            feed: Mutex::new(Some(feed)),
            audio: Mutex::new(audio_feed),
            audio_sink,
            audio_return: None,
        }
    }

    #[cfg(test)]
    fn pump_once(&self, now: Instant) -> Instant {
        self.video.pump(now, std::iter::once(self.sink.clone()))
    }
}

impl PreviewMediaSource for SlotMediaSource {
    fn codec(&self) -> PreviewCodec {
        self.codec
    }
    fn feed(&self) -> SampleFeed {
        self.feed
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .unwrap_or_else(|| sample_feed(1).1)
    }
    fn audio_feed(&self) -> Option<SampleFeed> {
        self.audio.lock().ok().and_then(|mut g| g.take())
    }
}

/// A live WHEP egress session's media sources, kept alive by the driver so its
/// `pump_media` runs each tick and its feeds are drained by the transport.
struct LiveSession {
    /// Holds the source's demand while the session lives. Dropped with it.
    _demand: Option<Box<dyn multiview_control::SourceDemandLease>>,
    media: Arc<SlotMediaSource>,
}

/// The shared driver state: the native egress transport + the live media sources.
#[derive(Default)]
struct DriverState {
    sessions: HashMap<String, LiveSession>,
    videos: Vec<(FocusKey, std::sync::Weak<FocusVideo>)>,
}

#[derive(PartialEq, Eq)]
struct FocusKey {
    scope: WhepScope,
    codec: PreviewCodec,
    generation: Option<u64>,
}

impl DriverState {
    fn subscribe_video(
        &mut self,
        scope: &WhepScope,
        codec: PreviewCodec,
        reader: SlotReader,
    ) -> Arc<FocusVideo> {
        let key = FocusKey {
            scope: scope.clone(),
            codec,
            generation: match &reader {
                SlotReader::Wall { generation, .. } => Some(*generation),
                _ => None,
            },
        };
        self.videos.retain(|(_, weak)| weak.strong_count() != 0);
        if let Some(video) = self
            .videos
            .iter()
            .find(|(k, _)| k == &key)
            .and_then(|(_, weak)| weak.upgrade())
        {
            return video;
        }
        let video = Arc::new(FocusVideo::new(codec, reader));
        self.videos.push((key, Arc::downgrade(&video)));
        video
    }
}

/// The engine-backed live WHEP egress provider.
///
/// Owns the native [`WhepEgress`] transport and the [`WebRtcEndpoint`] (the single
/// dual-stack UDP socket), drives them on a dedicated task, and builds a real
/// per-scope [`SlotMediaSource`] on each `negotiate`.
pub struct CliWhepProvider {
    egress: Arc<WhepEgress>,
    state: Arc<Mutex<DriverState>>,
    program: ProgramSlot,
    stores: SharedStores,
    /// Composed wall source; absent when its off-clock worker is not configured.
    wall: Option<crate::preview::WallPictureSlot>,
    /// Leases a source's demand for an input session.
    demand: Option<multiview_control::SharedSourceDemand>,
    /// The shared **program-audio preview tap** (ADR-P006 audio): the single drop-
    /// oldest ring the bake consumer pushes post-loudnorm program PCM into. The
    /// driver encodes once and fans immutable packets to independent feeds.
    /// `None` when this run carries no program audio — then the
    /// "program" / "output" scopes negotiate video-only (audio absent, ADR-P006).
    program_audio: Option<crate::preview::ProgramAudioSlot>,
    /// The run's mix-minus return taps (#1070): an `Output(id)` session whose
    /// output declares `exclude` hears its return, not the program. Empty
    /// unless a return is declared.
    returns: crate::preview::ReturnAudioTaps,
    /// Whether the live native transport actually came up (the socket bound). When
    /// `false` the provider sheds every focus to the JPEG fallback and the
    /// capabilities endpoint advertises `webrtc: false`.
    available: bool,
    /// Silence horizon after which a viewer is considered gone (see
    /// [`WhepEgress::reap_dead`]).
    silence_timeout: Duration,
}

impl std::fmt::Debug for CliWhepProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CliWhepProvider")
            .field("available", &self.available)
            .finish_non_exhaustive()
    }
}

impl CliWhepProvider {
    /// Build the provider, bind the shared UDP socket from `config`, and spawn the
    /// driver task. If the socket cannot bind, the provider stays *unavailable*
    /// (the SPA sheds to JPEG honestly) rather than failing the run.
    ///
    /// `program_audio` is the shared program-PCM preview tap (ADR-P006 audio): the
    /// SAME [`ProgramAudioSlot`](crate::preview::ProgramAudioSlot) the cli also
    /// hands the pipeline (`Pipeline::set_program_audio_preview`), so a WHEP peer
    /// hears program audio when (and only when) program audio is configured.
    /// `None` ⇒ no program audio this run (WHEP negotiates video-only).
    #[must_use]
    pub fn spawn(
        config: EndpointConfig,
        program: ProgramSlot,
        stores: SharedStores,
        program_audio: Option<crate::preview::ProgramAudioSlot>,
    ) -> Self {
        let state = Arc::new(Mutex::new(DriverState::default()));
        // Build the TURN relay driver from the configured ICE servers BEFORE the
        // endpoint consumes `config` (the operator's NAT-traversal path, ADR-0048
        // §5.1): one in-crate TURN client per configured TURN server, driven sans-
        // IO inside the egress driver over the SAME UDP socket as the media. Empty
        // when no TURN server is configured (host + advertised candidates only).
        let turn = TurnRelayDriver::from_config(&config, Instant::now());
        let endpoint = match WebRtcEndpoint::bind(config) {
            Ok(ep) => ep,
            Err(err) => {
                tracing::warn!(%err, "WHEP egress endpoint bind failed; preview sheds to JPEG");
                return Self {
                    demand: None,
                    egress: Arc::new(WhepEgress::new()),
                    state,
                    program,
                    stores,
                    wall: None,
                    program_audio,
                    returns: crate::preview::ReturnAudioTaps::default(),
                    available: false,
                    silence_timeout: DEFAULT_SILENCE_TIMEOUT,
                };
            }
        };
        // Register the bound host candidate so the answer carries reachability.
        // TURN relay candidates are learned at runtime by the driver's TURN
        // client(s) and published into the egress via `learn_relay` (ADR-0048
        // §5.1), so a browser behind NAT can WHEP-play via the operator's relay.
        let host = endpoint
            .host_candidates()
            .ok()
            .and_then(|c| c.into_iter().next());
        let egress = Arc::new(match host {
            Some(addr) => WhepEgress::with_host_candidate(addr),
            None => WhepEgress::new(),
        });
        // The local socket address relayed traffic egresses from (for the relay
        // candidate's `raddr`); the bound host candidate, or the unspecified bind
        // address as a fallback.
        let local = host.unwrap_or_else(|| {
            endpoint.local_addr().unwrap_or_else(|_| {
                std::net::SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0))
            })
        });
        let returns = crate::preview::ReturnAudioTaps::default();
        let available = spawn_encode_pump(
            &state,
            program_audio.clone(),
            returns.clone(),
            Arc::clone(&egress),
        ) && spawn_driver(
            Arc::clone(&egress),
            Arc::downgrade(&state),
            endpoint,
            turn,
            local,
        );
        Self {
            egress,
            state,
            program,
            stores,
            wall: None,
            demand: None,
            program_audio,
            returns,
            available,
            silence_timeout: DEFAULT_SILENCE_TIMEOUT,
        }
    }

    /// Build the preview provider for the **single-socket** unified path (defect B,
    /// ADR-0048 §4): the caller (the cli's unified-webrtc wiring) supplies the
    /// `egress` transport that the shared [`UnifiedEndpoint`] drives on the ONE
    /// socket, and a `host` for the egress's host candidate. This spawns ONLY the
    /// encode-pump thread (it fills the `SampleFeed`s); it binds NO socket and runs
    /// NO socket I/O — that is the unified endpoint's job. `available` is `true`
    /// because the shared socket is already bound by the unified endpoint.
    #[must_use]
    pub fn for_unified(
        egress: Arc<WhepEgress>,
        program: ProgramSlot,
        stores: SharedStores,
        program_audio: Option<crate::preview::ProgramAudioSlot>,
        returns: crate::preview::ReturnAudioTaps,
    ) -> Self {
        let state = Arc::new(Mutex::new(DriverState::default()));
        let available = spawn_encode_pump(
            &state,
            program_audio.clone(),
            returns.clone(),
            Arc::clone(&egress),
        );
        Self {
            egress,
            state,
            program,
            stores,
            wall: None,
            demand: None,
            program_audio,
            returns,
            available,
            silence_timeout: DEFAULT_SILENCE_TIMEOUT,
        }
    }

    /// Supply the wall worker's latest picture slot, without a Program fallback.
    #[must_use]
    pub fn with_wall(mut self, wall: Option<crate::preview::WallPictureSlot>) -> Self {
        self.wall = wall;
        self
    }

    /// Take a source demand lease for each input session.
    #[must_use]
    pub fn with_demand(mut self, demand: Option<multiview_control::SharedSourceDemand>) -> Self {
        self.demand = demand;
        self
    }

    /// Set the viewer silence horizon (`webrtc.preview_session_timeout`).
    #[must_use]
    pub fn with_silence_timeout(mut self, timeout: Duration) -> Self {
        self.silence_timeout = timeout;
        self
    }

    /// The native egress transport this provider negotiates against — handed to the
    /// shared [`UnifiedEndpoint`] so the ONE socket drives its inbound demux +
    /// egress drain (the single-socket model, ADR-0048 §4).
    #[must_use]
    pub fn egress(&self) -> Arc<WhepEgress> {
        Arc::clone(&self.egress)
    }

    /// Only negotiated Program and program-backed Output sessions receive audio.
    fn media_for(
        &self,
        scope: &WhepScope,
        codec: PreviewCodec,
        opus: bool,
    ) -> Result<Arc<SlotMediaSource>, WhepReject> {
        let (reader, audio_scope) = match scope {
            WhepScope::Input(id) => (
                SlotReader::Input {
                    stores: self.stores.clone(),
                    id: id.clone(),
                    clock: MonotonicTimeSource::new(),
                },
                false,
            ),
            WhepScope::Wall => {
                let wall = self
                    .wall
                    .as_ref()
                    .and_then(|slot| slot.load().map(|picture| (slot, picture)))
                    .ok_or(WhepReject::CapacityExceeded {
                        fallback: "jpeg".to_owned(),
                    })?;
                (
                    SlotReader::Wall {
                        slot: Arc::clone(wall.0),
                        generation: wall.1.generation,
                    },
                    false,
                )
            }
            // The Program and Output canvas approximation carries program audio.
            WhepScope::Program | WhepScope::Output(_) => {
                (SlotReader::Program(Arc::clone(&self.program)), true)
            }
            // Non-exhaustive API: new scopes must explicitly opt in to media.
            _ => return Err(WhepReject::UnknownEntity),
        };
        let audio = opus && audio_scope && self.program_audio.is_some();
        // #1070: an output that declares `exclude` carries its mix-minus
        // return, never the program, on WHEP as on MoQ. Authorization is the
        // caller's and unchanged: this only selects which PCM the scope hears.
        let audio_return = match scope {
            WhepScope::Output(id) => self.returns.for_output(id),
            _ => None,
        };
        let video = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .subscribe_video(scope, codec, reader);
        let mut media = SlotMediaSource::subscribe(video, audio);
        media.audio_return = audio_return;
        Ok(Arc::new(media))
    }
}

impl WhepProvider for CliWhepProvider {
    fn negotiate(&self, scope: &WhepScope, offer: &str) -> Result<WhepAnswer, WhepReject> {
        if !self.available || !self.egress.has_candidates() {
            return Err(WhepReject::CapacityExceeded {
                fallback: "jpeg".to_owned(),
            });
        }
        // Select the preview codec from the offer (H.264 preferred, then VP8).
        let codec = select_offer_codec(offer)?;
        // The offer may negotiate Opus; program audio reaches the peer when this
        // run has a program-audio tap and the scope carries audio (ADR-P006).
        let opus = offer_has_opus(offer);
        let media = self.media_for(scope, codec, opus)?;
        let answer = self
            .egress
            .accept_session(offer, codec, media.as_ref())
            .map_err(|e| map_whep_error(&e))?;
        let session_id = answer.transport.session_id.as_str().to_owned();
        // Keep the media source alive + pumped by the driver for the session's life.
        let demand = match scope {
            WhepScope::Input(id) => self
                .demand
                .as_ref()
                .and_then(|demand| demand.preview_lease(id, &session_id)),
            _ => None,
        };
        let replaced = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .insert(
                session_id.clone(),
                LiveSession {
                    _demand: demand,
                    media,
                },
            );
        drop(replaced);
        Ok(WhepAnswer {
            session_id,
            sdp: answer.sdp_answer,
        })
    }

    fn release(&self, _scope: &WhepScope, session_id: &str) -> bool {
        let id = SessionId::new(session_id);
        let known = self.egress.session_state(&id).is_some();
        let _ = self.egress.close(&id);
        let removed = self
            .state
            .lock()
            .ok()
            .and_then(|mut state| state.sessions.remove(session_id));
        drop(removed);
        known
    }

    fn active_sessions(&self) -> usize {
        self.state.lock().map_or(0, |s| s.sessions.len())
    }

    fn reap_dead(&self, now: Instant) -> Vec<String> {
        // The transport decides who is dead (no lock shared with the engine).
        let ended: Vec<String> = self
            .egress
            .reap_dead(now, self.silence_timeout)
            .into_iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        if !ended.is_empty() {
            // Stop pumping/encoding for them; dropping the media frees the encoder.
            let dropped: Vec<LiveSession> = self.state.lock().map_or_else(
                |_| Vec::new(),
                |mut st| {
                    ended
                        .iter()
                        .filter_map(|id| st.sessions.remove(id))
                        .collect()
                },
            );
            drop(dropped);
        }
        ended
    }

    fn webrtc_available(&self) -> bool {
        self.available && self.egress.has_candidates()
    }

    fn wall_available(&self) -> bool {
        self.wall.as_ref().is_some_and(|wall| wall.load().is_some())
    }
}

/// Spawn ONLY the preview **encode-pump** thread (no socket I/O): drain the shared
/// program-audio tap, fan encoded audio to live sinks, and pump each video focus’s
/// sample→encode→`SampleFeed` at preview cadence. The socket I/O (inbound demux,
/// TURN, egress drain→send) is owned by the single shared
/// [`UnifiedEndpoint`](multiview_webrtc::transport::UnifiedEndpoint) (defect B,
/// ADR-0048 §4), which drains the `SampleFeed`s this thread fills. The two are
/// cleanly isolated: this thread touches only bounded drop-oldest feeds, never the
/// socket (invariant #10).
fn spawn_encode_pump(
    state: &Arc<Mutex<DriverState>>,
    program_audio: Option<crate::preview::ProgramAudioSlot>,
    returns: crate::preview::ReturnAudioTaps,
    egress: Arc<WhepEgress>,
) -> bool {
    let owner = Arc::downgrade(state);
    std::thread::Builder::new()
        .name("whep-encode-pump".to_owned())
        .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
            let mut audio = PreviewOpusEncoder::default();
            let mut return_audio = ReturnOpusEncoders::default();
            while let Some(state) = owner.upgrade() {
                let wake = Instant::now() + DRIVER_TICK;
                let sessions = media_snapshot(&state, &egress);
                drop(state);
                if let Some(tap) = &program_audio {
                    audio.drain(tap, sessions.iter().map(Arc::as_ref));
                }
                let heard: Vec<&SlotMediaSource> = sessions.iter().map(Arc::as_ref).collect();
                return_audio.drain(&returns, &heard);
                let next = pump_media(&sessions, wake, Instant::now);
                drop(sessions);
                std::thread::sleep(
                    next.saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1)),
                );
            }
        })
        .is_ok()
}

/// Only media handles cross into the potentially slow codec pass. Never nest
/// registry and transport locks or keep demand alive via the snapshot.
fn media_snapshot(state: &Mutex<DriverState>, egress: &WhepEgress) -> Vec<Arc<SlotMediaSource>> {
    let snapshot: Vec<_> = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .sessions
        .iter()
        .map(|(id, s)| (id.clone(), Arc::clone(&s.media)))
        .collect();
    let mut live = Vec::with_capacity(snapshot.len());
    for (id, media) in snapshot {
        if egress
            .session_state(&SessionId::new(id.as_str()))
            .is_none_or(|s| s == multiview_preview::whep::transport::SessionState::Closed)
        {
            let removed = state.lock().ok().and_then(|mut st| {
                if st
                    .sessions
                    .get(&id)
                    .is_some_and(|s| Arc::ptr_eq(&s.media, &media))
                {
                    st.sessions.remove(&id)
                } else {
                    None
                }
            });
            drop(removed);
        } else {
            live.push(media);
        }
    }
    live
}

/// Spawn the egress driver: own the shared UDP socket, run the configured TURN
/// clients over it, drive egress from bounded feeds independently of encoding, and
/// fan inbound datagrams to the sessions. Never `.await`s a client; a stalled
/// session loses only its own media (invariant #10).
///
/// This is the **standalone** preview driver (preview alone on its own socket),
/// retained for direct use/tests; the cli runs every WebRTC role on ONE socket via
/// [`UnifiedEndpoint`](multiview_webrtc::transport::UnifiedEndpoint) using
/// [`CliWhepProvider::for_unified`] + [`spawn_encode_pump`] instead (ADR-0048 §4).
#[allow(
    dead_code,
    reason = "standalone preview-only driver retained alongside the unified path"
)]
fn spawn_driver(
    egress: Arc<WhepEgress>,
    state: std::sync::Weak<Mutex<DriverState>>,
    endpoint: WebRtcEndpoint,
    mut turn: TurnRelayDriver,
    local: std::net::SocketAddr,
) -> bool {
    std::thread::Builder::new()
        .name("whep-egress-driver".to_owned())
        .spawn_as(multiview_clocksys::ThreadClass::Media, move || {
            let mut buf = [0u8; 2048];
            while state.strong_count() != 0 {
                let now = Instant::now();
                // 1. Drain inbound datagrams (non-blocking). A datagram from a
                //    configured TURN server feeds its client (allocation/refresh);
                //    any other datagram is media broadcast to the sessions.
                loop {
                    match endpoint.recv_from(&mut buf) {
                        Ok((len, source)) => {
                            let payload = buf.get(..len).unwrap_or(&[]);
                            // A relayed Data indication decapsulates to media on the
                            // relay addr (defect C); a TURN control reply feeds the
                            // driver; anything else is media on the local addr.
                            if let Some(relayed) = turn.try_unwrap_relayed(source, payload, now) {
                                let _ = egress.handle_datagram_broadcast(
                                    relayed.peer,
                                    relayed.relay,
                                    &relayed.payload,
                                    now,
                                );
                                continue;
                            }
                            if turn.feed(source, payload, now) {
                                continue;
                            }
                            let dst = endpoint.local_addr().unwrap_or(source);
                            let _ = egress.handle_datagram_broadcast(source, dst, payload, now);
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
                // 2. Drive the TURN client(s): send their queued datagrams and
                //    publish any newly-allocated relay into the egress so the next
                //    negotiated session offers it as a relay candidate (the
                //    operator's NAT-traversal path, ADR-0048 §5.1).
                pump_turn_relays(&mut turn, egress.as_ref(), local, now, |payload, dst| {
                    let _ = endpoint.send_to(payload, dst);
                });
                // 3. Drive every session's egress and send the outbound datagrams,
                //    routing through the TURN relay when str0m chose the relay
                //    candidate (source == an allocated relay addr → TURN Send
                //    indication to the relay's server; defect C).
                if let Ok(out) = egress.drive_all(now) {
                    for (source, dst, payload) in out {
                        if turn.is_relay(source) {
                            if let Some((server, wire)) =
                                turn.frame_for_relay(source, dst, &payload, now)
                            {
                                let _ = endpoint.send_to(&wire, server);
                            }
                        } else {
                            let _ = endpoint.send_to(&payload, dst);
                        }
                    }
                }
                // 4. Park until the next session timer or the driver tick, whichever
                //    is sooner — never busy-spin (invariant #10: best-effort).
                let wake = egress.next_wake(now);
                let until = wake
                    .saturating_duration_since(Instant::now())
                    .min(DRIVER_TICK);
                std::thread::sleep(until.max(Duration::from_millis(1)));
            }
        })
        .is_ok()
}

/// Drive the shared [`TurnRelayDriver`] one pass: send each queued TURN datagram
/// via `send` and publish any newly-allocated relay into `egress` (with `local`
/// as the address the relayed traffic egresses from), so every subsequently-
/// negotiated WHEP session offers it as a relay candidate (ADR-0048 §5.1).
///
/// Pure over the `send` closure (the socket is the caller's) so the driver's TURN
/// pump is offline-testable without binding a socket — mirroring the WHIP
/// endpoint's `pump_turn`. A no-op when no TURN server is configured.
fn pump_turn_relays<S: FnMut(&[u8], std::net::SocketAddr)>(
    turn: &mut TurnRelayDriver,
    egress: &WhepEgress,
    local: std::net::SocketAddr,
    now: Instant,
    mut send: S,
) {
    while let Some((dst, payload)) = turn.poll_transmit(now) {
        send(&payload, dst);
    }
    for relay in turn.take_new_relays() {
        egress.learn_relay(relay, local);
    }
}

/// Select the preview codec from a WHEP offer (H.264 preferred, then VP8),
/// mapping the absence of a supported codec to the route's `415`.
fn select_offer_codec(offer: &str) -> Result<PreviewCodec, WhepReject> {
    let mut in_video = false;
    let mut has_h264 = false;
    let mut has_vp8 = false;
    for raw in offer.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("m=") {
            in_video = rest.starts_with("video");
            continue;
        }
        if !in_video {
            continue;
        }
        if let Some(rtpmap) = line.strip_prefix("a=rtpmap:") {
            if let Some(name) = rtpmap
                .split_whitespace()
                .nth(1)
                .and_then(|m| m.split('/').next())
            {
                if name.eq_ignore_ascii_case("H264") {
                    has_h264 = true;
                } else if name.eq_ignore_ascii_case("VP8") {
                    has_vp8 = true;
                }
            }
        }
    }
    choose_offer_codec(has_h264, has_vp8, |codec| preview_encoder(codec).is_some())
}

/// Pure negotiation rule: H.264 when offered and an encoder is USABLE here,
/// else VP8 when offered and usable, else reject (review WHEP-VT-OPEN-FALLBACK:
/// a registered but unusable hardware H.264 encoder must not win the
/// negotiation and leave the session without video).
fn choose_offer_codec(
    has_h264: bool,
    has_vp8: bool,
    usable: impl Fn(VideoCodec) -> bool,
) -> Result<PreviewCodec, WhepReject> {
    if has_h264 && usable(VideoCodec::H264) {
        Ok(PreviewCodec::H264)
    } else if has_vp8 && usable(VideoCodec::Vp8) {
        Ok(PreviewCodec::Vp8)
    } else {
        Err(WhepReject::UnsupportedCodec)
    }
}

/// The preview encoder for `codec` that actually opens on this host, resolved
/// ONCE per process (hardware candidates are probed with a real session open;
/// see `multiview_ffmpeg::select_usable_encoder`). Never probed per tick or per
/// session.
fn preview_encoder(codec: VideoCodec) -> Option<&'static str> {
    use std::sync::OnceLock;
    static H264: OnceLock<Option<&'static str>> = OnceLock::new();
    static VP8: OnceLock<Option<&'static str>> = OnceLock::new();
    let resolve = || {
        multiview_ffmpeg::select_usable_encoder(codec, &mut |n| {
            multiview_ffmpeg::probe_encoder_opens(n)
        })
    };
    match codec {
        VideoCodec::H264 => *H264.get_or_init(resolve),
        VideoCodec::Vp8 => *VP8.get_or_init(resolve),
        _ => None,
    }
}

/// Whether the offer carries an Opus audio m-line at 48 kHz (ADR-P006).
fn offer_has_opus(offer: &str) -> bool {
    let mut in_audio = false;
    for raw in offer.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("m=") {
            in_audio = rest.starts_with("audio");
            continue;
        }
        if !in_audio {
            continue;
        }
        if let Some(rtpmap) = line.strip_prefix("a=rtpmap:") {
            if let Some(m) = rtpmap.split_whitespace().nth(1) {
                let mut f = m.split('/');
                if f.next().is_some_and(|n| n.eq_ignore_ascii_case("opus"))
                    && f.next() == Some("48000")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Map a transport [`WhepError`] onto the control-plane [`WhepReject`].
fn map_whep_error(err: &multiview_preview::whep::WhepError) -> WhepReject {
    use multiview_preview::whep::WhepError;
    match err {
        WhepError::NoSupportedCodec => WhepReject::UnsupportedCodec,
        WhepError::MalformedOffer { reason } => WhepReject::Malformed((*reason).to_owned()),
        // Access/lifecycle faults (and any future variant) shed honestly to JPEG —
        // a preview-only refusal that never reflects or affects the engine.
        WhepError::AccessDenied { .. } | WhepError::IllegalTransition { .. } | _ => {
            WhepReject::CapacityExceeded {
                fallback: "jpeg".to_owned(),
            }
        }
    }
}

/// Convert an [`Nv12Image`] into a libav NV12 [`Video`] frame for the encoder
/// (safe `ffmpeg-next` value API only — no FFI in this crate).
fn nv12_to_video(image: &Nv12Image) -> Result<ffmpeg_next::util::frame::Video, ()> {
    use ffmpeg_next::format::Pixel;
    use ffmpeg_next::util::frame::Video;
    let w = image.width();
    let h = image.height();
    let mut frame = Video::new(Pixel::NV12, w, h);
    let wu = usize::try_from(w).map_err(|_| ())?;
    let hu = usize::try_from(h).map_err(|_| ())?;
    let y_stride = frame.stride(0);
    let uv_stride = frame.stride(1);
    copy_plane(frame.data_mut(0), y_stride, image.y_plane(), wu, hu)?;
    copy_plane(frame.data_mut(1), uv_stride, image.uv_plane(), wu, hu / 2)?;
    Ok(frame)
}

/// Copy `rows` rows of `row_bytes` from a tightly-packed `src` into a
/// (possibly stride-padded) `dst` plane.
fn copy_plane(
    dst: &mut [u8],
    dst_stride: usize,
    src: &[u8],
    row_bytes: usize,
    rows: usize,
) -> Result<(), ()> {
    if dst_stride < row_bytes {
        return Err(());
    }
    for row in 0..rows {
        let s = src
            .get(row * row_bytes..(row * row_bytes + row_bytes))
            .ok_or(())?;
        let d = dst
            .get_mut(row * dst_stride..(row * dst_stride + row_bytes))
            .ok_or(())?;
        d.copy_from_slice(s);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    /// Review WHEP-VT-OPEN-FALLBACK: an offered H.264 whose encoder cannot open
    /// here must not win; VP8 is chosen when offered and usable, else reject.
    #[test]
    fn an_unusable_h264_encoder_negotiates_vp8_or_rejects() {
        use super::choose_offer_codec;
        use multiview_ffmpeg::VideoCodec;
        use multiview_preview::whep::PreviewCodec;
        let all = |_: VideoCodec| true;
        let no_h264 = |c: VideoCodec| c != VideoCodec::H264;
        let none = |_: VideoCodec| false;
        assert_eq!(
            choose_offer_codec(true, true, all).ok(),
            Some(PreviewCodec::H264)
        );
        assert_eq!(
            choose_offer_codec(true, true, no_h264).ok(),
            Some(PreviewCodec::Vp8)
        );
        assert!(choose_offer_codec(true, false, no_h264).is_err());
        assert!(choose_offer_codec(true, true, none).is_err());
        assert_eq!(
            choose_offer_codec(false, true, all).ok(),
            Some(PreviewCodec::Vp8)
        );
    }

    use std::net::SocketAddr;
    use std::time::Instant;

    use multiview_webrtc::config::{EndpointConfig, IceServer, TurnCredentials};
    use multiview_webrtc::turn::message::{long_term_key, Attribute, Class, Method, StunMessage};
    use multiview_webrtc::turn::TurnRelayDriver;
    use multiview_webrtc::whep_egress::WhepEgress;

    use super::pump_turn_relays;
    use multiview_ffmpeg::codec::VideoCodec;

    /// A source's frames change size when its decode follows a layout change. A
    /// live preview must reopen on the new size, not feed a stale encoder.
    #[test]
    fn a_frame_size_change_reopens_the_preview_encoder() {
        use multiview_compositor::pipeline::Nv12Image;
        use multiview_core::color::ColorInfo;

        use super::{PreviewCodec, PreviewVideoEncoder};
        multiview_ffmpeg::ensure_initialized().expect("libav");
        let encoder = PreviewVideoEncoder::new(PreviewCodec::Vp8);
        let frame =
            |w, h| Nv12Image::solid(w, h, 16, 128, 128, ColorInfo::default()).expect("nv12");
        let opened = || {
            let state = encoder.inner.lock().expect("encoder lock");
            state.encoder.as_ref().map(|_| state.encoder_dims)
        };
        let _first = encoder.encode(&frame(64, 48), 0);
        if opened().is_none() {
            return; // This libav has no VP8 encoder.
        }
        assert_eq!(opened(), Some((64, 48)));
        let _second = encoder.encode(&frame(64, 48), 0);
        assert_eq!(opened(), Some((64, 48)));
        let _resized = encoder.encode(&frame(32, 24), 12000);
        assert_eq!(opened(), Some((32, 24)));
    }

    #[test]
    fn preview_shapes_fit_negotiated_level_31() {
        assert_eq!(
            super::PreviewVideoEncoder::bounded_dims(1280, 1280, false),
            (1280, 1280),
            "VP8 keeps its original edge-only cap"
        );
        for (width, height) in [
            (1920, 1080),
            (1080, 1920),
            (1280, 1280),
            (4096, 1024),
            (3, 5),
            (1, 1),
        ] {
            let (w, h) = super::PreviewVideoEncoder::bounded_dims(width, height, true);
            assert!(w >= 2 && h >= 2 && w % 2 == 0 && h % 2 == 0);
            let macroblocks = w.div_ceil(16) * h.div_ceil(16);
            assert!(macroblocks <= 3600);
            assert!(macroblocks * super::PREVIEW_FPS <= 108_000);
        }
        assert_eq!(
            super::PreviewVideoEncoder::bounded_dims(1920, 1080, true),
            (1280, 720)
        );
        assert_eq!(
            super::PreviewVideoEncoder::bounded_dims(1080, 1920, true),
            (720, 1280)
        );
    }

    /// A synthetic NV12 frame with four visibly different quadrants
    /// (TL/TR/BL/BR luma 40/100/160/220, distinct chroma).
    fn quadrant_image(w: u32, h: u32) -> multiview_compositor::pipeline::Nv12Image {
        let (wu, hu) = (usize::try_from(w).unwrap(), usize::try_from(h).unwrap());
        let luma = [[40u8, 100], [160, 220]];
        let chroma = [[(90u8, 100u8), (110, 120)], [(130, 140), (150, 160)]];
        let mut y = vec![0u8; wu * hu];
        for r in 0..hu {
            for c in 0..wu {
                y[r * wu + c] = luma[usize::from(r >= hu / 2)][usize::from(c >= wu / 2)];
            }
        }
        let mut uv = vec![0u8; wu * hu / 2];
        for r in 0..hu / 2 {
            for c in 0..wu / 2 {
                let (cb, cr) = chroma[usize::from(r >= hu / 4)][usize::from(c >= wu / 4)];
                uv[r * wu + 2 * c] = cb;
                uv[r * wu + 2 * c + 1] = cr;
            }
        }
        multiview_compositor::pipeline::Nv12Image::new(
            w,
            h,
            y,
            uv,
            multiview_core::color::ColorInfo::default(),
        )
        .unwrap()
    }

    fn luma_at(frame: &ffmpeg_next::util::frame::Video, x: usize, y: usize) -> u8 {
        frame.data(0)[y * frame.stride(0) + x]
    }

    fn assert_quadrants(frame: &ffmpeg_next::util::frame::Video, tol: u8) {
        let (w, h) = (
            usize::try_from(frame.width()).unwrap(),
            usize::try_from(frame.height()).unwrap(),
        );
        for (x, y, want) in [
            (w / 4, h / 4, 40u8),
            (3 * w / 4, h / 4, 100),
            (w / 4, 3 * h / 4, 160),
            (3 * w / 4, 3 * h / 4, 220),
        ] {
            let got = luma_at(frame, x, y);
            assert!(
                got.abs_diff(want) <= tol,
                "quadrant at ({x},{y}) of {w}x{h}: luma {got}, want {want}"
            );
        }
    }

    #[test]
    fn oversize_frame_is_scaled_whole_not_cropped() {
        let image = quadrant_image(1920, 1080);
        let dims = super::PreviewVideoEncoder::bounded_dims(1920, 1080, true);
        assert_eq!(dims, (1280, 720));
        let mut fitter = super::FrameFitter::default();
        let frame = fitter.fit(&image, dims).expect("scaled frame");
        assert_eq!((frame.width(), frame.height()), (1280, 720));
        assert_eq!(frame.format(), ffmpeg_next::format::Pixel::NV12);
        assert_quadrants(&frame, 3);
    }

    #[test]
    fn scaling_passes_range_through_unconverted() {
        // A range/matrix conversion would move 0 and 255 (limited<->full) and
        // shift mid grey; a pass-through scale of flat planes preserves them.
        for (y, c) in [(0u8, 128u8), (16, 128), (128, 128), (235, 128), (255, 128)] {
            let image = multiview_compositor::pipeline::Nv12Image::solid(
                1920,
                1080,
                y,
                c,
                c,
                multiview_core::color::ColorInfo::default(),
            )
            .unwrap();
            let mut fitter = super::FrameFitter::default();
            let frame = fitter.fit(&image, (1280, 720)).unwrap();
            assert_eq!(luma_at(&frame, 640, 360), y, "luma {y} must survive");
            assert_eq!(
                frame.data(1)[(180) * frame.stride(1) + 640],
                c,
                "chroma {c}"
            );
        }
    }

    #[test]
    fn frame_at_or_under_cap_is_passed_through_without_a_scaler() {
        let image = quadrant_image(1280, 720);
        let mut fitter = super::FrameFitter::default();
        let frame = fitter.fit(&image, (1280, 720)).unwrap();
        assert!(fitter.scaler.is_none(), "no scaler for an in-cap frame");
        assert_eq!((frame.width(), frame.height()), (1280, 720));
        assert_quadrants(&frame, 0);
        let small = quadrant_image(640, 360);
        let frame = fitter.fit(&small, (640, 360)).unwrap();
        assert!(fitter.scaler.is_none());
        assert_eq!((frame.width(), frame.height()), (640, 360));
    }

    #[test]
    fn geometry_changes_rebuild_or_drop_the_scaler_without_panic() {
        let mut fitter = super::FrameFitter::default();
        for (w, h) in [(1920u32, 1080u32), (1280, 720), (3840, 2160), (1920, 1080)] {
            let dims = super::PreviewVideoEncoder::bounded_dims(w, h, true);
            let frame = fitter.fit(&quadrant_image(w, h), dims).unwrap();
            assert_eq!((frame.width(), frame.height()), dims);
            assert_eq!(dims, (1280, 720));
            assert_quadrants(&frame, 3);
            assert_eq!(fitter.scaler.is_some(), (w, h) != dims);
        }
    }

    #[test]
    fn oversize_frame_encodes_to_a_decodable_whole_frame() {
        use multiview_ffmpeg::H264PacketDecoder;
        if !multiview_ffmpeg::codec::can_encode(VideoCodec::H264) {
            return;
        }
        let enc = super::PreviewVideoEncoder::new(PreviewCodec::H264);
        let image = quadrant_image(1920, 1080);
        let sample = enc
            .encode(&image, 0)
            .expect("first frame yields a keyframe AU");
        assert!(sample.keyframe);
        let mut dec = H264PacketDecoder::new(multiview_core::time::Rational::new(1, 90_000))
            .expect("h264 decoder");
        dec.push(&sample.data, Some(0)).unwrap();
        dec.send_eof().unwrap();
        let decoded = dec.receive_frame().unwrap().expect("decoded frame");
        assert_eq!((decoded.frame.width(), decoded.frame.height()), (1280, 720));
        assert_quadrants(&decoded.frame, 12);
    }

    #[test]
    fn encoder_reopens_when_the_layout_size_changes() {
        if !multiview_ffmpeg::codec::can_encode(VideoCodec::H264) {
            return;
        }
        let slot = crate::preview::program_slot();
        let media =
            SlotMediaSource::new(PreviewCodec::H264, SlotReader::Program(slot.clone()), false);
        let feed = media.feed();
        let mut now = Instant::now();
        let mut last_ts = None;
        for (w, h, dims) in [
            (1920u32, 1080u32, (1280u32, 720u32)),
            (1080, 1920, (720, 1280)),
            (1920, 1080, (1280, 720)),
        ] {
            slot.store(Some(std::sync::Arc::new(quadrant_image(w, h))));
            now = media.pump_once(now);
            let sample = feed.pop().expect("sample");
            assert!(sample.keyframe, "{w}x{h} reopen starts with a keyframe");
            assert_eq!(super::PreviewVideoEncoder::bounded_dims(w, h, true), dims);
            if let Some(prev) = last_ts {
                assert!(sample.rtp_timestamp > prev, "rtp timestamp monotonic");
            }
            last_ts = Some(sample.rtp_timestamp);
        }
    }

    #[test]
    fn live_preview_without_candidates_is_unavailable_and_refuses_session() {
        use multiview_control::{WhepProvider, WhepReject, WhepScope};
        use std::sync::{Arc, Mutex};
        let provider = super::CliWhepProvider {
            demand: None,
            egress: Arc::new(WhepEgress::new()),
            state: Arc::new(Mutex::new(super::DriverState::default())),
            program: Arc::new(multiview_framestore::SwapCell::new(None)),
            stores: Arc::new(multiview_framestore::SwapCell::new(Arc::new(
                std::collections::HashMap::new(),
            ))),
            program_audio: None,
            returns: crate::preview::ReturnAudioTaps::default(),
            wall: None,
            available: true,
            silence_timeout: super::DEFAULT_SILENCE_TIMEOUT,
        };
        assert!(!provider.webrtc_available());
        assert!(matches!(
            provider.negotiate(&WhepScope::Program, VIDEO_OFFER),
            Err(WhepReject::CapacityExceeded { .. })
        ));
        assert_eq!(provider.active_sessions(), 0);
    }

    fn focus_provider() -> super::CliWhepProvider {
        use std::sync::{Arc, Mutex};
        let program = crate::preview::program_slot();
        program.store(Some(Arc::new(quadrant_image(320, 180))));
        super::CliWhepProvider {
            demand: None,
            egress: Arc::new(WhepEgress::new()),
            state: Arc::new(Mutex::new(super::DriverState::default())),
            program,
            stores: Arc::new(multiview_framestore::SwapCell::new(Arc::new(
                std::collections::HashMap::new(),
            ))),
            wall: None,
            program_audio: Some(ProgramAudioSlot::new()),
            returns: crate::preview::ReturnAudioTaps::default(),
            available: true,
            silence_timeout: super::DEFAULT_SILENCE_TIMEOUT,
        }
    }

    #[test]
    fn focus_shares_only_matching_video() {
        use multiview_control::WhepScope;
        use std::sync::Arc;
        let p = focus_provider();
        let a = p
            .media_for(&WhepScope::Program, PreviewCodec::H264, true)
            .unwrap();
        let b = p
            .media_for(&WhepScope::Program, PreviewCodec::H264, false)
            .unwrap();
        assert!(
            Arc::ptr_eq(&a.video, &b.video),
            "matching scopes must share an encoder"
        );
        assert!(a.audio_feed().is_some());
        assert!(b.audio_feed().is_none());
        for (scope, codec) in [
            (WhepScope::Input("a".into()), PreviewCodec::H264),
            (WhepScope::Output("a".into()), PreviewCodec::H264),
            (WhepScope::Program, PreviewCodec::Vp8),
        ] {
            let other = p.media_for(&scope, codec, false).unwrap();
            assert!(!Arc::ptr_eq(&a.video, &other.video));
        }
        let weak = Arc::downgrade(&a.video);
        drop(a);
        assert!(weak.upgrade().is_some());
        drop(b);
        assert!(weak.upgrade().is_none());
        let _fresh = p
            .media_for(&WhepScope::Program, PreviewCodec::H264, false)
            .unwrap();
        assert_eq!(p.state.lock().unwrap().videos.len(), 1);
    }

    #[test]
    fn wall_media_reads_composed_picture_not_program_and_has_no_audio() {
        use multiview_compositor::pipeline::Nv12Image;
        use multiview_control::{WhepProvider, WhepReject, WhepScope};
        use multiview_preview::whep::transport::PreviewMediaSource;
        use multiview_preview::whep::PreviewCodec;
        use std::sync::{Arc, Mutex};
        let color = multiview_core::color::ColorInfo::default();
        let program = crate::preview::program_slot();
        program.store(Some(Arc::new(
            Nv12Image::solid(64, 36, 16, 128, 128, color).unwrap(),
        )));
        let wall = crate::preview::wall_picture_slot();
        wall.store(Some(Arc::new(crate::preview::WallPicture {
            generation: 1,
            image: Arc::new(Nv12Image::solid(64, 36, 120, 128, 128, color).unwrap()),
        })));
        let provider = super::CliWhepProvider {
            demand: None,
            egress: Arc::new(WhepEgress::new()),
            state: Arc::new(Mutex::new(super::DriverState::default())),
            program,
            stores: Arc::new(multiview_framestore::SwapCell::new(Arc::new(
                std::collections::HashMap::new(),
            ))),
            wall: Some(wall.clone()),
            program_audio: None,
            returns: crate::preview::ReturnAudioTaps::default(),
            available: true,
            silence_timeout: super::DEFAULT_SILENCE_TIMEOUT,
        };
        let media = provider
            .media_for(&WhepScope::Wall, PreviewCodec::H264, true)
            .unwrap();
        assert!(media.audio_sink.is_none());
        assert!(media.audio_feed().is_none());
        assert_eq!(media.video.slot.load().unwrap().y_plane()[0], 120);
        wall.store(Some(Arc::new(crate::preview::WallPicture {
            generation: 2,
            image: Arc::new(Nv12Image::solid(64, 36, 200, 128, 128, color).unwrap()),
        })));
        assert!(
            media.video.slot.load().is_none(),
            "old-generation viewer cannot see new-layout pixels"
        );
        let new_wall = provider
            .media_for(&WhepScope::Wall, PreviewCodec::H264, false)
            .unwrap();
        assert!(!Arc::ptr_eq(&new_wall.video, &media.video));
        assert_eq!(new_wall.video.slot.load().unwrap().y_plane()[0], 200);
        wall.store(None);
        assert!(!provider.wall_available());
        assert!(matches!(
            provider.media_for(&WhepScope::Wall, PreviewCodec::H264, false),
            Err(WhepReject::CapacityExceeded { .. })
        ));
    }

    /// A WHEP offer carrying a recvonly H.264 video m-line (str0m needs real ICE
    /// credentials + a DTLS fingerprint + `setup:actpass` to answer).
    const VIDEO_OFFER: &str = "v=0\r\n\
o=- 1 2 IN IP6 ::1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP6 ::\r\n\
a=ice-ufrag:tEsT\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 \
6F:8E:1A:2B:3C:4D:5E:6F:70:81:92:A3:B4:C5:D6:E7:\
F8:09:1A:2B:3C:4D:5E:6F:70:81:92:A3:B4:C5:D6:E7\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n";

    /// A minimal, allocate-only fake TURN server (the long-term-credential 401
    /// challenge + an authenticated Allocate success carrying XOR-RELAYED-ADDRESS).
    /// Purpose-built for this wiring test; the full RFC 5766 surface (Refresh /
    /// `CreatePermission` / `ChannelBind` / Data) is exercised by the
    /// `multiview-webrtc` `fake_turn` fixture — here we only need the relay learned.
    struct MiniTurnServer {
        relay: SocketAddr,
        username: String,
        password: String,
        realm: String,
        nonce: String,
        saw_auth: bool,
    }

    impl MiniTurnServer {
        fn new(relay: SocketAddr, username: &str, password: &str, realm: &str) -> Self {
            Self {
                relay,
                username: username.to_owned(),
                password: password.to_owned(),
                realm: realm.to_owned(),
                nonce: "nonce-xyz".to_owned(),
                saw_auth: false,
            }
        }

        fn key(&self) -> Vec<u8> {
            long_term_key(&self.username, &self.realm, &self.password)
        }

        fn handle(&mut self, datagram: &[u8]) -> Option<Vec<u8>> {
            let msg = StunMessage::parse(datagram).expect("client sends valid STUN");
            if msg.class() != Class::Request || msg.method() != Method::Allocate {
                return None;
            }
            let authed = msg
                .attributes()
                .iter()
                .any(|a| matches!(a, Attribute::Username(_)));
            if !authed || !msg.verify_integrity(&self.key()) {
                let mut reply = StunMessage::with_transaction(
                    Class::Error,
                    Method::Allocate,
                    msg.transaction_id(),
                );
                reply.push(Attribute::ErrorCode {
                    code: 401,
                    reason: "Unauthorized".to_owned(),
                });
                reply.push(Attribute::Realm(self.realm.clone()));
                reply.push(Attribute::Nonce(self.nonce.clone()));
                return Some(reply.to_bytes(None));
            }
            self.saw_auth = true;
            let mut reply = StunMessage::with_transaction(
                Class::Success,
                Method::Allocate,
                msg.transaction_id(),
            );
            reply.push(Attribute::XorRelayedAddress(self.relay));
            reply.push(Attribute::Lifetime(600));
            reply.push(Attribute::Username(self.username.clone()));
            reply.push(Attribute::Realm(self.realm.clone()));
            reply.push(Attribute::Nonce(self.nonce.clone()));
            Some(reply.to_bytes(Some(&self.key())))
        }
    }

    fn relay_candidate_count(candidates: &[String]) -> usize {
        candidates
            .iter()
            .filter(|c| c.contains("typ relay"))
            .count()
    }

    #[test]
    fn whep_driver_pump_runs_turn_and_publishes_the_relay_to_the_egress() {
        // ITEM-1 of PR #141: the cli WHEP egress driver runs its configured TURN
        // client over the SAME socket via `pump_turn_relays`, and a relay it
        // allocates is published into the WhepEgress so the next negotiated
        // session offers a `typ relay` candidate (browser-behind-NAT WHEP-play).
        let now = Instant::now();
        let server_addr: SocketAddr = "[2001:db8::1]:3478".parse().unwrap();
        let relay_addr: SocketAddr = "[2001:db8::1]:49152".parse().unwrap();
        let host: SocketAddr = "[2001:db8::abc]:8189".parse().unwrap();
        let mut server = MiniTurnServer::new(relay_addr, "alice", "s3cret", "example.org");

        let config = EndpointConfig {
            ice_servers: vec![IceServer::turn(
                server_addr,
                TurnCredentials::long_term("alice", "s3cret"),
            )],
            ..EndpointConfig::default()
        };
        let mut turn = TurnRelayDriver::from_config(&config, now);
        assert_eq!(
            turn.client_count(),
            1,
            "the WHEP driver built a TURN client"
        );
        let egress = WhepEgress::with_host_candidate(host);

        // Drive the pump in a shuttle: the closure captures the TURN datagrams and
        // feeds them to the fake server, whose replies we feed back into the
        // driver before the next pump (mirroring the live recv→feed loop).
        let mut pending_replies: Vec<Vec<u8>> = Vec::new();
        for _ in 0..16 {
            for reply in pending_replies.drain(..) {
                assert!(
                    turn.feed(server_addr, &reply, now),
                    "the TURN-server reply is consumed by the driver"
                );
            }
            pump_turn_relays(&mut turn, &egress, host, now, |payload, dst| {
                assert_eq!(dst, server_addr);
                if let Some(reply) = server.handle(payload) {
                    pending_replies.push(reply);
                }
            });
            // A relay learned ⇒ a subsequent session offers it; check early-exit.
            let media = crate::whep::tests::dummy_media();
            if let Ok(answer) = egress.accept_session(
                VIDEO_OFFER,
                multiview_preview::whep::PreviewCodec::H264,
                media.as_ref(),
            ) {
                if relay_candidate_count(&answer.transport.candidates) >= 1 {
                    assert!(server.saw_auth, "the Allocate was authenticated");
                    return; // success
                }
            }
        }
        panic!("the WHEP driver never published the TURN relay to the egress");
    }

    #[test]
    fn whep_driver_pump_is_a_noop_without_turn_and_never_blocks() {
        // INVARIANT #10: with no TURN configured the pump sends nothing and
        // publishes nothing — and it completes immediately (it never blocks the
        // egress driver thread, so a slow/absent TURN server can't stall preview).
        let now = Instant::now();
        let host: SocketAddr = "[2001:db8::abc]:8189".parse().unwrap();
        let mut turn = TurnRelayDriver::from_config(&EndpointConfig::default(), now);
        assert!(turn.is_empty());
        let egress = WhepEgress::with_host_candidate(host);

        let started = Instant::now();
        let mut sent = 0usize;
        pump_turn_relays(&mut turn, &egress, host, now, |_p, _d| sent += 1);
        assert_eq!(sent, 0, "no TURN server ⇒ no TURN datagrams");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(100),
            "the pump never blocks"
        );

        let media = dummy_media();
        let answer = egress
            .accept_session(
                VIDEO_OFFER,
                multiview_preview::whep::PreviewCodec::H264,
                media.as_ref(),
            )
            .expect("accept");
        assert_eq!(
            relay_candidate_count(&answer.transport.candidates),
            0,
            "no relay candidate without TURN"
        );
    }

    use multiview_audio::format::{AudioBlock, AudioFormat, ChannelLayout};
    use multiview_preview::whep::transport::{PreviewMediaSource, SampleKind};
    use multiview_preview::whep::PreviewCodec;

    use super::{PreviewOpusEncoder, SlotMediaSource, SlotReader};
    use crate::preview::ProgramAudioSlot;

    /// A 20 ms stereo program block at a steady value (one 20 ms Opus frame's
    /// worth of PCM at 48 kHz = 960 frames).
    fn pcm_block(value: f32) -> AudioBlock {
        let fmt = AudioFormat::new(48_000, ChannelLayout::Stereo);
        AudioBlock::from_interleaved(fmt, vec![value; 960 * 2]).unwrap()
    }

    fn program_media(opus: bool, tap: bool) -> SlotMediaSource {
        let mut provider = focus_provider();
        if !tap {
            provider.program_audio = None;
        }
        let media = provider
            .media_for(
                &multiview_control::WhepScope::Program,
                PreviewCodec::H264,
                opus,
            )
            .unwrap();
        provider.program.store(None);
        std::sync::Arc::into_inner(media).unwrap()
    }

    #[test]
    fn absolute_slots_skip_stale_work_and_track_audio_across_wrap() {
        use std::time::Duration;
        let epoch = Instant::now();
        for wake in [1, 20, 100] {
            let mut clock = super::VideoClock::default();
            let mut emitted = 0;
            for ms in (0..60_000_u64).step_by(wake) {
                let now = epoch + Duration::from_millis(ms);
                let (stamp, next) = clock.poll(now);
                let slot = ms * 15 / 1000;
                assert_eq!(
                    next,
                    epoch + Duration::from_nanos(((slot + 1) * 1_000_000_000).div_ceil(15))
                );
                if let Some(ts) = stamp {
                    emitted += 1;
                    assert_eq!(u64::from(ts), slot * 6000);
                    assert_eq!(u64::from(ts) * 48, slot * 3200 * 90);
                }
                assert_eq!(clock.poll(now).0, None);
            }
            assert_eq!(emitted, if wake == 100 { 600 } else { 900 });
            for secs in [60, 47_721, 47_722, 86_400] {
                let now = epoch + Duration::from_secs(secs);
                assert_eq!(
                    clock.poll(now).0,
                    Some(u32::try_from(secs).unwrap().wrapping_mul(90_000))
                );
                assert_eq!(clock.poll(now).0, None);
            }
        }
    }

    #[test]
    fn missing_picture_and_late_moving_video_do_not_compress_time() {
        use std::{sync::Arc, time::Duration};
        if super::preview_encoder(VideoCodec::H264).is_none() {
            return;
        }
        let slot = crate::preview::program_slot();
        let media =
            SlotMediaSource::new(PreviewCodec::H264, SlotReader::Program(slot.clone()), false);
        let feed = media.feed();
        let epoch = Instant::now();
        media.pump_once(epoch);
        for i in 1..=20_u32 {
            let image = super::Nv12Image::solid(
                64,
                48,
                u8::try_from(i * 10).unwrap(),
                128,
                128,
                multiview_core::color::ColorInfo::default(),
            )
            .unwrap();
            slot.store(Some(Arc::new(image)));
            let now = epoch + Duration::from_millis(u64::from(i) * 100);
            media.pump_once(now);
            assert_eq!(feed.pop().unwrap().rtp_timestamp, i * 3 / 2 * 6000);
            media.pump_once(now);
            assert!(feed.pop().is_none());
        }
    }

    #[test]
    fn stalled_media_pass_does_not_pin_registry_or_transport() {
        use super::WhepTransport;
        use std::sync::{Arc, Mutex};
        let egress = WhepEgress::with_host_candidate("[2001:db8::abc]:8189".parse().unwrap());
        let session = super::LiveSession {
            _demand: None,
            media: Arc::new(program_media(false, false)),
        };
        let media = Arc::clone(&session.media);
        let answer = egress
            .accept_session(VIDEO_OFFER, PreviewCodec::H264, media.as_ref())
            .unwrap();
        let id = answer.transport.session_id;
        let state = Mutex::new(super::DriverState::default());
        state
            .lock()
            .unwrap()
            .sessions
            .insert(id.as_str().to_owned(), session);
        let snapshot = super::media_snapshot(&state, &egress);
        assert_eq!(snapshot.len(), 1);

        let (sent, started) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let held = media.video.encoder.inner.lock().unwrap();
            scope.spawn(move || {
                let frame = quadrant_image(64, 48);
                sent.send(()).unwrap();
                snapshot[0].video.encoder.encode(&frame, 0)
            });
            started.recv().unwrap();
            for _ in 0..10_000 {
                assert_eq!(state.try_lock().unwrap().sessions.len(), 1);
            }
            let joined = egress
                .accept_session(VIDEO_OFFER, PreviewCodec::H264, dummy_media().as_ref())
                .unwrap();
            let _ = egress.close(&joined.transport.session_id);
            let _ = egress.close(&id);
            assert!(super::media_snapshot(&state, &egress).is_empty());
            assert!(state.try_lock().unwrap().sessions.is_empty());
            drop(held);
        });
    }

    // Run with the opt-in software encoder profile, not a hardware availability
    // skip. Exercise packetization, ICE, DTLS and SRTP; only the link is simulated.
    #[cfg(feature = "gpl-codecs")]
    mod receiver {
        use super::{
            pcm_block, quadrant_image, PreviewCodec, ProgramAudioSlot, SlotMediaSource, SlotReader,
            WhepEgress,
        };
        use multiview_preview::whep::transport::SessionId;
        use multiview_webrtc::transport::{MediaKind, Session, SessionConfig};
        use std::{
            net::SocketAddr,
            sync::Arc,
            time::{Duration, Instant},
        };

        struct Link {
            sender: WhepEgress,
            receiver: Session,
            id: SessionId,
            local: SocketAddr,
            remote: SocketAddr,
            video_pt: u8,
            audio_pt: u8,
            video: Vec<u32>,
            audio: Vec<u32>,
            /// Each received Opus payload with its RTP timestamp.
            opus: Vec<(u32, Vec<u8>)>,
        }

        impl Link {
            fn new(media: &SlotMediaSource) -> Self {
                let local = "[::1]:50001".parse().unwrap();
                let remote = "[::1]:50002".parse().unwrap();
                let sender = WhepEgress::with_host_candidate(local);
                let mut receiver = Session::new(&SessionConfig::ingest(), Instant::now());
                receiver.add_host_candidate(remote).unwrap();
                let offer = receiver
                    .create_recv_offer(&[MediaKind::Video, MediaKind::Audio])
                    .unwrap();
                let answer = sender
                    .accept_session(&offer, PreviewCodec::H264, media)
                    .unwrap();
                receiver.accept_answer(&answer.sdp_answer).unwrap();
                let pt = |codec: &str| -> u8 {
                    answer
                        .sdp_answer
                        .lines()
                        .find_map(|line| {
                            let (pt, name) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
                            name.eq_ignore_ascii_case(codec)
                                .then(|| pt.parse().unwrap())
                        })
                        .expect("negotiated codec")
                };
                Self {
                    sender,
                    receiver,
                    id: answer.transport.session_id,
                    local,
                    remote,
                    video_pt: pt("H264/90000"),
                    audio_pt: pt("opus/48000/2"),
                    video: vec![],
                    audio: vec![],
                    opus: vec![],
                }
            }

            fn drive(&mut self, now: Instant) {
                for (_, dst, bytes) in self.sender.drive_egress(&self.id, now).unwrap() {
                    assert_eq!(dst, self.remote);
                    self.receiver
                        .handle_datagram(self.local, self.remote, &bytes, now)
                        .unwrap();
                }
                self.receiver.handle_timeout(now).unwrap();
                for _ in 0..256 {
                    let Some((_, dst, bytes)) = self.receiver.poll_transmit(now) else {
                        break;
                    };
                    assert_eq!(dst, self.local);
                    self.sender
                        .handle_datagram(&self.id, self.remote, self.local, &bytes, now)
                        .unwrap();
                }
                while let Some(pkt) = self.receiver.take_received_rtp() {
                    assert_ne!(pkt.payload.len(), 0);
                    if pkt.payload_type == self.video_pt {
                        if pkt.marker {
                            self.video.push(pkt.timestamp);
                        }
                    } else {
                        assert_eq!(pkt.payload_type, self.audio_pt);
                        self.audio.push(pkt.timestamp);
                        self.opus.push((pkt.timestamp, pkt.payload.clone()));
                    }
                }
            }
        }

        #[test]
        fn shared_focus_late_join_and_pli_are_receiver_local() {
            use multiview_control::WhepScope;
            use multiview_preview::whep::transport::PreviewMediaSource;
            let provider = super::focus_provider();
            let subscribe = || {
                provider
                    .media_for(&WhepScope::Program, PreviewCodec::H264, true)
                    .unwrap()
            };
            let first = subscribe();
            let second = subscribe();
            let slow = subscribe();
            let stalled = slow.feed();
            let mut a = Link::new(&first);
            let mut b = Link::new(&second);
            let mut now = Instant::now();
            for _ in 0..500 {
                a.drive(now);
                b.drive(now);
                now += Duration::from_millis(2);
            }
            assert!(a.receiver.is_connected() && b.receiver.is_connected());
            let mut viewers = vec![first, slow];
            let mut keyframes = Vec::new();
            let observer = subscribe();
            let feed = observer.feed();
            viewers.push(observer);
            for i in 0..=65 {
                // Start feeding the second connected peer mid-GOP.
                if i == 5 {
                    viewers.push(Arc::clone(&second));
                }
                if i == 36 {
                    assert!(b.receiver.request_video_keyframe(now));
                    b.drive(now);
                }
                let mut polls = 0;
                super::super::pump_media(&viewers, now + Duration::from_secs(1), || {
                    polls += 1;
                    now
                });
                assert_eq!(polls, 1);
                let sample = feed.pop().unwrap();
                assert_eq!(sample.rtp_timestamp, i * 6000);
                if sample.keyframe {
                    keyframes.push(i);
                }
                for _ in 0..67 {
                    a.drive(now);
                    b.drive(now);
                    now += Duration::from_millis(1);
                }
            }
            assert_eq!(keyframes, [0, 30, 60]);
            assert_eq!(a.video, (0..=65).map(|i| i * 6000).collect::<Vec<_>>());
            assert_eq!(b.video.first(), Some(&(30 * 6000)));
            assert!(b.video.contains(&(35 * 6000)));
            assert!(
                !b.video.contains(&(45 * 6000)),
                "PLI gate must suppress deltas"
            );
            assert!(b.video.contains(&(60 * 6000)));
            assert_eq!(
                std::iter::from_fn(|| stalled.pop())
                    .map(|s| s.rtp_timestamp)
                    .collect::<Vec<_>>(),
                [63 * 6000, 64 * 6000, 65 * 6000]
            );
        }

        #[test]
        fn shared_bytes_survive_first_viewer_release() {
            use multiview_control::WhepScope;
            use multiview_preview::whep::transport::PreviewMediaSource;
            let p = super::focus_provider();
            let mut viewers: Vec<_> = (0..2)
                .map(|_| {
                    p.media_for(&WhepScope::Program, PreviewCodec::H264, false)
                        .unwrap()
                })
                .collect();
            let a = viewers[0].feed();
            let b = viewers[1].feed();
            let now = Instant::now();
            let next = super::super::pump_media(&viewers, now + Duration::from_secs(1), || now);
            let first = a.pop().unwrap();
            let second = b.pop().unwrap();
            assert!(Arc::ptr_eq(&first.data, &second.data));
            drop(viewers.remove(0));
            super::super::pump_media(&viewers, next + Duration::from_secs(1), || next);
            assert!(a.pop().is_none());
            let sample = b.pop().unwrap();
            assert_eq!(sample.rtp_timestamp, 6000);
            assert!(!sample.keyframe);
        }

        fn receive(wake_ms: u32) -> Link {
            let tap = ProgramAudioSlot::new();
            let slot = crate::preview::program_slot();
            slot.store(Some(Arc::new(quadrant_image(320, 180))));
            let media = SlotMediaSource::new(PreviewCodec::H264, SlotReader::Program(slot), true);
            let mut audio = super::PreviewOpusEncoder::default();
            let mut link = Link::new(&media);
            let mut now = Instant::now();
            for _ in 0..500 {
                link.drive(now);
                now += Duration::from_millis(2);
            }
            assert!(link.receiver.is_connected());
            // Include the endpoint sample at 2 s, then drain transport only.
            for ms in 0..2500 {
                if ms <= 2000 {
                    if ms % 20 == 0 {
                        assert!(!tap.push(pcm_block(0.1)));
                    }
                    if ms % wake_ms == 0 {
                        audio.drain(&tap, [&media]);
                        media.pump_once(now);
                    }
                }
                link.drive(now);
                now += Duration::from_millis(1);
            }
            link
        }

        /// 20 ms of stereo 48 kHz: the sum of `tones` (Hz) at amplitude 0.2
        /// each, from sample `n0`.
        fn tones_block(tones: &[f64], n0: usize) -> multiview_audio::AudioBlock {
            let mut v = Vec::with_capacity(960 * 2);
            for n in n0..n0 + 960 {
                let t = f64::from(u32::try_from(n).unwrap()) / 48_000.0;
                let x: f64 = tones
                    .iter()
                    .map(|hz| 0.2 * (2.0 * std::f64::consts::PI * hz * t).sin())
                    .sum();
                #[allow(clippy::cast_possible_truncation, clippy::as_conversions)]
                let x = x as f32;
                v.extend([x, x]);
            }
            multiview_audio::AudioBlock::from_interleaved(
                multiview_audio::AudioFormat::new(48_000, multiview_audio::ChannelLayout::Stereo),
                v,
            )
            .unwrap()
        }

        fn goertzel(x: &[f64], hz: f64) -> f64 {
            let w = 2.0 * std::f64::consts::PI * hz / 48_000.0;
            let (mut s1, mut s2) = (0.0, 0.0);
            for &v in x {
                let s0 = v + 2.0 * w.cos() * s1 - s2;
                s2 = s1;
                s1 = s0;
            }
            let n = f64::from(u32::try_from(x.len()).unwrap());
            (s1 * s1 + s2 * s2 - 2.0 * w.cos() * s1 * s2).sqrt() * 2.0 / n
        }

        /// Review gap (lead Q4): a real WebRTC peer (str0m: ICE, DTLS, SRTP,
        /// only the datagram link in memory) views a mix-minus return
        /// output's WHEP session, receives its Opus over SRTP and decodes it:
        /// the contributor's tone is absent, the others are present. The
        /// programme (contributor + others) is pushed alongside on the same
        /// provider, so a mis-route would carry the contributor.
        #[test]
        fn a_real_peer_on_a_return_output_never_hears_its_contributor() {
            const CONTRIBUTOR: f64 = 700.0;
            const OTHERS: f64 = 1_900.0;
            use multiview_control::WhepScope;
            let mut provider = super::focus_provider();
            let program_tap = provider.program_audio.clone().unwrap();
            let taps = crate::preview::ReturnAudioTaps::default();
            provider.returns = taps.clone();
            let slots = taps.publish(1, [("return-a".to_owned(), 0)]);
            let media = provider
                .media_for(
                    &WhepScope::Output("return-a".into()),
                    PreviewCodec::H264,
                    true,
                )
                .unwrap();
            let mut link = Link::new(&media);
            let mut now = Instant::now();
            for _ in 0..500 {
                link.drive(now);
                now += Duration::from_millis(2);
            }
            assert!(link.receiver.is_connected(), "ICE + DTLS completed");
            let mut program_audio = super::PreviewOpusEncoder::default();
            let mut return_audio = super::super::ReturnOpusEncoders::default();
            for block in 0..100 {
                let n0 = block * 960;
                let _ = program_tap.push(tones_block(&[CONTRIBUTOR, OTHERS], n0));
                let _ = slots[0].push(tones_block(&[OTHERS], n0));
                return_audio.drain(&taps, &[media.as_ref()]);
                program_audio.drain(&program_tap, [media.as_ref()]);
                media.pump_once(now);
                for _ in 0..20 {
                    link.drive(now);
                    now += Duration::from_millis(1);
                }
            }
            for _ in 0..200 {
                link.drive(now);
                now += Duration::from_millis(1);
            }
            assert!(
                link.opus.len() > 80,
                "{} Opus packets over SRTP",
                link.opus.len()
            );
            let mut decoder =
                multiview_ffmpeg::OpusDecoder::new(multiview_core::time::Rational::new(1, 48_000))
                    .unwrap();
            let mut left = Vec::new();
            for (stamp, data) in &link.opus {
                decoder.push(data, Some(i64::from(*stamp))).unwrap();
                while let Some(block) = decoder.receive_block().unwrap() {
                    left.extend(block.interleaved.chunks(2).map(|c| f64::from(c[0])));
                }
            }
            let span = &left[9_600..left.len() - 960];
            let (contributor, others) = (goertzel(span, CONTRIBUTOR), goertzel(span, OTHERS));
            eprintln!("real peer: contributor {contributor:.4}, others {others:.4}");
            assert!(others > 0.1, "the others are heard: {others}");
            assert!(
                contributor < 0.01,
                "the contributor is absent: {contributor}"
            );
        }

        #[test]
        fn native_peer_receives_one_second_per_second_on_both_rtp_clocks() {
            for wake in [1, 20, 100] {
                let link = receive(wake);
                // At 100 ms the sampler skips every third slot; it must not
                // squeeze two seconds of media into 20 video periods.
                let expected: Vec<_> = if wake == 100 {
                    (0..=20).map(|i| i * 3 / 2 * 6000).collect()
                } else {
                    (0..=30).map(|i| i * 6000).collect()
                };
                assert_eq!(link.video, expected, "{wake} ms");
                assert_eq!(link.audio.len(), 101, "{wake} ms");
                // Opus encoder priming can start just below zero (mod 2^32).
                for (i, ts) in link.audio.iter().enumerate() {
                    assert_eq!(
                        ts.wrapping_sub(link.audio[0]),
                        u32::try_from(i).unwrap() * 960,
                        "{wake} ms"
                    );
                }
                // All three cadences share a video and audio boundary every
                // 200 ms. Compare their progress without assuming equal origins.
                for i in 0..=10 {
                    let video = link.video[i * if wake == 100 { 2 } else { 3 }];
                    let audio = link.audio[i * 10].wrapping_sub(link.audio[0]);
                    assert_eq!(video * 48, audio * 90, "{wake} ms, boundary {i}");
                }
            }
        }
    }

    #[test]
    fn static_h264_at_fifty_wakes_per_second_is_capped_at_fifteen() {
        if super::preview_encoder(VideoCodec::H264).is_none() {
            return;
        }
        let img = std::sync::Arc::new(quadrant_image(640, 360));
        let slot = crate::preview::program_slot();
        slot.store(Some(img));
        let media = SlotMediaSource::new(PreviewCodec::H264, SlotReader::Program(slot), false);
        let feed = media.feed();
        let start = std::time::Instant::now();
        let mut count = 0;
        for ms in (0..20_000).step_by(20) {
            media.pump_once(start + std::time::Duration::from_millis(ms));
            if let Some(sample) = feed.pop() {
                assert_eq!(sample.rtp_timestamp, count * 6_000);
                count += 1;
            }
        }
        eprintln!("H264 workload count={count}, wall={:?}", start.elapsed());
        assert_eq!(count, 300);
    }

    #[test]
    fn program_audio_opus_encodes_to_the_audio_feed_when_opus_negotiated() {
        // ITEM-2 of PR #141: with Opus negotiated AND a program-audio tap, the
        // WHEP media source drains the tap, Opus-encodes the post-loudnorm PCM,
        // and the resulting frames reach the audio feed the transport drains.
        let tap = ProgramAudioSlot::new();
        let media = program_media(true, true);
        let audio_feed = media
            .audio_feed()
            .expect("an Opus offer wires an audio feed");

        // Feed several 20 ms blocks (>1 so libopus surely emits at least one
        // packet) and pump.
        for _ in 0..10 {
            let _ = tap.push(pcm_block(0.1));
        }
        PreviewOpusEncoder::default().drain(&tap, [&media]);

        let mut opus_frames = 0usize;
        while let Some(sample) = audio_feed.pop() {
            assert_eq!(sample.kind, SampleKind::Audio, "audio-tagged");
            assert!(!sample.data.is_empty(), "a real Opus payload");
            opus_frames += 1;
        }
        assert!(
            opus_frames >= 1,
            "the program PCM was Opus-encoded onto the audio feed"
        );
        assert!(tap.is_empty(), "pump drains the program tap");
    }

    #[test]
    fn no_audio_feed_without_opus_or_without_a_tap() {
        // ADR-P006 "no audio source ⇒ audio absent": a feed that can never be fed
        // is never held.
        let no_opus = program_media(false, true);
        assert!(
            no_opus.audio_feed().is_none(),
            "a video-only (no-Opus) offer leaves audio absent"
        );
        let no_tap = program_media(true, false);
        assert!(
            no_tap.audio_feed().is_none(),
            "an Opus offer with no program-audio tap leaves audio absent"
        );
    }

    #[test]
    fn fan_program_audio_clones_to_every_audio_session_and_drains_the_shared_tap() {
        use multiview_control::WhepScope;
        let tap = ProgramAudioSlot::new();
        let mut audio = PreviewOpusEncoder::default();
        let provider = focus_provider();
        let a = provider
            .media_for(&WhepScope::Program, PreviewCodec::H264, true)
            .unwrap();
        let b = provider
            .media_for(
                &WhepScope::Output("program".into()),
                PreviewCodec::Vp8,
                true,
            )
            .unwrap();
        let video = provider
            .media_for(&WhepScope::Input("camera".into()), PreviewCodec::H264, true)
            .unwrap();
        let left = a.audio_feed().unwrap();
        let right = b.audio_feed().unwrap();
        for _ in 0..3 {
            assert!(!tap.push(pcm_block(0.1)));
        }
        audio.drain(&tap, [a.as_ref(), video.as_ref(), b.as_ref()]);
        assert!(tap.is_empty());
        assert!(video.audio_feed().is_none());
        for _ in 0..3 {
            let packet = left.pop().unwrap();
            let other = right.pop().unwrap();
            assert_eq!(packet.rtp_timestamp, other.rtp_timestamp);
            assert!(std::sync::Arc::ptr_eq(&packet.data, &other.data));
        }
        assert!(left.pop().is_none() && right.pop().is_none());
        assert_eq!(audio.opens, 1);
    }

    #[test]
    fn an_output_with_a_mix_minus_return_hears_its_return_not_the_program() {
        use multiview_control::WhepScope;
        let mut provider = focus_provider();
        let program_tap = provider.program_audio.clone().unwrap();
        let taps = crate::preview::ReturnAudioTaps::default();
        provider.returns = taps.clone();
        let slots = taps.publish(1, [("return-a".to_owned(), 0)]);
        let ret = provider
            .media_for(
                &WhepScope::Output("return-a".into()),
                PreviewCodec::H264,
                true,
            )
            .unwrap();
        let plain = provider
            .media_for(&WhepScope::Output("plain".into()), PreviewCodec::H264, true)
            .unwrap();
        let program = provider
            .media_for(&WhepScope::Program, PreviewCodec::H264, true)
            .unwrap();
        let (ret_feed, plain_feed, program_feed) = (
            ret.audio_feed().unwrap(),
            plain.audio_feed().unwrap(),
            program.audio_feed().unwrap(),
        );
        let mut program_audio = PreviewOpusEncoder::default();
        let mut return_audio = super::ReturnOpusEncoders::default();
        // Nothing listening to the return yet: its tap drains, nothing opens.
        let _ = slots[0].push(pcm_block(0.3));
        return_audio.drain(&taps, &[plain.as_ref(), program.as_ref()]);
        assert!(slots[0].is_empty());
        assert_eq!(return_audio.encoders[0].1.opens, 0);
        for _ in 0..3 {
            let _ = program_tap.push(pcm_block(0.1));
            let _ = slots[0].push(pcm_block(0.3));
        }
        let sessions = [ret.as_ref(), plain.as_ref(), program.as_ref()];
        program_audio.drain(&program_tap, sessions);
        return_audio.drain(&taps, &sessions);
        let (mut from_return, mut from_program) = (0, 0);
        while let Some(packet) = ret_feed.pop() {
            from_return += 1;
            // Never one of the program's packets.
            let other = plain_feed.pop().unwrap();
            assert!(!std::sync::Arc::ptr_eq(&packet.data, &other.data));
            let same = program_feed.pop().unwrap();
            assert!(std::sync::Arc::ptr_eq(&other.data, &same.data));
            from_program += 1;
        }
        assert_eq!((from_return, from_program), (3, 3));
        assert_eq!(return_audio.encoders[0].1.opens, 1);
        assert_eq!(program_audio.opens, 1);
        // No return declared (a new run publishes none): no encoder at all.
        let _ = taps.publish(0, std::iter::empty());
        return_audio.drain(&taps, &sessions);
        assert!(return_audio.encoders.is_empty());
    }

    #[test]
    fn fan_program_audio_drains_the_tap_even_with_only_video_sessions() {
        let tap = ProgramAudioSlot::new();
        let mut audio = PreviewOpusEncoder::default();
        for _ in 0..5 {
            let _ = tap.push(pcm_block(0.2));
        }
        audio.drain(&tap, [&program_media(false, true)]);
        assert!(tap.is_empty());
        assert_eq!(audio.opens, 0);
    }

    #[test]
    fn shared_opus_decodes_across_partial_join_stall_release_and_idle_reset() {
        use multiview_core::time::Rational;
        use multiview_ffmpeg::OpusDecoder;
        let tap = ProgramAudioSlot::new();
        let mut audio = PreviewOpusEncoder::default();
        let first = program_media(true, true);
        let late = program_media(true, true);
        let slow = program_media(true, true);
        let a = first.audio_feed().unwrap();
        let b = late.audio_feed().unwrap();
        let stalled = slow.audio_feed().unwrap();
        let mut decoders = [(); 2].map(|()| OpusDecoder::new(Rational::new(1, 48_000)).unwrap());
        let mut decoded = [0; 2];
        let mut energy = [0.0_f32; 2];
        let half = || {
            let fmt = AudioFormat::new(48_000, ChannelLayout::Stereo);
            let pcm = (0..480_u16)
                .flat_map(|i| [(f32::from(i) * std::f32::consts::PI / 24.0).sin() * 0.4; 2])
                .collect();
            AudioBlock::from_interleaved(fmt, pcm).unwrap()
        };
        let mut start = None;
        for i in 0..150_u32 {
            assert!(!tap.push(half()));
            audio.drain(
                &tap,
                [&first, &slow].into_iter().chain((i > 47).then_some(&late)),
            );
            assert!(a.pop().is_none() && b.pop().is_none());
            assert!(!tap.push(half()));
            audio.drain(
                &tap,
                [&first, &slow]
                    .into_iter()
                    .chain((i >= 47).then_some(&late)),
            );
            let packet = a.pop().unwrap();
            let epoch = *start.get_or_insert(packet.rtp_timestamp);
            assert_eq!(packet.rtp_timestamp.wrapping_sub(epoch), i * 960);
            let joined = b.pop();
            assert_eq!(joined.is_some(), i >= 47);
            if let Some(other) = &joined {
                assert!(std::sync::Arc::ptr_eq(&packet.data, &other.data));
                assert_eq!(packet.rtp_timestamp, other.rtp_timestamp);
            }
            for (idx, sample) in std::iter::once(packet).chain(joined).enumerate() {
                decoders[idx]
                    .push(&sample.data, Some(i64::from(sample.rtp_timestamp)))
                    .unwrap();
                while let Some(block) = decoders[idx].receive_block().unwrap() {
                    decoded[idx] += block.interleaved.len() / 2;
                    energy[idx] += block.interleaved.iter().map(|x| x * x).sum::<f32>();
                }
            }
        }
        assert_eq!(decoded, [150 * 960, 103 * 960]);
        assert!(energy.iter().all(|e| *e > 100.0));
        let epoch = start.unwrap();
        for i in 142..150 {
            assert_eq!(
                stalled.pop().unwrap().rtp_timestamp,
                epoch.wrapping_add(i * 960)
            );
        }
        assert!(stalled.pop().is_none());
        drop(first);
        assert!(!tap.push(pcm_block(0.1)));
        audio.drain(&tap, [&late]);
        assert_eq!(
            b.pop().unwrap().rtp_timestamp,
            epoch.wrapping_add(150 * 960)
        );
        assert!(a.pop().is_none() && stalled.pop().is_none());
        assert_eq!(audio.opens, 1);
        assert!(!tap.push(half()));
        audio.drain(&tap, [&late]);
        assert!(!tap.push(half()));
        audio.drain(&tap, []);
        assert!(tap.is_empty() && audio.inner.is_none());
        assert!(!tap.push(half()));
        audio.drain(&tap, [&late]);
        assert!(b.pop().is_none());
        assert!(!tap.push(half()));
        audio.drain(&tap, [&late]);
        assert_eq!(b.pop().unwrap().rtp_timestamp, epoch);
        assert_eq!(audio.opens, 2);
    }

    #[test]
    fn a_stalled_audio_consumer_never_blocks_the_pump_or_grows_memory() {
        // INVARIANT #10: a WHEP audio consumer that never drains its feed (a
        // stalled/absent browser) must NEVER back-pressure the pump or grow
        // memory. Push far more program blocks than any ring depth and pump
        // repeatedly WITHOUT draining the audio feed; this stays bounded + fast.
        let tap = ProgramAudioSlot::new();
        let media = program_media(true, true);
        // Hold the feed but never pop it (the stalled consumer).
        let _held_feed = media.audio_feed().unwrap();
        let mut audio = PreviewOpusEncoder::default();
        let started = std::time::Instant::now();
        for _ in 0..2_000 {
            let _ = tap.push(pcm_block(0.1));
            audio.drain(&tap, [&media]);
            media.pump_once(Instant::now());
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "pumping into a drop-oldest feed never blocks on a stalled consumer"
        );
        assert!(
            tap.is_empty(),
            "each pump drains the bounded tap (never grows)"
        );
    }

    /// A no-op preview media source for the egress `accept_session` in these
    /// wiring tests (the relay candidate is what we assert, not media flow).
    pub(super) fn dummy_media() -> std::sync::Arc<DummyMedia> {
        std::sync::Arc::new(DummyMedia)
    }

    pub(super) struct DummyMedia;

    impl multiview_preview::whep::transport::PreviewMediaSource for DummyMedia {
        fn codec(&self) -> multiview_preview::whep::PreviewCodec {
            multiview_preview::whep::PreviewCodec::H264
        }
        fn feed(&self) -> multiview_preview::whep::transport::SampleFeed {
            multiview_preview::whep::transport::sample_feed(1).1
        }
        fn audio_feed(&self) -> Option<multiview_preview::whep::transport::SampleFeed> {
            None
        }
    }
}
