//! Generic stream decoders that yield frames mapped onto [`multiview_core`] types.
//!
//! Where [`crate::decode::VideoDecoder`] is the minimal first-frame spike, the
//! decoders here are the pipeline-facing primitives: a [`StreamVideoDecoder`]
//! that pumps caller-supplied packets and yields NV12 host frames described by
//! [`multiview_core::frame::FrameMeta`], and a [`StreamAudioDecoder`] that yields
//! raw audio frames. Both pair with [`crate::demux::Demuxer`] (which supplies
//! the packets) and own their decoder context (`Send + !Sync`, freed in `Drop`
//! by `ffmpeg_next`).
//!
//! ## NV12-throughout (invariant #5)
//! Software decoders typically emit planar `YUV420P`. [`StreamVideoDecoder`]
//! transparently converts that to NV12 via an internal [`crate::scale::Scaler`]
//! (libswscale), so every frame leaving this layer is on the canonical NV12
//! timeline. A frame already in NV12/P010 passes through untouched.
//!
//! ## Timestamps are input time (invariants #1/#3)
//! [`DecodedVideoFrame::meta`]'s `pts` is the frame's raw stream PTS rebased to
//! nanoseconds **through the stream time-base only** — it is still *input* time.
//! The engine applies cross-source rebasing and the output clock re-stamps from
//! the tick counter; nothing here is fed to a muxer.

use ffmpeg::format::Pixel;
use ffmpeg::util::frame::{Audio, Video};
use ffmpeg_next as ffmpeg;

use multiview_core::color::ColorInfo;
use multiview_core::frame::FrameMeta;
use multiview_core::pixel::PixelFormat;
use multiview_core::time::{rescale, MediaTime, Rational};

use crate::codec_metadata::{PictureShape, ShapeCodec};
use crate::convert::{color_from_ff, from_ff_rational};
use crate::error::{FfmpegError, Result};
use crate::idr::NalFraming;
use crate::scale::{ScaleSpec, Scaler};

/// One decoded video frame: the NV12 (or P010) host pixels plus its pure
/// [`FrameMeta`] description.
pub struct DecodedVideoFrame {
    /// The decoded pixels as a host [`Video`] frame in NV12 (or P010 for 10-bit
    /// sources). Borrow planes via [`Video::data`]/[`Video::stride`].
    pub frame: Video,
    /// The pure-Rust metadata describing this frame. Its `pts` is already
    /// rescaled to the canonical nanosecond timeline.
    pub meta: FrameMeta,
    /// The **raw** best-effort presentation timestamp in the source stream's own
    /// time-base ticks (pre-rescale), or `None` when the decoder emitted no
    /// usable timestamp. This is the unwrap-domain value a downstream
    /// [`PtsNormalizer`](multiview_input::normalize::PtsNormalizer) needs to
    /// detect a 33-bit MPEG-TS / 32-bit RTP wrap; `meta.pts` has already been
    /// rescaled and cannot reveal the wrap. Sampled, never used to pace.
    pub raw_pts: Option<i64>,
    /// The embedded CEA-608/708 caption bytes (`AV_FRAME_DATA_A53_CC` side data)
    /// this frame carried, or [`None`] for the common no-caption frame.
    ///
    /// A53 captions are not a separate stream: they ride as side data on the
    /// decoded **video** frames (captions.md §2/§4). The side data does **not**
    /// survive a libswscale pixel-format conversion, so it is extracted here off
    /// the **raw** decoded frame, *before* [`Self::frame`] is converted to NV12 —
    /// this is the only place the runtime can reach it. A downstream embedded-CC
    /// [`CaptionDecoder`](crate::CaptionDecoder) feeds these bytes to `cc_dec`
    /// anchored at [`Self::raw_pts`]. Sampled, never paced (invariants #2/#10).
    pub a53_cc: Option<Vec<u8>>,
    /// The decoder's own pre-NV12 output frame when its pixel format carries
    /// straight alpha (`ProRes` 4444 `yuva444p10le`, `qtrle` `argb`, PNG `rgba`,
    /// `libvpx-vp9` `yuva420p`, ...), or [`None`] for every opaque format.
    ///
    /// The NV12 conversion drops alpha, so — like [`Self::a53_cc`] — it can
    /// only be reached here. It is the decoded `AVFrame` moved out of the
    /// decoder (a reference, never a pixel copy); a media player turns it
    /// into the full-resolution straight-alpha plane of an NV12+A image
    /// (ADR-0058, #391). Opaque sources pay nothing: the format check is one
    /// `match` and this stays `None`.
    pub alpha: Option<crate::alpha::AlphaSource>,
}

/// A video decoder that consumes caller-supplied packets and yields NV12 host
/// frames described by [`FrameMeta`].
pub struct StreamVideoDecoder {
    decoder: ffmpeg::decoder::Video,
    time_base: Rational,
    /// Lazily-built converter to NV12 (only when the decoder's output format is
    /// not already a canonical working format). Keyed implicitly by the source
    /// geometry/format it was built for; rebuilt on a mid-stream change.
    to_nv12: Option<Scaler>,
    /// Last emitted presentation time (ns). Feeds the genpts fallback so a frame
    /// that carries no usable timestamp still advances the timeline (invariant
    /// #3) — otherwise every such frame would map to 0 and a downstream PTS
    /// pacer would release the whole stream at once.
    last_pts_ns: Option<i64>,
    /// Inter-frame step (ns) used only by the genpts fallback in
    /// [`Self::next_pts`]. Defaults to the NTSC nominal (`1/29.97`); set from the
    /// stream's declared cadence via [`Self::with_declared_fps`] so 25/24 fps
    /// sources advance at their true rate rather than an NTSC-shaped guess.
    fallback_step_ns: i64,
    /// The concrete NVDEC `*_cuvid` decoder this was opened with (e.g.
    /// `"h264_cuvid"`), or [`None`] when it runs the software decoder. Lets the
    /// caller report which decode path is live (telemetry / the hardware
    /// validation check).
    hw_decoder_name: Option<&'static str>,
    /// The CUDA device context the cuvid decoder is bound to, when the hardware
    /// path is live. Held for the decoder's lifetime so the device outlives every
    /// decode + any [`transfer_hwframe_to_host`](crate::hwframe::transfer_hwframe_to_host)
    /// download. Freed synchronously in `Drop` on the decode thread (CLAUDE.md
    /// §7), never an async destructor. [`None`] on the software path.
    hw_device: Option<crate::hwframe::HwDeviceContext>,
    /// The NVDEC fused-resize target this decoder was opened with, when live.
    hw_resize: Option<crate::hwdecode::TileSize>,
    /// The size of the source picture when the decoder scales it.
    source_size: Option<(u32, u32)>,
    /// Watches the stream for a new picture size (hardware path only).
    shape: Option<ShapeWatch>,
    /// The last frames of a decoder that was replaced, still to be handed out.
    drained: std::collections::VecDeque<Video>,
}

