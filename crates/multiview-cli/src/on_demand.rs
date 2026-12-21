//! One independent session worker, with no program clock or consuming reads.
pub(crate) mod delivery;
pub use delivery::SourceHlsRun;
use multiview_output::hls::on_demand::{HardwareBudget, HardwareLease, TickClock, TickStep};
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ffmpeg_next::format::Pixel;
use ffmpeg_next::util::frame::Video;
use multiview_audio::store::AudioStore;
use multiview_compositor::pipeline::{CanvasColor, Nv12Image};
use multiview_core::frame::FrameMeta;
use multiview_core::pixel::PixelFormat;
use multiview_core::time::{MediaTime, Rational};
use multiview_ffmpeg::codec::{candidate_encoders, VideoCodec};
use multiview_ffmpeg::decode_stream::DecodedVideoFrame;
use multiview_ffmpeg::encode_options::{preview_h264_options, CodecOptions};
use multiview_ffmpeg::{EncodedPacket, ScaleSpec, Scaler};
use multiview_hal::LoadSource;
use multiview_output::hls::on_demand::{
    SessionFactory, SessionHandle, SessionLimits, PLAYLIST, SEGMENT_PREFIX,
};
use multiview_output::sink::{
    AudioEncodeConfig, EncodeConfig, MuxStream, PacketMuxSink, PacketSource, ProgramEncoder,
};
use multiview_output::SharedEpoch;

use crate::live_sources::SharedStores;

/// Canonical audio rate. 24, 25 and 30 fps all divide it exactly, so audio
/// stays locked to the tick counter with no remainder to accumulate.
const AUDIO_RATE: u32 = 48_000;
const AUDIO_BIT_RATE: usize = 128_000;
/// Encoder threads of one software session.
const SOFTWARE_THREADS: &str = "2";
/// How long a session waits for a source's first frame before using black.
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(1);
/// The picture of a source with no frames at all (an audio-only source).
const BLACK_SIZE: (u32, u32) = (1280, 720);
/// The audio route slot a session finds source audio through.
pub type AudioRouteSlot =
    Arc<multiview_framestore::SwapCell<Option<Arc<crate::audio::AudioControlHandle>>>>;
/// What sessions read media from.
pub struct OnDemandMedia {
    /// The live per-source frame stores.
    pub stores: SharedStores,
    /// Source audio. Empty when the run has no program audio.
    pub audio: AudioRouteSlot,
    /// Whether the program encoder holds a hardware session.
    pub program_uses_hardware: bool,
}
impl From<OnDemandMedia> for EncodeFactory {
    fn from(media: OnDemandMedia) -> Self {
        Self::new(media.stores, media.audio, media.program_uses_hardware)
    }
}

/// Encodes sessions from the live stores.
pub struct EncodeFactory {
    stores: SharedStores,
    audio: AudioRouteSlot,
    hardware: HardwareBudget,
    demand: Option<multiview_control::SharedSourceDemand>,
    probe: OnceLock<Box<dyn LoadSource + Send + Sync>>,
}

impl EncodeFactory {
    /// A factory over the run's stores and audio slot.
    #[must_use]
    pub fn new(stores: SharedStores, audio: AudioRouteSlot, program_hardware: bool) -> Self {
        Self {
            stores,
            audio,
            hardware: HardwareBudget::new(program_hardware),
            demand: crate::source_demand::installed_control_demand(),
            probe: OnceLock::new(),
        }
    }

    /// Bind to a particular live ingest run instead of the installed default.
    #[must_use]
    pub fn with_demand(mut self, demand: multiview_control::SharedSourceDemand) -> Self {
        self.demand = Some(demand);
        self
    }

    fn measured(&self) -> Option<u32> {
        let probe = self
            .probe
            .get_or_init(crate::system_metrics::default_load_source);
        probe
            .poll()
            .iter()
            .filter_map(|load| load.nvenc_session_count)
            .reduce(u32::saturating_add)
    }

    fn latest(&self, source_id: &str) -> Option<Arc<Nv12Image>> {
        let stores = self.stores.load();
        stores.get(source_id)?.slot().load()
    }