/// What is needed to replace a decoder when the picture size changes.
struct ShapeWatch {
    codec: ShapeCodec,
    seen: Option<PictureShape>,
    /// The stream's parameters without extradata: its sequence header is the
    /// one of the old size, and the packets carry their own.
    parameters: ffmpeg::codec::Parameters,
    resident: bool,
}

/// The codec of a video stream whose packets carry their own sequence headers in
/// a form [`PictureShape`] reads.
fn in_band_codec(parameters: &ffmpeg::codec::Parameters) -> Option<ShapeCodec> {
    match (
        parameters.id(),
        crate::demux::stream_framing(parameters).map(|(_, framing)| framing),
    ) {
        (ffmpeg::codec::Id::H264, Some(NalFraming::AnnexB)) => Some(ShapeCodec::H264),
        (ffmpeg::codec::Id::HEVC, Some(NalFraming::AnnexB)) => Some(ShapeCodec::Hevc),
        (ffmpeg::codec::Id::MPEG2VIDEO, _) => Some(ShapeCodec::Mpeg2),
        _ => None,
    }
}

/// Whether the packets of this video stream describe the picture themselves, so
/// a decoder can start at any keyframe without the stream's own parameters.
#[must_use]
pub fn in_band_headers(parameters: &ffmpeg::codec::Parameters) -> bool {
    in_band_codec(parameters).is_some()
}

impl ShapeWatch {
    /// Watch the stream `parameters` describe, when its packets carry their
    /// own sequence headers in a form [`PictureShape`] reads.
    fn new(parameters: &ffmpeg::codec::Parameters, resident: bool) -> Option<Self> {
        let codec = in_band_codec(parameters)?;
        let seen = PictureShape::of(
            &crate::demux::video_stream_facts(parameters).extradata,
            codec,
        );
        Some(Self {
            codec,
            seen,
            parameters: crate::hwframe::without_extradata(parameters),
            resident,
        })
    }

    /// The new shape when `packet` starts pictures of another shape than the
    /// ones before it.
    fn changed(&mut self, packet: &ffmpeg::codec::packet::Packet) -> Option<PictureShape> {
        if !packet.is_key() {
            return None;
        }
        let shape = PictureShape::of(packet.data()?, self.codec)?;
        let before = self.seen.replace(shape)?;
        (before != shape).then_some(shape)
    }
}

impl StreamVideoDecoder {
    /// Default genpts fallback inter-frame step (NTSC nominal `1/29.97`), used
    /// only when the stream declares no usable frame rate. A real cadence is
    /// derived from the declared fps via [`Self::with_declared_fps`].
    const DEFAULT_FALLBACK_STEP_NS: i64 = 33_366_667;

    /// Build a **software** decoder from a [`Demuxer`](crate::demux::Demuxer)
    /// stream's parameters and time-base.
    ///
    /// This always opens the libav software decoder for the stream's codec; it is
    /// the universal fallback the hardware path degrades to. To prefer NVDEC where
    /// available, use [`Self::new_preferring_hw`].
    ///
    /// # Errors
    /// Returns [`FfmpegError::OpenDecoder`] if a decoder cannot be built.
    pub fn new(parameters: ffmpeg::codec::Parameters, time_base: Rational) -> Result<Self> {
        let ctx = ffmpeg::codec::context::Context::from_parameters(parameters)
            .map_err(FfmpegError::OpenDecoder)?;
        let decoder = ctx.decoder().video().map_err(FfmpegError::OpenDecoder)?;
        Ok(Self {
            decoder,
            time_base,
            to_nv12: None,
            last_pts_ns: None,
            fallback_step_ns: Self::DEFAULT_FALLBACK_STEP_NS,
            hw_decoder_name: None,
            hw_device: None,
            hw_resize: None,
            source_size: None,
            shape: None,
            drained: std::collections::VecDeque::new(),
        })
    }

    /// Build a **software** decoder that opens the libav decoder registered as
    /// `name` (e.g. `"libvpx-vp9"`) instead of the codec id's default decoder.
    ///
    /// The media player uses this for VP9-with-alpha (ADR-0058 §3, #391):
    /// libav's native `vp9` decoder ignores the `WebM` `BlockAdditional` alpha
    /// side stream, while `libvpx-vp9` merges it and emits `yuva420p`.
    /// `libvpx` is BSD-licensed, so this keeps the build LGPL-clean.
    ///
    /// # Errors
    /// [`FfmpegError::CodecNotFound`] when the linked libav has no decoder of
    /// that name; [`FfmpegError::OpenDecoder`] when it cannot be opened.
    pub fn new_named(
        parameters: ffmpeg::codec::Parameters,
        time_base: Rational,
        name: &'static str,
    ) -> Result<Self> {
        let codec = ffmpeg::decoder::find_by_name(name).ok_or(FfmpegError::CodecNotFound(name))?;
        let ctx = ffmpeg::codec::context::Context::from_parameters(parameters)
            .map_err(FfmpegError::OpenDecoder)?;
        let decoder = ctx
            .decoder()
            .open_as(codec)
            .map_err(FfmpegError::OpenDecoder)?
            .video()
            .map_err(FfmpegError::OpenDecoder)?;
        Ok(Self::from_parts(decoder, time_base))
    }

    /// Wrap an already-opened libav video decoder (crate-internal): the
    /// receive path — NV12 conversion, color detection, A53 extraction, genpts
    /// fallback — for decoders that are **not** built from container
    /// parameters, e.g. the packet-fed WHIP H.264 decoder
    /// ([`H264PacketDecoder`](crate::packet_decode::H264PacketDecoder),
    /// ADR-T014) whose geometry comes from the in-band SPS.
    pub(crate) fn from_parts(decoder: ffmpeg::decoder::Video, time_base: Rational) -> Self {
        Self {
            decoder,
            time_base,
            to_nv12: None,
            last_pts_ns: None,
            fallback_step_ns: Self::DEFAULT_FALLBACK_STEP_NS,
            hw_decoder_name: None,
            hw_device: None,
            hw_resize: None,
            source_size: None,
            shape: None,
            drained: std::collections::VecDeque::new(),
        }
    }

    /// Build a decoder for `parameters`, **preferring NVDEC hardware decode**
    /// (`*_cuvid`) when `want_hw` is set, the build compiled the `cuda` feature,
    /// and the linked libav offers a cuvid wrapper for the stream's codec — else
    /// (or on any hardware-open failure) the software decoder.
    ///
    /// This is the run-path constructor: it moves 4K H.264/HEVC decode off the
    /// CPU onto the NVDEC ASIC. The selection is
    /// [`select_decoder_for_id`](crate::hwdecode::select_decoder_for_id); opening
    /// the GPU decoder needs a working CUDA device, so a driver/library mismatch
    /// or a GPU-free box falls back to software **gracefully** — the source keeps
    /// running, the output never falters (invariants #1/#2). Decoded CUDA surfaces
    /// are downloaded to host NV12 in [`Self::receive_frame`] (the budgeted
    /// CPU↔GPU copy), so downstream consumers are unchanged (invariant #5).
    ///
    /// The boolean of the returned tuple reports whether the hardware path opened,
    /// so the caller can log it once and surface it as telemetry.
    ///
    /// `cuda_device` is the CUDA enumeration ordinal (e.g. `Some("1")`) the NVDEC
    /// decoder is bound to — the **load-aware admission pick** (ADR-0035 Tier-1 /
    /// the GPU-placement principle: *one chosen device hosts the whole pipeline*).
    /// It is threaded straight to [`HwDeviceContext::create`](crate::hwframe::HwDeviceContext::create)
    /// so decode opens on the SAME physical GPU the wgpu compositor was pinned to
    /// (affinity — no cross-GPU split). `None` selects libav's default CUDA device
    /// (ordinal 0), which is exactly today's behaviour and the lockstep partner of
    /// the compositor's `None` (when admission names no device, neither stage
    /// pins one).
    ///
    /// # Errors
    /// Returns [`FfmpegError::OpenDecoder`] only if **even the software** decoder
    /// cannot be built; a hardware-open failure never surfaces as an error (it is
    /// absorbed by the software fallback).
    pub fn new_preferring_hw(
        parameters: ffmpeg::codec::Parameters,
        time_base: Rational,
        want_hw: bool,
        cuda_device: Option<&str>,
    ) -> Result<(Self, bool)> {
        Self::new_preferring_hw_at(parameters, time_base, want_hw, cuda_device, None)
    }

    /// [`Self::new_preferring_hw`], additionally asking NVDEC to emit frames at
    /// `display_resize` via the `*_cuvid` fused `resize` option (inv #6: decode
    /// near display size). The caller plans the target with
    /// [`nvdec_resize_target`](crate::hwdecode::nvdec_resize_target) (a pure
    /// downscale to the even tile size, or `None`).
    ///
    /// Ignored on the software path. If the cuvid open rejects the resize it is
    /// retried once without it before degrading to software, so the resize can
    /// never cost a working hardware decode. [`Self::hw_resize`] reports whether
    /// it is live.
    ///
    /// # Errors
    /// As [`Self::new_preferring_hw`].
    pub fn new_preferring_hw_at(
        parameters: ffmpeg::codec::Parameters,
        time_base: Rational,
        want_hw: bool,
        cuda_device: Option<&str>,
        display_resize: Option<crate::hwdecode::TileSize>,
    ) -> Result<(Self, bool)> {
        Self::open_prefer_hw(
            parameters,
            time_base,
            want_hw,
            cuda_device,
            display_resize,
            false,
        )
    }

    /// Request opaque NVDEC output, including the existing fused CUVID resize.
    /// Unsupported builds, devices or decoder opens follow the normal fallback.
    ///
    /// # Errors
    /// Returns an error only when no decoder can open.
    pub fn new_preferring_resident_at(
        parameters: ffmpeg::codec::Parameters,
        time_base: Rational,
        want_hw: bool,
        cuda_device: Option<&str>,
        display_resize: Option<crate::hwdecode::TileSize>,
    ) -> Result<(Self, bool)> {
        Self::open_prefer_hw(
            parameters,
            time_base,
            want_hw,
            cuda_device,
            display_resize,
            true,
        )
    }

    fn open_prefer_hw(
        parameters: ffmpeg::codec::Parameters,
        time_base: Rational,
        want_hw: bool,
        cuda_device: Option<&str>,
        display_resize: Option<crate::hwdecode::TileSize>,
        resident: bool,
    ) -> Result<(Self, bool)> {
        if let Some(name) = crate::hwdecode::select_decoder_for_id(parameters.id(), want_hw) {
            let opened = match display_resize {
                Some(target) => Self::try_open_cuvid(
                    parameters.clone(),
                    time_base,
                    name,
                    cuda_device,
                    Some(target),
                    resident,
                )
                .or_else(|err| {
                    tracing::warn!(
                        decoder = name,
                        error = %err,
                        "NVDEC fused resize rejected; retrying NVDEC at source size"
                    );
                    Self::try_open_cuvid(
                        parameters.clone(),
                        time_base,
                        name,
                        cuda_device,
                        None,
                        resident,
                    )
                }),
                None => Self::try_open_cuvid(
                    parameters.clone(),
                    time_base,
                    name,
                    cuda_device,
                    None,
                    resident,
                ),
            };
            match opened {
                Ok(decoder) => return Ok((decoder, true)),
                Err(err) => {
                    // Graceful degradation: a driver/library mismatch or no usable
                    // GPU. Log ONCE (rate-limited libav bridge aside, this is a
                    // single per-open warning) and fall through to software so the
                    // tile keeps running rather than crashing the output.
                    tracing::warn!(
                        decoder = name,
                        error = %err,
                        "NVDEC hardware decode unavailable; falling back to software decode"
                    );
                }
            }
        }
        if resident {
            // A rejected CUDA-output open must not disable an otherwise usable
            // host-output CUVID decoder (including its existing resize policy).
            return Self::open_prefer_hw(
                parameters,
                time_base,
                want_hw,
                cuda_device,
                display_resize,
                false,
            );
        }
        let decoder = Self::new(parameters, time_base)?;
        Ok((decoder, false))
    }