    /// The source's first frame, waiting briefly for a producer that is
    /// still connecting.
    fn first_frame(&self, session: &SessionHandle) -> Option<Arc<Nv12Image>> {
        let started = Instant::now();
        loop {
            session.beat();
            if let Some(frame) = self.latest(session.source_id()) {
                return Some(frame);
            }
            if session.cancelled() || started.elapsed() >= FIRST_FRAME_WAIT {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Open the best encoder allowed now. Hardware is skipped unless the
    /// program keeps its reserve; software is always the fallback.
    fn open(
        &self,
        config: &EncodeConfig,
        limits: &SessionLimits,
    ) -> Result<(Option<HardwareLease>, String, ProgramEncoder), String> {
        let mut failures = Vec::new();
        for name in session_encoders() {
            let hardware = name.ends_with("_nvenc");
            if hardware && !limits.hardware_allowed {
                continue;
            }
            let lease = if hardware {
                match self.hardware.acquire(
                    limits.max_hardware_sessions,
                    limits.hardware_session_ceiling,
                    limits.hardware_reserved_sessions,
                    || self.measured(),
                ) {
                    Some(lease) => Some(lease),
                    None => continue,
                }
            } else {
                None
            };
            let named = EncodeConfig {
                codec_name: name.to_owned(),
                format: crate::pipeline::encoder_input_format(name),
                ..config.clone()
            };
            let options = session_options(name, limits)?;
            match ProgramEncoder::with_options(&named, &options) {
                Ok(encoder) => return Ok((lease, name.to_owned(), encoder)),
                Err(error) => failures.push(format!("{name}: {error}")),
            }
        }
        Err(format!("no encoder could open ({})", failures.join("; ")))
    }
}

/// Encoders to try, best first. H.264 where this build has one, else the
/// LGPL MPEG-2 the program falls back to.
fn session_encoders() -> Vec<&'static str> {
    let mut names = candidate_encoders(VideoCodec::H264);
    names.extend(candidate_encoders(VideoCodec::Mpeg2Video));
    // Only admit measured NVENC, or the build-approved software fallbacks.
    names.retain(|name| {
        matches!(*name, "h264_nvenc" | "libx264" | "mpeg2video")
            && ffmpeg_next::encoder::find_by_name(name).is_some()
    });
    names
}

fn session_options(name: &str, limits: &SessionLimits) -> Result<CodecOptions, String> {
    let gop = gop_frames(limits).to_string();
    let options = if name.contains("264") {
        preview_h264_options(name, Rational::new(i64::from(limits.fps), 1))
    } else {
        CodecOptions::new()
    };
    // Later keys replace earlier ones: the keyframe interval is the segment.
    let options = options.try_set("g", &gop).map_err(|e| e.to_string())?;
    // A software session shares the host with the output clock: it gets a
    // fixed share of the CPU, not one thread per core.
    let options = if name.ends_with("_nvenc") {
        options
    } else {
        options
            .try_set("threads", SOFTWARE_THREADS)
            .map_err(|e| e.to_string())?
    };
    // The sink cuts a segment at every keyframe, so scene-cut keyframes would
    // make segment length depend on the picture. Each encoder spells "off"
    // differently: x264 takes 0, libavcodec's MPEG encoders a huge threshold.
    match name {
        "libx264" => options.try_set("sc_threshold", "0"),
        "mpeg2video" => options.try_set("sc_threshold", "1000000000"),
        _ => Ok(options),
    }
    .map_err(|e| e.to_string())
}

fn gop_frames(limits: &SessionLimits) -> u32 {
    limits.fps.saturating_mul(limits.segment_seconds).max(1)
}

/// The source's audio, read beside the program bus.
struct AudioReader {
    store: Arc<AudioStore>,
    position: i64,
    frames_per_tick: usize,
}

impl AudioReader {
    /// Read `ticks` ticks of audio and encode it.
    fn encode(
        &mut self,
        ticks: u64,
        encoder: &mut ProgramEncoder,
        out: &mut VecDeque<EncodedPacket>,
    ) -> Result<(), String> {
        // Never enqueue unbounded AAC catch-up after host suspension. Restart
        // the private stream instead of splicing two different timelines.
        if ticks > u64::from(AUDIO_RATE) / u64::try_from(self.frames_per_tick).unwrap_or(1).max(1) {
            return Err("source audio fell more than a second behind".to_owned());
        }
        self.position = self.store.clamp_to_window(self.position);
        for _ in 0..ticks {
            let frames = self.frames_per_tick;
            let block = self.store.peek(self.position, frames);
            out.extend(
                encoder
                    .encode_audio_interleaved(block.interleaved(), frames)
                    .map_err(|e| e.to_string())?,
            );
            self.position = self
                .position
                .saturating_add(i64::try_from(frames).unwrap_or(0));
        }
        Ok(())
    }
}

/// Even NV12 dimensions, preserving aspect without upscaling small tiles.
fn session_dims(width: u32, height: u32, edge: u32) -> (u32, u32) {
    let longest = width.max(height).max(1);
    let scale = |side| {
        let scaled = u64::from(side) * u64::from(longest.min(edge)) / u64::from(longest);
        u32::try_from(scaled).unwrap_or(edge).max(2) & !1
    };
    (scale(width), scale(height))
}

/// Fits source frames of any size to the session's fixed picture.
struct Fitter {
    size: (u32, u32),
    scaler: Option<Scaler>,
}

impl Fitter {
    fn fit(&mut self, image: &Nv12Image) -> Result<DecodedVideoFrame, String> {
        let video = crate::pipeline::nv12_to_video(image).map_err(|e| e.to_string())?;
        let frame = if (image.width(), image.height()) == self.size {
            video
        } else {
            self.scale(&video)?
        };
        Ok(DecodedVideoFrame {
            meta: FrameMeta {
                pts: MediaTime::ZERO,
                width: self.size.0,
                height: self.size.1,
                format: PixelFormat::Nv12,
                color: image.color(),
            },
            frame,
            raw_pts: None,
            a53_cc: None,
            alpha: None,
        })
    }

    fn scale(&mut self, video: &Video) -> Result<Video, String> {
        let src = ScaleSpec::new(Pixel::NV12, video.width(), video.height());
        let dst = ScaleSpec::new(Pixel::NV12, self.size.0, self.size.1);
        if self.scaler.as_ref().is_none_or(|s| s.source() != src) {
            self.scaler = Some(Scaler::new(src, dst).map_err(|e| e.to_string())?);
        }
        self.scaler
            .as_mut()
            .ok_or_else(|| "scaler unavailable".to_owned())?
            .run(video)
            .map_err(|e| e.to_string())
    }
}

/// The whole encode as a packet source: the sink's pull drives the ticks.
struct TickSource<'a> {
    factory: &'a EncodeFactory,
    session: &'a SessionHandle,
    encoder: ProgramEncoder,
    clock: TickClock,
    started: Instant,
    fitter: Fitter,
    audio: Option<AudioReader>,
    last: Arc<Nv12Image>,
    pending: VecDeque<EncodedPacket>,
    finished: bool,
}

impl TickSource<'_> {
    fn tick(&mut self) -> Result<(), String> {
        let (tick, skipped) = match self.clock.step(self.started.elapsed()) {
            TickStep::Wait(wait) => {
                std::thread::sleep(wait);
                return Ok(());
            }
            TickStep::Emit { tick, skipped } => (tick, skipped),
        };
        self.session.beat();
        if skipped > 0 {
            self.session.add_dropped(skipped);
        }
        if let Some(frame) = self.factory.latest(self.session.source_id()) {
            self.last = frame;
        }
        let frame = self.fitter.fit(&self.last)?;
        // Video first: the sink drops audio until the first keyframe opens
        // a segment.
        self.pending.extend(
            self.encoder
                .encode_frame_at(frame, tick)
                .map_err(|e| e.to_string())?,
        );
        if let Some(audio) = self.audio.as_mut() {
            audio.encode(
                skipped.saturating_add(1),
                &mut self.encoder,
                &mut self.pending,
            )?;
        }
        self.session.add_frame();
        Ok(())
    }
}