    /// Try to open the named NVDEC `*_cuvid` decoder bound to a CUDA device
    /// context. On success the decoder runs on the GPU and emits host NV12 (the
    /// cuvid wrapper downloads internally) or CUDA surfaces (downloaded in
    /// [`Self::receive_frame`]). Any failure here is recoverable — the caller
    /// degrades to software.
    ///
    /// `cuda_device` selects which physical GPU by its CUDA enumeration ordinal
    /// (e.g. `Some("1")`) — the load-aware admission pick, so decode lands on the
    /// SAME GPU as the compositor (affinity). `None` uses libav's default CUDA
    /// device (ordinal 0).
    fn try_open_cuvid(
        parameters: ffmpeg::codec::Parameters,
        time_base: Rational,
        name: &'static str,
        cuda_device: Option<&str>,
        resize: Option<crate::hwdecode::TileSize>,
        resident: bool,
    ) -> Result<Self> {
        // A CUDA device context the cuvid decoder runs on, pinned to the
        // admission-chosen ordinal (`cuda_device`) so decode co-locates with the
        // compositor on one GPU (affinity). Requires a working driver/GPU at run
        // time; on a GPU-free box this returns a typed error and the caller falls
        // back to software (never a panic).
        let device = crate::hwframe::HwDeviceContext::create(
            crate::hwdecode::HwDeviceKind::Cuda,
            cuda_device,
        )?;
        let shape = ShapeWatch::new(&parameters, resident);
        let source_size = resize.map(|_| Self::coded_size(&parameters));
        let decoder = Self::open_cuvid(parameters, name, &device, resize, resident)?;
        Ok(Self {
            decoder,
            time_base,
            to_nv12: None,
            last_pts_ns: None,
            fallback_step_ns: Self::DEFAULT_FALLBACK_STEP_NS,
            hw_decoder_name: Some(name),
            hw_device: Some(device),
            hw_resize: resize,
            source_size,
            shape,
            drained: std::collections::VecDeque::new(),
        })
    }

    /// Open the named `*_cuvid` decoder on `device`.
    fn open_cuvid(
        parameters: ffmpeg::codec::Parameters,
        name: &'static str,
        device: &crate::hwframe::HwDeviceContext,
        resize: Option<crate::hwdecode::TileSize>,
        resident: bool,
    ) -> Result<ffmpeg::decoder::Video> {
        let codec =
            ffmpeg::decoder::find_by_name(name).ok_or(FfmpegError::CodecNotFound("cuvid"))?;
        let mut ctx = ffmpeg::codec::context::Context::from_parameters(parameters)
            .map_err(FfmpegError::OpenDecoder)?;

        // Must be set BEFORE the decoder is opened — libav reads `hw_device_ctx`
        // only during `avcodec_open2`.
        device.attach_to_decoder(&mut ctx)?;
        if resident {
            crate::hwframe::request_cuda_decode(&mut ctx);
        }

        // Open as the cuvid codec specifically (not the context's own software
        // codec id), then take the video decoder.
        // The fused NVDEC resize (`-resize WxH`): the ASIC scales during decode,
        // so the host download and the CPU tile scale shrink to the tile size.
        let mut options = ffmpeg::Dictionary::new();
        if let Some(target) = resize {
            options.set("resize", &crate::hwdecode::cuvid_resize_option(target));
        }
        let opened = ctx
            .decoder()
            .open_as_with(codec, options)
            .map_err(FfmpegError::OpenDecoder)?;
        opened.video().map_err(FfmpegError::OpenDecoder)
    }

    /// Start decoding another stream of the same codec at `keyframe`, which the
    /// caller sends next. What is left of the old stream still comes out first:
    /// the number of those frames is returned.
    ///
    /// Only for streams with [`in_band_headers`].
    ///
    /// # Errors
    /// Returns [`FfmpegError::OpenDecoder`] when a new decoder does not open.
    pub fn start_stream(&mut self, keyframe: &ffmpeg::codec::packet::Packet) -> Result<usize> {
        if let Some(watch) = self.shape.as_mut() {
            let shape = keyframe
                .data()
                .and_then(|data| PictureShape::of(data, watch.codec));
            if let Some(shape) = shape.or(watch.seen) {
                watch.seen = Some(shape);
                self.replace_for(shape)?;
                return Ok(self.drained.len());
            }
        }
        self.drain();
        self.decoder.flush();
        Ok(self.drained.len())
    }

    /// Keep the frames the decoder still holds for [`Self::receive_frame`].
    fn drain(&mut self) {
        if self.decoder.send_eof().is_ok() {
            loop {
                let mut frame = Video::empty();
                if self.decoder.receive_frame(&mut frame).is_err() {
                    break;
                }
                self.drained.push_back(frame);
            }
        }
    }

    /// Replace the decoder: `packet` starts pictures of another shape.
    ///
    /// libav's `*_cuvid` decoders do not survive a new picture size. With a
    /// fused resize they miss it and keep a decoder of the old size, which the
    /// driver refuses to put a larger picture in; without one a larger picture
    /// does not fit the frame pool (#1057). The packet carries its own sequence
    /// header, so nothing of the old decoder is needed: its last frames are
    /// kept for [`Self::receive_frame`], and the new one opens on the same GPU.
    /// Both exist for the length of that open, as in a layout change.
    fn replace_for(&mut self, shape: PictureShape) -> Result<()> {
        self.drain();
        let Some(watch) = &self.shape else {
            return Ok(());
        };
        let parameters = watch.parameters.clone();
        self.decoder = match (self.hw_decoder_name, &self.hw_device) {
            (Some(name), Some(device)) => {
                Self::open_cuvid(parameters, name, device, self.hw_resize, watch.resident)?
            }
            _ => ffmpeg::codec::context::Context::from_parameters(parameters)
                .and_then(|ctx| ctx.decoder().video())
                .map_err(FfmpegError::OpenDecoder)?,
        };
        if self.source_size.is_some() {
            self.source_size = Some((shape.width, shape.height));
        }
        tracing::info!(
            decoder = self.hw_decoder_name.unwrap_or("software"),
            coded_width = shape.width,
            coded_height = shape.height,
            "opened a new decoder; the picture size or its stream changed"
        );
        Ok(())
    }

    /// The NVDEC fused-resize target this decoder emits at, or [`None`] when
    /// it decodes at the source size (software, or no resize requested).
    #[must_use]
    pub fn hw_resize(&self) -> Option<crate::hwdecode::TileSize> {
        self.hw_resize
    }

    /// The colour of `frame`'s pixels, with the axes the stream does not tag
    /// filled in by the size of the source (ADR-C002), not of a scaled frame.
    #[must_use]
    pub fn picture_color(&self, frame: &DecodedVideoFrame) -> ColorInfo {
        let (width, height) = self
            .source_size
            .filter(|(width, height)| *width > 0 && *height > 0)
            .unwrap_or((frame.meta.width, frame.meta.height));
        frame.meta.color.resolve_defaults(width, height)
    }

    /// The coded `(width, height)` declared by demuxed stream `parameters`
    /// (`(0, 0)` when unknown) — the source size the resize is planned from.
    #[must_use]
    pub fn coded_size(parameters: &ffmpeg::codec::Parameters) -> (u32, u32) {
        crate::hwframe::parameters_size(parameters)
    }

    /// The concrete NVDEC `*_cuvid` decoder name this is running on (e.g.
    /// `"h264_cuvid"`), or [`None`] when it runs the software decoder.
    #[must_use]
    pub fn hw_decoder_name(&self) -> Option<&'static str> {
        self.hw_decoder_name
    }

    /// Whether this decoder is running the NVDEC hardware path.
    ///
    /// True exactly when a cuvid decoder opened **and** its CUDA device context
    /// is held for the decoder's lifetime (so every decode + download stays valid
    /// until `Drop`).
    #[must_use]
    pub fn is_hardware(&self) -> bool {
        self.hw_decoder_name.is_some() && self.hw_device.is_some()
    }

    /// Set the genpts fallback inter-frame step from the stream's declared frame
    /// rate (e.g. the demuxer's `avg_frame_rate`). A non-positive or zero rate is
    /// ignored and the NTSC default retained — the cadence is never fabricated
    /// (invariant #3: real timing only, never a float-fps guess). Chainable after
    /// [`Self::new`].
    #[must_use]
    pub fn with_declared_fps(mut self, fps: Option<Rational>) -> Self {
        if let Some(step) = fps.and_then(fallback_step_ns_from_fps) {
            self.fallback_step_ns = step;
        }
        self
    }

    /// Send one coded packet to the decoder. On the hardware path a packet that
    /// starts another picture size first replaces the decoder.
    ///
    /// # Errors
    /// Returns [`FfmpegError::Decode`] on a libav send error, or
    /// [`FfmpegError::OpenDecoder`] when a replacement decoder does not open.
    pub fn send_packet(&mut self, packet: &ffmpeg::codec::packet::Packet) -> Result<()> {
        let changed = self.shape.as_mut().and_then(|watch| watch.changed(packet));
        if let Some(shape) = changed {
            self.replace_for(shape)?;
        }
        self.decoder
            .send_packet(packet)
            .map_err(FfmpegError::Decode)
    }

    /// Signal end-of-stream so buffered frames can be drained.
    ///
    /// # Errors
    /// Returns [`FfmpegError::Decode`] on a libav error.
    pub fn send_eof(&mut self) -> Result<()> {
        self.decoder.send_eof().map_err(FfmpegError::Decode)
    }

    /// Flush the decoder's buffered state (`avcodec_flush_buffers`), discarding
    /// every buffered/reordered frame so decoding can resume cleanly from a new
    /// position.
    ///
    /// **Call this after every [`Demuxer::seek`](crate::demux::Demuxer::seek)**
    /// (e.g. the media-player loop/vamp wrap): a seek without a flush leaves the
    /// decoder holding pictures decoded *before* the seek — for codecs that
    /// reorder (B-frames) those stale frames would surface after the wrap as
    /// out-of-order garbage. Flushing drops them so the first frame after the
    /// seek is the seek target's frame.
    ///
    /// It is safe to call between packets (including on a fresh or already-drained
    /// decoder, where it is a harmless no-op), and the decoder stays usable for
    /// the next [`send_packet`](Self::send_packet). The genpts fallback origin
    /// ([`next_pts`](Self::next_pts)'s `last_pts_ns`) is reset so a frame that
    /// carries no usable timestamp after the seek re-bases from the new position
    /// rather than from the pre-seek timeline (invariant #3); the NV12 converter
    /// is retained because a seek does not change the source geometry, and
    /// [`ensure_nv12`](Self::ensure_nv12) rebuilds it anyway on any geometry
    /// change.
    ///
    /// # Safety / FFI invariant
    /// The flush runs through `ffmpeg_next`'s safe
    /// [`Decoder::flush`](ffmpeg_next::decoder::decoder::Opened) wrapper, which
    /// owns the single `unsafe` `avcodec_flush_buffers` call (this crate adds no
    /// raw FFI here — the decode path is zero-`unsafe`). The invariant that makes
    /// it sound: the `AVCodecContext` is **owned** by this decoder and accessed
    /// only through `&mut self` (the type is `Send + !Sync`, so libav's
    /// single-threaded-access requirement holds); flushing merely drops buffered
    /// frames and resets internal decode state, which is valid between packets.
    ///
    /// # Errors
    /// Returns [`Result::Ok`] — the underlying libav flush is infallible. The
    /// `Result` return matches the rest of this decoder's API
    /// ([`send_packet`](Self::send_packet)/[`send_eof`](Self::send_eof)) and
    /// leaves room for a future fallible flush without a breaking change.
    pub fn flush(&mut self) -> Result<()> {
        self.decoder.flush();
        self.drained.clear();
        // A seek is a deliberate timeline discontinuity: drop the genpts origin
        // so a post-seek frame with no PTS re-bases from the new position.
        self.last_pts_ns = None;
        Ok(())
    }

    /// Pull the next decoded frame, converting to NV12 if needed.
    ///
    /// Returns `Ok(None)` when the decoder needs more input (`EAGAIN`) or is
    /// fully drained (`EOF`).
    ///
    /// # Errors
    /// Returns [`FfmpegError::Decode`] for a real libav error, or
    /// [`FfmpegError::Convert`] if the NV12 conversion fails.
    pub fn receive_frame(&mut self) -> Result<Option<DecodedVideoFrame>> {
        self.receive_frame_with_cuda(|_| {})
            .map(|out| out.map(|(host, ())| host))
    }

    /// Receive a canonical host image and optionally retain its matching GPU
    /// surface. The callback runs only after the download succeeds; returning
    /// `None` from it is an inexpensive way to reject excess resident leases.
    ///
    /// # Errors
    /// Returns a decoder, transfer or conversion error.
    pub fn receive_frame_with_cuda<T>(
        &mut self,
        retain: impl FnOnce(Option<crate::hwframe::CudaDecodedSurface>) -> T,
    ) -> Result<Option<(DecodedVideoFrame, T)>> {
        let decoded = if let Some(frame) = self.drained.pop_front() {
            frame
        } else {
            let mut decoded = Video::empty();
            match self.decoder.receive_frame(&mut decoded) {
                Ok(()) => decoded,
                Err(
                    ffmpeg::Error::Other {
                        errno: ffmpeg::util::error::EAGAIN,
                    }
                    | ffmpeg::Error::Eof,
                ) => return Ok(None),
                Err(other) => return Err(FfmpegError::Decode(other)),
            }
        };

        let (decoded, resident) = if crate::hwframe::is_cuda_frame(&decoded) {
            let mut host = Video::empty();
            crate::hwframe::transfer_hwframe_to_host(&decoded, &mut host)?;
            (host, crate::hwframe::CudaDecodedSurface::take_from(decoded))
        } else {
            (decoded, None)
        };

        let mut color = color_from_ff(
            decoded.color_space(),
            decoded.color_primaries(),
            decoded.color_transfer_characteristic(),
            decoded.color_range(),
        );
        // Prefer the decoder's best-effort timestamp: a bare `.pts()` is
        // frequently absent after decoding (mpeg2/H.264 with B-frames), which
        // would map every frame to 0 and defeat downstream PTS pacing.
        let raw_pts = decoded.timestamp().or_else(|| decoded.pts());
        // Pull the embedded CEA-608/708 A53 caption bytes off the RAW decoded
        // frame, before NV12 conversion strips its side data (captions.md §2/§4);
        // most frames carry none (a cheap `None`). The downstream embedded-CC
        // decoder feeds these to `cc_dec`. Sampled, never paced.
        let a53_cc = crate::caption_decode::extract_a53_cc(&decoded);
        // An alpha format is never a working format, so it always converts;
        // keep the decoded frame (a move, not a copy) as the alpha source.
        // The tags describe the source. Report what comes out of the conversion
        // below instead, or a consumer would convert a second time (#310).
        let format = decoded.format();
        if !matches!(format, Pixel::NV12 | Pixel::P010LE) {
            color = crate::scale::color_after_nv12(format, color);
        }
        let (nv12, alpha) = match crate::alpha::alpha_layout(decoded.format()) {
            Some(layout) => {
                let nv12 = self.convert_to_nv12(&decoded)?;
                // Straight from the decoder, metadata untouched: the
                // trusted provenance `AlphaSource::copy_to` needs (PB-14).
                let alpha = crate::alpha::AlphaSource::from_decoder(decoded, layout);
                (nv12, Some(alpha))
            }
            None => (self.ensure_nv12(decoded)?, None),
        };

        // After `ensure_nv12` the frame is NV12 (8-bit) or P010LE (10-bit); any
        // other format is impossible, so it defaults to NV12-shaped metadata
        // rather than panicking on the hot path (CLAUDE.md §7).
        let multiview_format = match nv12.format() {
            Pixel::P010LE => PixelFormat::P010,
            _ => PixelFormat::Nv12,
        };

        let pts = self.next_pts(raw_pts);
        let meta = FrameMeta {
            pts,
            width: nv12.width(),
            height: nv12.height(),
            format: multiview_format,
            color,
        };
        Ok(Some((
            DecodedVideoFrame {
                frame: nv12,
                meta,
                raw_pts,
                a53_cc,
                alpha,
            },
            retain(resident),
        )))
    }

    /// Convert a decoded frame to NV12 if it is not already a canonical working
    /// format, rebuilding the converter when the source geometry/format changes.
    fn ensure_nv12(&mut self, decoded: Video) -> Result<Video> {
        match decoded.format() {
            // Already on the NV12-throughout timeline (or its 10-bit sibling).
            Pixel::NV12 | Pixel::P010LE => Ok(decoded),
            _ => self.convert_to_nv12(&decoded),
        }
    }

    /// Convert `decoded` to same-size NV12 through the cached converter,
    /// rebuilding it when the source geometry/format changes.
    fn convert_to_nv12(&mut self, decoded: &Video) -> Result<Video> {
        let src = ScaleSpec::new(decoded.format(), decoded.width(), decoded.height());
        let dst = ScaleSpec::new(Pixel::NV12, decoded.width(), decoded.height());
        let rebuild = match &self.to_nv12 {
            Some(s) => s.source() != src || s.destination() != dst,
            None => true,
        };
        if rebuild {
            self.to_nv12 = Some(Scaler::new(src, dst)?);
        }
        let scaler = self.to_nv12.as_mut().ok_or(FfmpegError::FrameMismatch(
            "NV12 scaler unexpectedly absent",
        ))?;
        scaler.run(decoded)
    }

    /// Rebase a raw stream PTS into the internal nanosecond timeline using the
    /// stream time-base, with a genpts fallback (invariant #3): a frame with no
    /// usable timestamp advances by one nominal frame from the last emitted PTS
    /// rather than collapsing to 0, so a downstream PTS-to-wall-clock pacer keeps
    /// pacing instead of releasing the whole stream at once.
    fn next_pts(&mut self, raw: Option<i64>) -> MediaTime {
        let ns = match raw {
            Some(ticks) => rescale(ticks, self.time_base, Rational::new(1, 1_000_000_000)),
            None => match self.last_pts_ns {
                Some(last) => last.saturating_add(self.fallback_step_ns),
                None => 0,
            },
        };
        self.last_pts_ns = Some(ns);
        MediaTime::from_nanos(ns)
    }
}