impl PacketSource for TickSource<'_> {
    fn next_packet(&mut self) -> multiview_output::Result<Option<EncodedPacket>> {
        loop {
            if let Some(packet) = self.pending.pop_front() {
                self.session
                    .add_bytes(u64::try_from(packet.len()).unwrap_or(0));
                return Ok(Some(packet));
            }
            if self.finished {
                return Ok(None);
            }
            if self.session.cancelled() {
                self.finished = true;
                self.pending
                    .extend(self.encoder.finish().unwrap_or_default());
                continue;
            }
            self.tick().map_err(multiview_output::Error::Output)?;
        }
    }
}

impl SessionFactory for EncodeFactory {
    fn run(&self, session: &SessionHandle) -> Result<(), String> {
        let limits = session.limits();
        let clock = TickClock::new(limits.fps).ok_or("unsupported source frame rate")?;
        // Hold demand through encoder teardown, including a stalled worker.
        let _demand = self
            .demand
            .as_ref()
            .map(|demand| {
                demand
                    .session_lease(session.source_id(), "source-hls")
                    .ok_or("source not in demand catalogue")
            })
            .transpose()?;
        let first = self.first_frame(session);
        if session.cancelled() {
            return Ok(());
        }
        let (width, height) = first
            .as_ref()
            .map_or(BLACK_SIZE, |f| (f.width(), f.height()));
        let (width, height) = session_dims(width, height, limits.max_longest_edge);
        let last = match first {
            Some(frame) => frame,
            None => Arc::new(
                Nv12Image::solid(
                    width,
                    height,
                    16,
                    128,
                    128,
                    CanvasColor::default().output_tag(),
                )
                .map_err(|e| e.to_string())?,
            ),
        };
        let store = self
            .audio
            .load()
            .as_ref()
            .and_then(|route| route.source_store(session.source_id()));
        let config = EncodeConfig {
            codec_name: String::new(),
            width,
            height,
            format: Pixel::YUV420P,
            cadence: Rational::new(i64::from(limits.fps), 1),
            gop: gop_frames(limits),
            bit_rate: limits.video_bit_rate,
            // A source with no audio stays video-only: see the design note.
            audio: store
                .is_some()
                .then(|| AudioEncodeConfig::aac(AUDIO_RATE, 2, AUDIO_BIT_RATE)),
            cuda_ordinal: None,
            color: Some(last.color()),
        };
        // Even an unwind before the move into TickSource must destroy the
        // encoder before returning its hardware slot (reverse local drop order).
        let (_lease, name, encoder) = self.open(&config, limits)?;
        session.set_encoder(&name);
        session.beat();
        let video_params = encoder.codec_params().clone();
        let video_base = encoder.time_base();
        let audio_params = encoder.audio_codec_params().cloned();
        let audio_base = encoder.audio_time_base();
        let frames_per_tick = usize::try_from(AUDIO_RATE / limits.fps.max(1)).unwrap_or(0);
        let audio = store.map(|store| AudioReader {
            position: store.peek_position(),
            store,
            frames_per_tick,
        });
        let mut source = TickSource {
            factory: self,
            session,
            encoder,
            clock,
            started: Instant::now(),
            fitter: Fitter {
                size: (width, height),
                scaler: None,
            },
            audio,
            last,
            pending: VecDeque::new(),
            finished: false,
        };
        let sink = PacketMuxSink::segment_live(
            session.dir(),
            format!("{SEGMENT_PREFIX}{}-", session.generation()),
            session.dir().join(PLAYLIST),
            limits.window_segments,
            SharedEpoch::new(),
        )
        .source_playlist(session.first_sequence());
        let audio_stream = audio_params
            .as_ref()
            .zip(audio_base)
            .map(|(params, base)| MuxStream::new(params, base));
        sink.run_av(
            &mut source,
            MuxStream::new(&video_params, video_base),
            audio_stream,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}