/// Derive the genpts fallback inter-frame step (ns) from a declared frame rate
/// (`num/den` fps). Returns `None` for a non-positive or zero rate so the caller
/// keeps its default — the cadence is never fabricated (invariant #3).
///
/// `period_ns = 1e9 / fps = 1e9 * den / num`, computed via the exact-rational
/// [`rescale`] so NTSC fractional rates stay exact (`30000/1001 → 33_366_667`).
fn fallback_step_ns_from_fps(fps: Rational) -> Option<i64> {
    if fps.num <= 0 || fps.den <= 0 {
        return None;
    }
    let step = rescale(
        1_000_000_000,
        Rational::new(fps.den, fps.num),
        Rational::new(1, 1),
    );
    (step > 0).then_some(step)
}

/// A decoded audio frame plus a minimal description.
pub struct DecodedAudioFrame {
    /// The decoded audio samples.
    pub frame: Audio,
    /// Presentation time on the internal nanosecond timeline (input time).
    pub pts: MediaTime,
}

/// An audio decoder consuming caller-supplied packets and yielding raw audio
/// frames (no resample here — that is the audio subsystem's job).
pub struct StreamAudioDecoder {
    decoder: ffmpeg::decoder::Audio,
    time_base: Rational,
    /// Where the last frame ended (ns): the time of the next one if it carries
    /// no timestamp. Several audio frames can share one MPEG-TS packet, and
    /// only the first is stamped.
    next_ns: i64,
}

impl StreamAudioDecoder {
    /// Build an audio decoder from a stream's parameters and time-base.
    ///
    /// # Errors
    /// Returns [`FfmpegError::OpenDecoder`] if a decoder cannot be built.
    pub fn new(parameters: ffmpeg::codec::Parameters, time_base: Rational) -> Result<Self> {
        let ctx = ffmpeg::codec::context::Context::from_parameters(parameters)
            .map_err(FfmpegError::OpenDecoder)?;
        let decoder = ctx.decoder().audio().map_err(FfmpegError::OpenDecoder)?;
        Ok(Self {
            decoder,
            time_base,
            next_ns: 0,
        })
    }

    /// Build a decoder for the stream an opened encoder produces (its
    /// codec-parameters snapshot, e.g. an AAC `AudioSpecificConfig`).
    ///
    /// # Errors
    /// Returns [`FfmpegError::OpenDecoder`] if a decoder cannot be built.
    pub fn from_codec_parameters(
        parameters: &crate::packet::StreamCodecParameters,
        time_base: Rational,
    ) -> Result<Self> {
        crate::decode::ensure_initialized()?;
        Self::new(parameters.as_parameters().clone(), time_base)
    }

    /// An AAC (LC) decoder from its `AudioSpecificConfig` (the config bytes
    /// an opened AAC encoder reports), at `sample_rate` with `channels`.
    ///
    /// # Errors
    /// [`FfmpegError::CodecNotFound`] / [`FfmpegError::OpenDecoder`].
    #[allow(unsafe_code)]
    pub fn from_aac_config(
        asc: &[u8],
        sample_rate: u32,
        channels: u16,
        time_base: Rational,
    ) -> Result<Self> {
        crate::decode::ensure_initialized()?;
        let codec = ffmpeg::decoder::find(ffmpeg::codec::Id::AAC)
            .ok_or(FfmpegError::CodecNotFound("aac"))?;
        let mut ctx = ffmpeg::codec::context::Context::new_with_codec(codec);
        let len = i32::try_from(asc.len()).map_err(|_| FfmpegError::FrameMismatch("aac config"))?;
        // SAFETY: `ctx` owns a freshly-allocated `AVCodecContext` that has no
        // extradata yet. We allocate `len + AV_INPUT_BUFFER_PADDING_SIZE`
        // zeroed bytes with libav's allocator (the context frees them with
        // `av_free` on drop), copy `asc` into it and set the size; nothing
        // else aliases the pointer.
        unsafe {
            let raw = ctx.as_mut_ptr();
            let padded = asc.len()
                + usize::try_from(ffmpeg::ffi::AV_INPUT_BUFFER_PADDING_SIZE).unwrap_or(64);
            let buf = ffmpeg::ffi::av_mallocz(padded).cast::<u8>();
            if buf.is_null() {
                return Err(FfmpegError::FrameMismatch("aac config allocation"));
            }
            std::ptr::copy_nonoverlapping(asc.as_ptr(), buf, asc.len());
            (*raw).extradata = buf;
            (*raw).extradata_size = len;
            (*raw).sample_rate = i32::try_from(sample_rate).unwrap_or(48_000);
            (*raw).ch_layout.nb_channels = i32::from(channels);
        }
        let decoder = ctx.decoder().audio().map_err(FfmpegError::OpenDecoder)?;
        Ok(Self {
            decoder,
            time_base,
            next_ns: 0,
        })
    }

    /// Decode one coded packet and return every frame it releases as
    /// interleaved `f32` (planar-`f32` decoders only, such as libav `aac`).
    ///
    /// # Errors
    /// [`FfmpegError::Decode`] on a libav error, or
    /// [`FfmpegError::FrameMismatch`] for a non-planar-`f32` frame.
    pub fn decode_interleaved(
        &mut self,
        packet: &crate::packet::EncodedPacket,
    ) -> Result<Vec<f32>> {
        self.send_packet(&packet.to_owned_packet())?;
        let mut out = Vec::new();
        while let Some(frame) = self.receive_frame()? {
            out.extend(crate::audio_file::interleave_fltp(
                &frame.frame,
                frame.frame.channels(),
            )?);
        }
        Ok(out)
    }

    /// The decoder's sample rate in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.decoder.rate()
    }

    /// The decoder's channel count.
    #[must_use]
    pub fn channels(&self) -> u16 {
        self.decoder.channels()
    }

    /// Send one coded packet to the decoder.
    ///
    /// # Errors
    /// Returns [`FfmpegError::Decode`] on a libav send error.
    pub fn send_packet(&mut self, packet: &ffmpeg::codec::packet::Packet) -> Result<()> {
        self.decoder
            .send_packet(packet)
            .map_err(FfmpegError::Decode)
    }

    /// Signal end-of-stream so buffered frames can be drained.
    ///
    /// # Errors
    /// Returns [`FfmpegError::Decode`] on a libav error.
    pub fn send_eof(&mut self) -> Result<()> {
        self.decoder.send_eof().map_err(FfmpegError::Decode)
    }

    /// Pull the next decoded audio frame, or `Ok(None)` on `EAGAIN`/`EOF`.
    ///
    /// # Errors
    /// Returns [`FfmpegError::Decode`] for a real libav error.
    pub fn receive_frame(&mut self) -> Result<Option<DecodedAudioFrame>> {
        let mut decoded = Audio::empty();
        match self.decoder.receive_frame(&mut decoded) {
            Ok(()) => {}
            Err(
                ffmpeg::Error::Other {
                    errno: ffmpeg::util::error::EAGAIN,
                }
                | ffmpeg::Error::Eof,
            ) => return Ok(None),
            Err(other) => return Err(FfmpegError::Decode(other)),
        }
        let at = decoded.pts().map_or(self.next_ns, |ticks| {
            rescale(ticks, self.time_base, Rational::new(1, 1_000_000_000))
        });
        let samples = i64::try_from(decoded.samples()).unwrap_or(0);
        let length = rescale(
            samples,
            Rational::new(1, i64::from(decoded.rate().max(1))),
            Rational::new(1, 1_000_000_000),
        );
        self.next_ns = at.saturating_add(length);
        let pts = MediaTime::from_nanos(at);
        Ok(Some(DecodedAudioFrame {
            frame: decoded,
            pts,
        }))
    }
}

/// Convenience: the [`multiview_core`] [`ColorInfo`] of a decoded frame after the
/// untagged-default policy is applied for its geometry.
///
/// Useful when a caller wants the *resolved* color (matrix/primaries inferred
/// from size) rather than the raw, possibly-`Unspecified` tags.
#[must_use]
pub fn resolved_color(meta: &FrameMeta) -> ColorInfo {
    meta.color.resolve_defaults(meta.width, meta.height)
}

/// The stream time-base helper used to convert this decoder's raw PTS values;
/// exposed for callers that want to rebase packets the same way.
#[must_use]
pub fn nanos_from_ticks(ticks: i64, time_base: ffmpeg::Rational) -> i64 {
    rescale(
        ticks,
        from_ff_rational(time_base),
        Rational::new(1, 1_000_000_000),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// An MPEG-2 clip of `frames` frames with B-frames, as its parameters, time
    /// base and packets.
    fn clip(
        dir: &std::path::Path,
        size: &str,
        frames: u32,
    ) -> (
        ffmpeg::codec::Parameters,
        Rational,
        Vec<ffmpeg::codec::packet::Packet>,
    ) {
        let path = dir.join(format!("{size}.ts"));
        let source = format!("testsrc=size={size}:rate=25");
        let count = frames.to_string();
        let status = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", &source])
            .args(["-frames:v", &count, "-c:v", "mpeg2video", "-bf", "2"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let mut input = ffmpeg::format::input(&path).unwrap();
        let stream = input.streams().best(ffmpeg::media::Type::Video).unwrap();
        let (index, parameters) = (stream.index(), stream.parameters());
        let time_base = from_ff_rational(stream.time_base());
        let packets = input
            .packets()
            .filter(|(stream, _)| stream.index() == index)
            .map(|(_, packet)| packet)
            .collect();
        (parameters, time_base, packets)
    }

    /// #1057: a stream that changes picture size gets a new decoder, and no
    /// frame of either size is lost. Run on the software decoder: the switch is
    /// the same code, and CI has no GPU.
    #[test]
    fn a_new_picture_size_replaces_the_decoder_without_losing_a_frame() {
        crate::ensure_initialized().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (parameters, time_base, small) = clip(dir.path(), "160x96", 20);
        let (_, _, large) = clip(dir.path(), "320x240", 20);
        let mut decoder = StreamVideoDecoder::new(parameters.clone(), time_base).unwrap();
        decoder.shape = ShapeWatch::new(&parameters, false);
        assert!(decoder.shape.is_some());

        let (mut sizes, mut replaced) = (Vec::new(), 0);
        for packet in small.iter().chain(&large).chain(&small) {
            decoder.send_packet(packet).unwrap();
            replaced += u32::from(!decoder.drained.is_empty());
            while let Some(frame) = decoder.receive_frame().unwrap() {
                sizes.push((frame.meta.width, frame.meta.height));
            }
        }
        decoder.send_eof().unwrap();
        while let Some(frame) = decoder.receive_frame().unwrap() {
            sizes.push((frame.meta.width, frame.meta.height));
        }
        let mut expected = vec![(160, 96); 20];
        expected.extend([(320, 240); 20]);
        expected.extend([(160, 96); 20]);
        assert_eq!(sizes, expected);
        assert_eq!(replaced, 2, "each change drains one old decoder");
    }

    /// #734: another stream carries on in the same decoder, with every frame of
    /// both, whether or not its pictures have another size.
    #[test]
    fn another_stream_starts_without_losing_a_frame_of_the_old_one() {
        crate::ensure_initialized().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (parameters, time_base, ours) = clip(dir.path(), "160x96", 20);
        assert!(in_band_headers(&parameters));
        for (size, width) in [("160x96", 160), ("320x240", 320)] {
            let (_, _, theirs) = clip(dir.path(), size, 20);
            for watched in [false, true] {
                let mut decoder = StreamVideoDecoder::new(parameters.clone(), time_base).unwrap();
                if watched {
                    decoder.shape = ShapeWatch::new(&parameters, false);
                }
                let mut widths = Vec::new();
                for (stream, packets) in [&ours, &theirs].into_iter().enumerate() {
                    for (index, packet) in packets.iter().enumerate() {
                        if stream == 1 && index == 0 {
                            let left = decoder.start_stream(packet).unwrap();
                            assert_eq!(widths.len() + left, 20);
                        }
                        decoder.send_packet(packet).unwrap();
                        while let Some(frame) = decoder.receive_frame().unwrap() {
                            widths.push(frame.meta.width);
                        }
                    }
                }
                decoder.send_eof().unwrap();
                while let Some(frame) = decoder.receive_frame().unwrap() {
                    widths.push(frame.meta.width);
                }
                let mut expected = vec![160; 20];
                expected.extend([width; 20]);
                assert_eq!(widths, expected, "to {size}, shape watched: {watched}");
            }
        }
    }

    #[test]
    fn a_steady_picture_size_keeps_the_decoder() {
        crate::ensure_initialized().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (parameters, _, packets) = clip(dir.path(), "160x96", 60);
        let mut watch = ShapeWatch::new(&parameters, false).unwrap();
        assert!(packets.iter().filter(|packet| packet.is_key()).count() > 2);
        assert!(packets.iter().all(|packet| watch.changed(packet).is_none()));
    }

    #[test]
    fn fallback_step_matches_declared_cadence() {
        // PAL 25 fps → 40.000 ms; the bug was every source advancing at the
        // NTSC-shaped ~33.367 ms regardless of its real rate.
        assert_eq!(
            fallback_step_ns_from_fps(Rational::new(25, 1)),
            Some(40_000_000)
        );
        // Film 24 fps → 41.666… ms (rounded half away from zero).
        assert_eq!(
            fallback_step_ns_from_fps(Rational::new(24, 1)),
            Some(41_666_667)
        );
        // 50 fps → 20 ms.
        assert_eq!(
            fallback_step_ns_from_fps(Rational::new(50, 1)),
            Some(20_000_000)
        );
    }

    #[test]
    fn fallback_step_keeps_ntsc_rates_exact() {
        // 29.97 (30000/1001) reproduces the historical default constant exactly.
        assert_eq!(
            fallback_step_ns_from_fps(Rational::FPS_29_97),
            Some(StreamVideoDecoder::DEFAULT_FALLBACK_STEP_NS)
        );
        // 23.976 film (24000/1001) → ~41.708 ms.
        assert_eq!(
            fallback_step_ns_from_fps(Rational::FPS_23_976),
            Some(41_708_333)
        );
        // 59.94 (60000/1001) → ~16.683 ms.
        assert_eq!(
            fallback_step_ns_from_fps(Rational::FPS_59_94),
            Some(16_683_333)
        );
    }

    #[test]
    fn fallback_step_rejects_unusable_rates_without_fabricating() {
        // Unknown rate (libav reports 0/0 or 0/1) and malformed rationals are
        // ignored so the caller keeps its default rather than dividing by zero
        // or inventing a cadence.
        assert_eq!(fallback_step_ns_from_fps(Rational::new(0, 1)), None);
        assert_eq!(fallback_step_ns_from_fps(Rational::new(0, 0)), None);
        assert_eq!(fallback_step_ns_from_fps(Rational::new(25, 0)), None);
        assert_eq!(fallback_step_ns_from_fps(Rational::new(-25, 1)), None);
    }
}
