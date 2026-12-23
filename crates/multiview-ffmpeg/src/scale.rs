//! Safe `libswscale` wrapper (the `ffmpeg` feature).
//!
//! [`Scaler`] owns one `SwsContext` (freed in `Drop` by `ffmpeg_next`) and
//! converts a source [`frame::Video`](ffmpeg_next::frame::Video) into a
//! destination format/size. The headline use in the decode path is the
//! `YUV420P -> NV12` conversion that brings planar 4:2:0 software frames onto
//! the NV12-throughout timeline (invariant #5) before they enter the pipeline;
//! it equally handles arbitrary rescales.
//!
//! The context is fixed to one `(src, dst)` definition at construction; feeding
//! a frame whose geometry/format differs is a typed [`FfmpegError::FrameMismatch`]
//! error, never a silent mis-scale.

use ffmpeg::format::Pixel;
use ffmpeg::software::scaling::{Context as Sws, Flags};
use ffmpeg::util::frame::Video;
use ffmpeg_next as ffmpeg;
use multiview_core::color::{ColorInfo, ColorRange, MatrixCoefficients};

use crate::error::{FfmpegError, Result};
use crate::frame::{
    alloc_video, check_source, check_swscale_destination, check_swscale_source, ScratchFrame,
};

/// A `(format, width, height)` description of a scaler endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScaleSpec {
    /// Pixel format.
    pub format: Pixel,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl ScaleSpec {
    /// Construct a spec.
    #[must_use]
    pub const fn new(format: Pixel, width: u32, height: u32) -> Self {
        Self {
            format,
            width,
            height,
        }
    }
}

/// The colour of NV12 pixels made from a `format` frame tagged `color`.
///
/// Our libswscale contexts are given no colour details, so the format alone
/// decides: RGB becomes BT.601 limited; the full-range `yuvj` formats and grey of
/// any integer depth become limited, floating-point grey full; every other
/// format keeps its matrix and range.
#[must_use]
#[allow(unsafe_code)]
pub fn color_after_nv12(format: Pixel, mut color: ColorInfo) -> ColorInfo {
    // SAFETY: `av_pix_fmt_desc_get` accepts any format and returns null or a
    // pointer to a static descriptor; only its plain fields are read.
    let (flags, components) = unsafe {
        ffmpeg::ffi::av_pix_fmt_desc_get(format.into())
            .as_ref()
            .map_or((0, 0), |descriptor| {
                (descriptor.flags, descriptor.nb_components)
            })
    };
    // The bindings' integer type of these flags differs between FFmpeg versions.
    let has = |flag: i64| u64::try_from(flag).is_ok_and(|flag| flags & flag != 0);
    let bits = has(ffmpeg::ffi::AV_PIX_FMT_FLAG_BITSTREAM.into());
    let grey = matches!(components, 1 | 2) && !bits;
    if has(ffmpeg::ffi::AV_PIX_FMT_FLAG_RGB.into()) || has(ffmpeg::ffi::AV_PIX_FMT_FLAG_PAL.into())
    {
        color.matrix = MatrixCoefficients::Bt601;
        color.range = ColorRange::Limited;
    } else if grey && has(ffmpeg::ffi::AV_PIX_FMT_FLAG_FLOAT.into()) {
        // Floating-point grey comes out as 0..=255, whatever the tag says.
        color.range = ColorRange::Full;
    } else if grey
        || matches!(
            format,
            Pixel::YUVJ420P | Pixel::YUVJ422P | Pixel::YUVJ440P | Pixel::YUVJ444P | Pixel::YUVJ411P
        )
    {
        // Grey of any depth, with or without alpha, counts as full range.
        color.range = ColorRange::Limited;
    }
    color
}

/// A libswscale conversion context fixed to one source/destination definition.
///
/// `!Sync` by construction (the `SwsContext` is not safe to share across
/// threads unsynchronized); `Send` so it can live on the decode thread.
pub struct Scaler {
    sws: Sws,
    src: ScaleSpec,
    dst: ScaleSpec,
}

// `ffmpeg_next` marks its libswresample `Context` `Send` but — by omission, not
// for any soundness reason — leaves its libswscale `Context` neither `Send` nor
// `Sync` (it holds a raw `*mut SwsContext`). An `SwsContext` is a self-contained,
// owned conversion context with no thread-affine state, so moving an exclusively
// owned `Scaler` to a decode thread is sound; we assert that here so the wrapper
// satisfies the crate-wide "wrappers are `Send`" rule (CLAUDE.md §7). It is left
// `!Sync` (no `unsafe impl Sync`): per-context access must stay single-threaded.
//
// reason: a trait promise about an owned context, not raw FFI. (The checked
// allocation/copy blocks below each carry their own `allow` and SAFETY note.)
#[allow(unsafe_code)]
// SAFETY: `Sws` owns its `SwsContext` exclusively (freed once in its `Drop`),
// exposes no interior mutability, and the context carries no thread-local state;
// transferring sole ownership across threads upholds libswscale's "one thread at
// a time per context" contract because `&mut self` is required to use it.
unsafe impl Send for Scaler {}

impl Scaler {
    /// Build a scaler converting `src` frames to the `dst` format/size using
    /// high-quality Lanczos resampling (bit-exact accumulation).
    ///
    /// # Errors
    /// Returns [`FfmpegError::Convert`] if libswscale rejects the conversion
    /// (e.g. an unsupported format pair).
    pub fn new(src: ScaleSpec, dst: ScaleSpec) -> Result<Self> {
        Self::with_flags(src, dst, Flags::LANCZOS | Flags::ACCURATE_RND)
    }

    /// Build a scaler with explicit libswscale flags.
    ///
    /// # Errors
    /// Returns [`FfmpegError::Convert`] if libswscale rejects the conversion.
    pub fn with_flags(src: ScaleSpec, dst: ScaleSpec, flags: Flags) -> Result<Self> {
        let sws = Sws::get(
            src.format, src.width, src.height, dst.format, dst.width, dst.height, flags,
        )
        .map_err(FfmpegError::Convert)?;
        Ok(Self { sws, src, dst })
    }

    /// The source endpoint this scaler was built for.
    #[must_use]
    pub const fn source(&self) -> ScaleSpec {
        self.src
    }

    /// The destination endpoint this scaler was built for.
    #[must_use]
    pub const fn destination(&self) -> ScaleSpec {
        self.dst
    }

    /// Convert `input` into a freshly allocated destination [`Video`] frame,
    /// carrying the source PTS through unchanged.
    ///
    /// The PTS is **input** time — it is copied so the caller can rebase it; it
    /// is never assumed to be output time.
    ///
    /// **Identity requests bypass libswscale.** When the source and destination
    /// specs are equal (same format, same geometry) the conversion is a plane
    /// copy, performed here via `av_frame_copy` (the [`Video::clone`] deep
    /// copy). libswscale's no-op converter on `FFmpeg` 7/8 copies the luma plane
    /// of a semi-planar (NV12/P010) frame but leaves the interleaved chroma
    /// plane **zeroed** — Cb=Cr=0, a saturated green/magenta picture (the
    /// on-hardware live-add Defect A, 2026-06-11) — so an identity request must
    /// never reach `sws_scale`. Pinned by
    /// `tests/scale_resample.rs::identity_nv12_to_nv12_preserves_the_chroma_plane`.
    ///
    /// **The output is an untrusted plain [`Video`] (review PB-15).** `input`
    /// is any caller frame, whose geometry the safe `Video::set_*` setters
    /// may have widened over bytes nobody wrote, and libav copies those
    /// bytes as they are. So the result is never a [`ScratchFrame`] or an
    /// [`AlphaSource`](crate::alpha::AlphaSource), and no safe API of this
    /// crate turns a `Video` into either (only [`ScratchFrame::alloc`] and
    /// the in-crate decoder create them), nor builds a Rust slice over one:
    ///
    /// ```compile_fail,E0308
    /// use ffmpeg_next::format::Pixel;
    /// use multiview_ffmpeg::alpha::{alpha_layout, AlphaSource};
    /// use multiview_ffmpeg::frame::alloc_video;
    /// use multiview_ffmpeg::{ScaleSpec, Scaler};
    /// let mut widened = alloc_video(Pixel::RGBA, 5, 2).unwrap();
    /// widened.set_width(6); // over the unwritten stride padding
    /// let spec = ScaleSpec::new(Pixel::RGBA, 6, 2);
    /// let out = Scaler::new(spec, spec).unwrap().run(&widened).unwrap();
    /// let layout = alpha_layout(Pixel::RGBA).unwrap();
    /// let source = AlphaSource::from_checked(out, layout); // expected `ScratchFrame`
    /// ```
    ///
    /// ```compile_fail,E0308
    /// use ffmpeg_next::format::Pixel;
    /// use multiview_ffmpeg::frame::{alloc_video, ScratchFrame};
    /// use multiview_ffmpeg::{ScaleSpec, Scaler};
    /// let mut widened = alloc_video(Pixel::RGBA, 5, 2).unwrap();
    /// widened.set_width(6);
    /// let spec = ScaleSpec::new(Pixel::RGBA, 6, 2);
    /// let out = Scaler::new(spec, spec).unwrap().run(&widened).unwrap();
    /// let scratch = ScratchFrame::from(out); // only the reflexive `From<ScratchFrame>`
    /// ```
    ///
    /// # Errors
    /// * [`FfmpegError::FrameMismatch`] — `input` does not match the source spec.
    /// * [`FfmpegError::FrameLayout`] — an `input` plane is not inside the
    ///   frame's own buffers for its geometry, or the frame has no
    ///   refcounted buffers ([`check_source`]); for a conversion also a
    ///   source or destination plane without the 16 bytes libswscale may
    ///   access past it in the same buffer ([`check_swscale_source`]).
    /// * [`FfmpegError::Convert`] — libswscale reported a conversion error.
    pub fn run(&mut self, input: &Video) -> Result<Video> {
        if input.format() != self.src.format
            || input.width() != self.src.width
            || input.height() != self.src.height
        {
            return Err(FfmpegError::FrameMismatch(
                "input geometry/format differs from the scaler's source spec",
            ));
        }
        // The spec match says nothing about the buffers: a safe caller can
        // raise a small frame's height with `Video::set_height`. Prove every
        // source plane lies in the frame's own buffers before libav reads it.
        check_source(input)?;
        // The identity predicate is `ScaleSpec` equality (format + geometry) —
        // the complete set of fields this wrapper feeds into `sws_scale`. If the
        // scaler ever gains colour/range/matrix conversion, extend `ScaleSpec`'s
        // `Eq` to cover those axes, or this short-circuit could skip a real convert.
        if self.src == self.dst {
            // Identity: a deep plane copy (alloc + `av_frame_copy` +
            // `av_frame_copy_props`), never the broken libswscale no-op path.
            // libswscale's no-op converter on FFmpeg 7/8 copies luma but
            // zeroes the interleaved chroma plane of NV12/P010 — Defect A.
            //
            // `Video::clone` allocates through the unchecked `Video::new`, so
            // allocate checked and copy with the result verified instead.
            let mut output = alloc_video(self.dst.format, self.dst.width, self.dst.height)?;
            #[allow(unsafe_code)]
            // SAFETY: both pointers are live `AVFrame`s owned by `output` and
            // `input`; `output` has buffers of the same format and size as
            // `input` (checked above and by `alloc_video`), which is what
            // `av_frame_copy` requires, and `check_source` proved every
            // plane it reads lies inside `input`'s own buffers;
            // `av_frame_copy_props` copies metadata.
            let (copied, props) = unsafe {
                (
                    ffmpeg::ffi::av_frame_copy(output.as_mut_ptr(), input.as_ptr()),
                    ffmpeg::ffi::av_frame_copy_props(output.as_mut_ptr(), input.as_ptr()),
                )
            };
            if copied < 0 || props < 0 {
                return Err(FfmpegError::FrameMismatch("identity plane copy failed"));
            }
            return Ok(output);
        }
        // libswscale may read up to 16 bytes past a plane (libavutil/frame.h):
        // the active-byte check above is not enough for it.
        check_swscale_source(input)?;
        // Checked allocation: `sws.run` would otherwise allocate an empty
        // output with an unchecked `av_frame_get_buffer`. Its padding is
        // verified, not assumed, before libswscale writes.
        let mut output = alloc_video(self.dst.format, self.dst.width, self.dst.height)?;
        check_swscale_destination(&output)?;
        // `check_swscale_source` proved every row libswscale reads (the
        // spec's geometry) plus `SWSCALE_PADDING` bytes past each plane lie
        // inside `input`'s buffers; `check_swscale_destination` the same for
        // what it writes into `output`.
        self.sws
            .run(input, &mut output)
            .map_err(FfmpegError::Convert)?;
        output.set_pts(input.pts());
        Ok(output)
    }

    /// Convert `input` into the caller-owned `output`, reusing its buffers.
    ///
    /// Both ends are [`ScratchFrame`]s: only [`ScratchFrame::alloc`] (the
    /// checked [`alloc_video`](crate::frame::alloc_video), every owned byte
    /// zero-initialised) creates one and its frame is never exposed
    /// mutably, so neither can be a null frame, an unallocated one, or an
    /// allocation whose width/height/format was raised afterwards.
    ///
    /// **The source is a `ScratchFrame`, not a `Video` (review PB-15).** A
    /// caller-supplied [`Video`]'s geometry can be widened with the safe
    /// `Video::set_width`/`set_height`/`set_format` over stride padding or
    /// padded rows nobody wrote, still inside its allocation, so every
    /// bounds check passes; copying it in C (`av_frame_copy`, `sws_scale`)
    /// would move those uninitialised bytes into `output`'s active bytes,
    /// which [`ScratchFrame::plane`] and
    /// [`AlphaSource::from_checked`](crate::alpha::AlphaSource::from_checked)
    /// then expose as Rust slices. A `ScratchFrame` source holds only
    /// initialised bytes (see its provenance invariant), so what this
    /// writes into `output` is initialised too. An arbitrary `Video` does
    /// not compile here; convert it with [`Self::run`], whose output is a
    /// plain `Video` again:
    ///
    /// ```compile_fail,E0308
    /// use ffmpeg_next::format::Pixel;
    /// use ffmpeg_next::util::frame::Video;
    /// use multiview_ffmpeg::frame::ScratchFrame;
    /// use multiview_ffmpeg::{ScaleSpec, Scaler};
    /// let spec = ScaleSpec::new(Pixel::GRAY8, 4, 2);
    /// let mut scaler = Scaler::new(spec, spec).unwrap();
    /// let source = Video::new(Pixel::GRAY8, 4, 2); // any caller frame
    /// let mut out = ScratchFrame::alloc(Pixel::GRAY8, 4, 2).unwrap();
    /// scaler.run_into(&source, &mut out).unwrap(); // expected `&ScratchFrame`
    /// ```
    ///
    /// The hostile sources `run` refuses at runtime therefore cannot reach
    /// `run_into` at all — an undersized (height raised) source, one
    /// without refcounted buffers, one without the swscale padding, or a
    /// decoder-like frame widened inside its allocation:
    ///
    /// ```compile_fail,E0308
    /// use ffmpeg_next::format::Pixel;
    /// use multiview_ffmpeg::frame::{alloc_video, ScratchFrame};
    /// use multiview_ffmpeg::{ScaleSpec, Scaler};
    /// let mut tall = alloc_video(Pixel::GRAY8, 64, 1).unwrap();
    /// tall.set_height(4096); // undersized: buffers hold one row
    /// let spec = ScaleSpec::new(Pixel::GRAY8, 64, 4096);
    /// let mut scaler = Scaler::new(spec, ScaleSpec::new(Pixel::GRAY8, 32, 16)).unwrap();
    /// let mut out = ScratchFrame::alloc(Pixel::GRAY8, 32, 16).unwrap();
    /// scaler.run_into(&tall, &mut out).unwrap();
    /// ```
    ///
    /// ```compile_fail,E0308
    /// use ffmpeg_next::format::Pixel;
    /// use ffmpeg_next::util::frame::Video;
    /// use multiview_ffmpeg::frame::ScratchFrame;
    /// use multiview_ffmpeg::{ScaleSpec, Scaler};
    /// let unbuffered = Video::empty(); // no refcounted buffers to bound it
    /// let mut scaler = Scaler::new(
    ///     ScaleSpec::new(Pixel::GRAY8, 4, 2),
    ///     ScaleSpec::new(Pixel::GRAY8, 8, 4),
    /// )
    /// .unwrap();
    /// let mut out = ScratchFrame::alloc(Pixel::GRAY8, 8, 4).unwrap();
    /// scaler.run_into(&unbuffered, &mut out).unwrap();
    /// ```
    ///
    /// ```compile_fail,E0308
    /// use ffmpeg_next::format::Pixel;
    /// use multiview_ffmpeg::frame::{alloc_video, ScratchFrame};
    /// use multiview_ffmpeg::{ScaleSpec, Scaler};
    /// // Review PB-15's scenario: a decoder-like RGBA 5x2 frame widened to
    /// // 6 over its unwritten stride padding, still inside its allocation.
    /// let mut widened = alloc_video(Pixel::RGBA, 5, 2).unwrap();
    /// widened.set_width(6);
    /// let spec = ScaleSpec::new(Pixel::RGBA, 6, 2);
    /// let mut identity = Scaler::new(spec, spec).unwrap();
    /// let mut out = ScratchFrame::alloc(Pixel::RGBA, 6, 2).unwrap();
    /// identity.run_into(&widened, &mut out).unwrap();
    /// ```
    ///
    /// `output` is reallocated only when it does not match the destination
    /// spec, so a steady per-frame caller converts with no heap allocation
    /// after the first frame (the media player's alpha scale, #391). Before
    /// anything is written every destination plane is re-validated against
    /// the frame's own buffers and the buffers must be writable
    /// (`av_frame_is_writable`); a failure is an error, never a write. As
    /// defence in depth every source plane is still validated read-only
    /// ([`check_source`]) before either path reads it; the conversion path
    /// also requires the 16 bytes libswscale may access past every source
    /// and destination plane in the same buffer ([`check_swscale_source`],
    /// [`ScratchFrame::check_swscale_destination`]). An identity spec
    /// copies the planes with libav's `av_frame_copy` (each plane's active
    /// bytes, row by row). `input` and `output` are distinct frames: the
    /// borrow checker forbids passing one scratch as both.
    ///
    /// # Errors
    /// As [`Self::run`], plus [`FfmpegError::FrameLayout`] /
    /// [`FfmpegError::FrameAlloc`] from the output allocation, a destination
    /// plane that fails validation, or a malformed input plane.
    pub fn run_into(&mut self, input: &ScratchFrame, output: &mut ScratchFrame) -> Result<()> {
        let input = input.frame();
        if input.format() != self.src.format
            || input.width() != self.src.width
            || input.height() != self.src.height
        {
            return Err(FfmpegError::FrameMismatch(
                "input geometry/format differs from the scaler's source spec",
            ));
        }
        // Defence in depth: a `ScratchFrame` source comes from the checked
        // allocation and its geometry never changed, but prove every source
        // plane lies in the frame's own buffers before libav reads it anyway.
        check_source(input)?;
        if !output.matches(self.dst.format, self.dst.width, self.dst.height) {
            *output = ScratchFrame::alloc(self.dst.format, self.dst.width, self.dst.height)?;
        }
        output.check_destination()?;
        if self.src == self.dst {
            // Never the libswscale no-op path (Defect A, see `run`). The
            // copy runs in libav; `input` is a `ScratchFrame`, so every byte
            // it copies is initialised (review PB-15, see the method docs).
            let dst = output.video_mut();
            #[allow(unsafe_code)]
            // SAFETY: both pointers are live `AVFrame`s, `input` (the source
            // scratch's frame) borrowed shared and `dst` (the output
            // scratch's frame) exclusively; they are distinct frames (one
            // `ScratchFrame` cannot be borrowed `&` and `&mut` at once).
            // They have the same format, width and height (the source spec
            // match above, and the destination
            // spec, equal to it, which `output.matches` enforced), which is
            // what `av_frame_copy` requires (it refuses a mismatch with a
            // negative code). It reads, for every plane of the format,
            // `av_image_get_linesize(format, width)` bytes of each of the
            // plane's rows at the signed linesize: `check_source` proved
            // exactly those spans lie in one of `input`'s own refcounted
            // buffers, and `check_destination` proved the same spans of
            // `dst` lie in its own, writable (not shared), forward buffers.
            // It changes no format, size or buffer of `dst`.
            let copied = unsafe { ffmpeg::ffi::av_frame_copy(dst.as_mut_ptr(), input.as_ptr()) };
            if copied < 0 {
                return Err(FfmpegError::FrameMismatch("identity plane copy failed"));
            }
            return Ok(());
        }
        // libswscale may read and write up to 16 bytes past a plane
        // (libavutil/frame.h), so require that padding in the same owning
        // buffer on both sides. With these, every plane of the (unchanged)
        // output is writable, forward and inside its own buffers for the
        // spec's geometry plus `SWSCALE_PADDING`, and every input plane is
        // readable to the same extent — what `sws_scale` touches.
        check_swscale_source(input)?;
        output.check_swscale_destination()?;
        // Every byte `sws_scale` reads is in `input`'s active rows, which the
        // `ScratchFrame` provenance invariant says are initialised, so the
        // active rows it writes into `output` are initialised too.
        self.sws
            .run(input, output.video_mut())
            .map_err(FfmpegError::Convert)
    }
}

#[cfg(test)]
mod run_into_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;

    /// A plain `GRAY8` [`Video`] with a pattern in every owned byte: a
    /// caller-supplied frame, for [`Scaler::run`] (which still takes one).
    fn gray(w: u32, h: u32) -> Video {
        let mut frame = alloc_video(Pixel::GRAY8, w, h).unwrap();
        crate::frame::fill_owned_buffers(&mut frame, 0);
        let stride = frame.stride(0);
        for (i, b) in frame.data_mut(0).iter_mut().enumerate() {
            *b = u8::try_from((i % stride) * 30 % 256).unwrap();
        }
        frame
    }

    /// The same pattern in a checked [`ScratchFrame`], written through
    /// `plane_mut` (initialised Rust bytes): the only kind of source
    /// `run_into` accepts (review PB-15).
    fn gray_scratch(w: u32, h: u32) -> ScratchFrame {
        let mut frame = ScratchFrame::alloc(Pixel::GRAY8, w, h).unwrap();
        let (plane, stride) = frame.plane_mut(0).unwrap();
        for (i, b) in plane.iter_mut().enumerate() {
            *b = u8::try_from((i % stride) * 30 % 256).unwrap();
        }
        frame
    }

    /// A small allocation whose height was raised afterwards with the safe
    /// `Video::set_height` — the shape a caller could pass as a reused
    /// output before `run_into` took a `ScratchFrame`.
    fn undersized(w: u32, small_h: u32, claimed_h: u32) -> ScratchFrame {
        let mut frame = alloc_video(Pixel::GRAY8, w, small_h).unwrap();
        crate::frame::fill_owned_buffers(&mut frame, 0);
        frame.set_height(claimed_h);
        ScratchFrame::from_video_unchecked(frame)
    }

    /// R3 round 2 #1: an output that matches the destination spec but whose
    /// buffers are smaller than its claimed geometry is an error before
    /// libswscale (or the identity copy) writes a byte; it used to SIGSEGV.
    #[test]
    fn an_undersized_matching_output_is_an_error_not_ub() {
        let src = gray_scratch(4, 2);
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 4, 2),
            ScaleSpec::new(Pixel::GRAY8, 4, 512),
        )
        .unwrap();
        let mut out = undersized(4, 1, 512);
        let err = scale.run_into(&src, &mut out).unwrap_err();
        assert!(matches!(err, FfmpegError::FrameLayout(_)), "{err}");

        let tall = gray_scratch(4, 512);
        let mut identity = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 4, 512),
            ScaleSpec::new(Pixel::GRAY8, 4, 512),
        )
        .unwrap();
        let mut out = undersized(4, 1, 512);
        let err = identity.run_into(&tall, &mut out).unwrap_err();
        assert!(matches!(err, FfmpegError::FrameLayout(_)), "{err}");
    }

    /// The error of a `run` that must fail (`Video` is not `Debug`).
    fn run_err(scaler: &mut Scaler, input: &Video) -> FfmpegError {
        match scaler.run(input) {
            Ok(_) => panic!("run unexpectedly succeeded"),
            Err(e) => e,
        }
    }

    /// A small `GRAY8` source allocation whose height was raised afterwards
    /// with the safe `Video::set_height`, so it matches a taller source spec
    /// while its buffers hold only `small_h` rows.
    fn undersized_source(w: u32, small_h: u32, claimed_h: u32) -> Video {
        let mut frame = gray(w, small_h);
        frame.set_height(claimed_h);
        frame
    }

    /// R3 round 3: an undersized source is an error before libswscale
    /// reads it (conversion). `run` only: `run_into` cannot be handed a
    /// `Video` at all (review PB-15, the `compile_fail` example on
    /// [`Scaler::run_into`]).
    #[test]
    fn an_undersized_source_is_an_error_in_the_conversion_path() {
        let src = undersized_source(64, 1, 4096);
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 64, 4096),
            ScaleSpec::new(Pixel::GRAY8, 32, 16),
        )
        .unwrap();
        let err = run_err(&mut scale, &src);
        assert!(matches!(err, FfmpegError::FrameLayout(_)), "{err}");
    }

    /// R3 round 3: an undersized source is an error before the identity
    /// copy (`av_frame_copy`) reads it. `run` only (see above).
    #[test]
    fn an_undersized_source_is_an_error_in_the_identity_path() {
        let src = undersized_source(64, 1, 4096);
        let spec = ScaleSpec::new(Pixel::GRAY8, 64, 4096);
        let mut identity = Scaler::new(spec, spec).unwrap();
        let err = run_err(&mut identity, &src);
        assert!(matches!(err, FfmpegError::FrameLayout(_)), "{err}");
    }

    /// R3 round 3: a source with plane pointers but no refcounted buffers
    /// (nothing to bound its planes against) is refused, not read, in the
    /// conversion and the identity path of `run` (`run_into`: see above).
    #[test]
    fn a_source_without_refcounted_buffers_is_refused() {
        let backing = gray(4, 2);
        let mut borrowed = Video::empty();
        #[allow(unsafe_code)]
        // SAFETY: both frames are live and owned here; `borrowed` gets
        // `backing`'s plane pointers and geometry but no `buf` reference
        // (so its Drop frees nothing); `backing` outlives every use.
        unsafe {
            let (dst, src) = (borrowed.as_mut_ptr(), backing.as_ptr());
            (*dst).format = (*src).format;
            (*dst).width = (*src).width;
            (*dst).height = (*src).height;
            (*dst).data = (*src).data;
            (*dst).linesize = (*src).linesize;
        }
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 4, 2),
            ScaleSpec::new(Pixel::GRAY8, 8, 4),
        )
        .unwrap();
        let err = run_err(&mut scale, &borrowed);
        assert!(matches!(err, FfmpegError::FrameLayout(_)), "{err}");
        let spec = ScaleSpec::new(Pixel::GRAY8, 4, 2);
        let mut identity = Scaler::new(spec, spec).unwrap();
        let err = run_err(&mut identity, &borrowed);
        assert!(matches!(err, FfmpegError::FrameLayout(_)), "{err}");
        drop(borrowed);
        drop(backing);
    }

    /// The validation accepts the frames the decode path really produces:
    /// a bottom-up (negative linesize) source still converts through `run`
    /// (conversion and identity). A `ScratchFrame` source is always
    /// top-down (it never exposes `&mut Video`), so `run_into` has no
    /// bottom-up source to test.
    #[test]
    fn a_bottom_up_source_still_converts() {
        let mut src = gray(4, 2);
        #[allow(unsafe_code)]
        // SAFETY: flip plane 0 in place: point `data[0]` at the last row and
        // negate the linesize; every row stays inside the frame's buffer.
        unsafe {
            let raw = src.as_mut_ptr();
            let stride = (*raw).linesize[0];
            (*raw).data[0] = (*raw).data[0].offset(isize::try_from(stride).unwrap());
            (*raw).linesize[0] = -stride;
        }
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 4, 2),
            ScaleSpec::new(Pixel::GRAY8, 8, 4),
        )
        .unwrap();
        scale.run(&src).unwrap();
        let spec = ScaleSpec::new(Pixel::GRAY8, 4, 2);
        let mut identity = Scaler::new(spec, spec).unwrap();
        identity.run(&src).unwrap();
    }

    /// R3 round 2 #1: a destination whose buffers are shared with another
    /// frame (not `av_frame_is_writable`) is refused, never written through.
    #[test]
    fn a_shared_output_buffer_is_refused() {
        let src = gray_scratch(4, 2);
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 4, 2),
            ScaleSpec::new(Pixel::GRAY8, 8, 4),
        )
        .unwrap();
        let mut out = ScratchFrame::alloc(Pixel::GRAY8, 8, 4).unwrap();
        let mut other = Video::empty();
        #[allow(unsafe_code)]
        // SAFETY: both frames are live and owned here; `other` is empty, as
        // `av_frame_ref` requires, and takes a second reference to `out`'s
        // buffers (freed by `other`'s Drop).
        let ret = unsafe { ffmpeg::ffi::av_frame_ref(other.as_mut_ptr(), out.frame().as_ptr()) };
        assert_eq!(ret, 0);
        let before = other.data(0).to_vec();
        let err = scale.run_into(&src, &mut out).unwrap_err();
        assert!(matches!(err, FfmpegError::FrameLayout(_)), "{err}");
        assert_eq!(other.data(0), &before[..], "a shared buffer was written");
        drop(other);
        // Once the other holder lets go, the same frame is reused.
        scale.run_into(&src, &mut out).unwrap();
    }

    /// R3 round 2 #2: a failed `av_frame_alloc` (null `AVFrame`) is an
    /// allocation error; no `ScratchFrame` (hence no `run_into` output)
    /// can hold a null frame, so no accessor ever reads through one.
    #[test]
    fn a_null_frame_allocation_never_becomes_a_scratch_frame() {
        crate::frame::fail_next_frame_alloc();
        let err = ScratchFrame::alloc(Pixel::GRAY8, 8, 4).unwrap_err();
        assert!(matches!(err, FfmpegError::FrameAlloc(_)), "{err}");
        // The seam is one-shot: the next allocation succeeds and converts.
        let mut out = ScratchFrame::alloc(Pixel::GRAY8, 8, 4).unwrap();
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 4, 2),
            ScaleSpec::new(Pixel::GRAY8, 8, 4),
        )
        .unwrap();
        let src = gray_scratch(4, 2);
        scale.run_into(&src, &mut out).unwrap();
    }

    /// A `GRAY8` `w x h` frame whose one plane lives in a hand-made
    /// refcounted buffer of exactly `lead + w * h + tail` bytes, rows at
    /// `lead` with stride `w` (bottom-up, negative stride, when `flip`):
    /// `tail == 0` is an allocation whose last active byte is the buffer's
    /// last byte, with none of the padding libswscale may read past it.
    fn tight_gray(w: usize, h: usize, lead: usize, tail: usize, flip: bool) -> Video {
        let size = lead + w * h + tail;
        let mut frame = Video::empty();
        frame.set_format(Pixel::GRAY8);
        frame.set_width(u32::try_from(w).unwrap());
        frame.set_height(u32::try_from(h).unwrap());
        #[allow(unsafe_code)]
        // SAFETY: `frame` is a live, empty frame owned here; `buf[0]` takes
        // ownership of a fresh `size`-byte zeroed buffer (freed by the
        // frame's Drop); `data[0]` points `lead` bytes into it (plus
        // `(h - 1) * w` for the flipped first row), so every row lies in it.
        unsafe {
            let raw = frame.as_mut_ptr();
            let buf = ffmpeg::ffi::av_buffer_allocz(size);
            assert!(!buf.is_null());
            let base = (*buf).data.add(lead);
            let stride = libc::c_int::try_from(w).unwrap();
            (*raw).buf[0] = buf;
            if flip {
                (*raw).data[0] = base.add((h - 1) * w);
                (*raw).linesize[0] = -stride;
            } else {
                (*raw).data[0] = base;
                (*raw).linesize[0] = stride;
            }
        }
        frame
    }

    /// The `run` outcome of a `w x h` -> `32 x 16` conversion of `src`.
    fn convert(src: &Video, w: u32, h: u32) -> Result<()> {
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, w, h),
            ScaleSpec::new(Pixel::GRAY8, 32, 16),
        )
        .unwrap();
        scale.run(src).map(drop)
    }

    fn refused(result: Result<()>, what: &str) {
        match result {
            Ok(()) => panic!("{what}: reached sws_scale without its padding"),
            Err(e) => assert!(matches!(e, FfmpegError::FrameLayout(_)), "{what}: {e}"),
        }
    }

    /// R3 round 4: libswscale may read up to 16 bytes beyond a plane
    /// (libavutil/frame.h), so a source whose active rows end at (or fewer
    /// than 16 bytes before) the end of its buffer is refused before
    /// `sws_scale`, top-down or bottom-up. `run` only: such a hand-built
    /// `Video` cannot reach `run_into` (review PB-15), and a `ScratchFrame`
    /// source always carries `av_frame_get_buffer`'s padding.
    #[test]
    fn a_source_without_swscale_padding_is_refused() {
        for (tail, flip, what) in [
            (0, false, "exact-end source"),
            (15, false, "15-byte tail source"),
            (0, true, "exact-end bottom-up source"),
            (15, true, "15-byte tail bottom-up source"),
        ] {
            let src = tight_gray(64, 4, 0, tail, flip);
            refused(convert(&src, 64, 4), &format!("run: {what}"));
        }
        // Padding in front of a bottom-up plane is not past its highest
        // byte (row 0), which is where libswscale over-reads.
        let src = tight_gray(64, 4, 16, 0, true);
        refused(
            convert(&src, 64, 4),
            "run: bottom-up source padded only in front",
        );
    }

    /// The same frames with the documented 16 bytes after the last row
    /// convert through `run`; so does a normally allocated frame, and a
    /// `ScratchFrame` through `run_into`. The identity path reads only
    /// active bytes (`av_frame_copy`), so it needs none.
    #[test]
    fn a_source_with_swscale_padding_converts() {
        for flip in [false, true] {
            let src = tight_gray(64, 4, 0, 16, flip);
            convert(&src, 64, 4).unwrap();
        }
        convert(&gray(64, 4), 64, 4).unwrap();
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 64, 4),
            ScaleSpec::new(Pixel::GRAY8, 32, 16),
        )
        .unwrap();
        let src = gray_scratch(64, 4);
        let mut out = ScratchFrame::alloc(Pixel::GRAY8, 32, 16).unwrap();
        scale.run_into(&src, &mut out).unwrap();
        let exact = tight_gray(64, 4, 0, 0, false);
        let spec = ScaleSpec::new(Pixel::GRAY8, 64, 4);
        let mut identity = Scaler::new(spec, spec).unwrap();
        identity.run(&exact).unwrap();
        let mut out = ScratchFrame::alloc(Pixel::GRAY8, 64, 4).unwrap();
        identity.run_into(&src, &mut out).unwrap();
    }

    /// R3 round 4: libswscale may write past the last destination row as
    /// well, so a destination without 16 bytes after its last row is
    /// refused before `sws_scale`; the identity copy (`av_frame_copy`) still
    /// uses it.
    #[test]
    fn a_destination_without_swscale_padding_is_refused() {
        let src = gray_scratch(4, 2);
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 4, 2),
            ScaleSpec::new(Pixel::GRAY8, 64, 4),
        )
        .unwrap();
        for tail in [0, 15] {
            let mut out = ScratchFrame::from_video_unchecked(tight_gray(64, 4, 0, tail, false));
            refused(
                scale.run_into(&src, &mut out),
                &format!("{tail}-byte tail destination"),
            );
        }
        let mut out = ScratchFrame::from_video_unchecked(tight_gray(64, 4, 0, 16, false));
        scale.run_into(&src, &mut out).unwrap();
        let mut checked = ScratchFrame::alloc(Pixel::GRAY8, 64, 4).unwrap();
        scale.run_into(&src, &mut checked).unwrap();
        let spec = ScaleSpec::new(Pixel::GRAY8, 64, 4);
        let mut identity = Scaler::new(spec, spec).unwrap();
        let mut out = ScratchFrame::from_video_unchecked(tight_gray(64, 4, 0, 0, false));
        let wide = gray_scratch(64, 4);
        identity.run_into(&wide, &mut out).unwrap();
    }

    /// A decoder-like `RGBA` frame of `w x h` whose every owned byte
    /// (active rows, stride padding, padded tail) holds a known pattern,
    /// then widened by `dw` pixels and heightened by `dh` rows with the
    /// safe `Video::set_width`/`set_height`, both still inside its
    /// allocation (reviews PB-14/PB-15): the shape that used to reach a
    /// Rust row slice, or a `ScratchFrame` through `run_into`, over
    /// unwritten padding.
    fn widened_rgba(w: u32, h: u32, dw: u32, dh: u32) -> Video {
        let mut frame = alloc_video(Pixel::RGBA, w, h).unwrap();
        // Every owned byte initialised first: the widened geometry reads
        // past the written rows into the buffer tail (PB-16).
        crate::frame::fill_owned_buffers(&mut frame, 0);
        for (i, b) in frame.data_mut(0).iter_mut().enumerate() {
            *b = u8::try_from(i % 251).unwrap();
        }
        frame.set_width(w + dw);
        frame.set_height(h + dh);
        frame
    }

    /// Review PB-14: an identity `run` over a caller-supplied source whose
    /// geometry was expanded inside its allocation is copied by libav
    /// (`av_frame_copy`), in C, after the bounds checks, into a fresh plain
    /// [`Video`] — never a `ScratchFrame` (`run_into` no longer accepts
    /// such a source at all, review PB-15). The output is pinned to
    /// `av_image_copy` semantics, and the bounds checks still refuse an
    /// expansion past the allocation.
    #[test]
    fn an_expanded_identity_source_is_copied_by_libav_not_read_in_rust() {
        let (w, h) = (5_u32, 2_u32);
        let src = widened_rgba(w, h, 1, 1);
        assert!(src.stride(0) >= 32, "decoder-like padded stride");
        let spec = ScaleSpec::new(Pixel::RGBA, w + 1, h + 1);
        let mut identity = Scaler::new(spec, spec).unwrap();
        // `check_source` passes: every expanded row is inside the buffer.
        let out: Video = identity.run(&src).unwrap();

        // Reference: `av_image_copy` of the same frame into a fresh,
        // tightly strided buffer.
        let row = usize::try_from(4 * (w + 1)).unwrap();
        let rows = usize::try_from(h + 1).unwrap();
        let mut expected = vec![0_u8; row * rows];
        #[allow(unsafe_code)]
        // SAFETY: `expected` holds `row * rows` bytes, exactly one tight
        // `RGBA` plane of the copied geometry; the source planes were
        // proved in-buffer by the `run` above (`check_source`), and `src`
        // outlives the call.
        unsafe {
            let raw = src.as_ptr();
            let dst_data = [
                expected.as_mut_ptr(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            ];
            let dst_lines = [libc::c_int::try_from(row).unwrap(), 0, 0, 0];
            let src_data = [
                (*raw).data[0].cast_const(),
                core::ptr::null(),
                core::ptr::null(),
                core::ptr::null(),
            ];
            let src_lines = [(*raw).linesize[0], 0, 0, 0];
            ffmpeg::ffi::av_image_copy(
                dst_data.as_ptr(),
                dst_lines.as_ptr(),
                src_data.as_ptr(),
                src_lines.as_ptr(),
                ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_RGBA,
                libc::c_int::try_from(w + 1).unwrap(),
                libc::c_int::try_from(h + 1).unwrap(),
            );
        }
        // Active bytes only: `out` is a plain `alloc_video` frame whose
        // stride padding libav never wrote (review PB-18), so never a
        // whole-plane slice. Every active byte came from the fully
        // initialised source.
        let got: Vec<&[u8]> = crate::frame::plane_rows(&out, 0, row).unwrap().collect();
        assert_eq!(got.len(), rows);
        for (r, line) in got.iter().enumerate() {
            assert_eq!(
                *line,
                &expected[r * row..(r + 1) * row],
                "row {r} differs from av_image_copy"
            );
        }

        // An expansion past the allocation is still refused before libav
        // reads: the bounds checks are unchanged.
        let mut tall = alloc_video(Pixel::RGBA, w, h).unwrap();
        crate::frame::fill_owned_buffers(&mut tall, 0);
        tall.set_height(4096);
        let spec = ScaleSpec::new(Pixel::RGBA, w, 4096);
        let mut identity = Scaler::new(spec, spec).unwrap();
        let err = run_err(&mut identity, &tall);
        assert!(matches!(err, FfmpegError::FrameLayout(_)), "{err}");
    }

    /// Review PB-15 regression: the reviewer's decoder-like `RGBA` 5x2
    /// frame widened to 6 over its stride padding cannot reach `run_into`
    /// (the `compile_fail` examples on [`Scaler::run_into`]). Through `run`
    /// it either errors or yields a plain [`Video`] — the `let` types pin
    /// that — which cannot be wrapped into an `AlphaSource` or a
    /// `ScratchFrame` (the `compile_fail` examples on [`Scaler::run`]); the
    /// only `ScratchFrame` a `run_into` reads is filled through `plane_mut`.
    #[test]
    fn a_widened_decoder_frame_never_becomes_a_scratch_frame() {
        let widened = widened_rgba(5, 2, 1, 0);
        assert_eq!((widened.width(), widened.height()), (6, 2));
        let spec = ScaleSpec::new(Pixel::RGBA, 6, 2);
        let mut identity = Scaler::new(spec, spec).unwrap();
        let copied: Result<Video> = identity.run(&widened);
        let copied = copied.expect("in-allocation widening passes the bounds checks");
        assert_eq!((copied.width(), copied.height()), (6, 2));
        let mut scale = Scaler::new(spec, ScaleSpec::new(Pixel::RGBA, 12, 4)).unwrap();
        let scaled: Result<Video> = scale.run(&widened);
        if let Ok(scaled) = scaled {
            assert_eq!((scaled.width(), scaled.height()), (12, 4));
        }
        // The trusted route: the same 6x2 geometry as a ScratchFrame, every
        // active byte written by Rust, converts and reads back exactly.
        let mut src = ScratchFrame::alloc(Pixel::RGBA, 6, 2).unwrap();
        let (plane, stride) = src.plane_mut(0).unwrap();
        for (i, b) in plane.iter_mut().enumerate() {
            *b = u8::try_from((i % stride) % 251).unwrap();
        }
        let mut out = ScratchFrame::alloc(Pixel::RGBA, 6, 2).unwrap();
        identity.run_into(&src, &mut out).unwrap();
        let ((a, sa), (b, sb)) = (src.plane(0).unwrap(), out.plane(0).unwrap());
        for r in 0..2 {
            assert_eq!(&a[r * sa..r * sa + 24], &b[r * sb..r * sb + 24], "row {r}");
        }
    }

    /// A spec change reallocates through the checked path; a failure there
    /// is an error and leaves no half-built output.
    #[test]
    fn a_failed_reallocation_is_an_error() {
        let mut out = ScratchFrame::alloc(Pixel::GRAY8, 2, 2).unwrap();
        let mut scale = Scaler::new(
            ScaleSpec::new(Pixel::GRAY8, 4, 2),
            ScaleSpec::new(Pixel::GRAY8, 8, 4),
        )
        .unwrap();
        let src = gray_scratch(4, 2);
        crate::frame::fail_next_frame_alloc();
        let err = scale.run_into(&src, &mut out).unwrap_err();
        assert!(matches!(err, FfmpegError::FrameAlloc(_)), "{err}");
        assert_eq!((out.width(), out.height()), (2, 2), "output left intact");
    }
}

#[cfg(test)]
mod colour_tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    /// The luma libswscale makes from a `format` frame whose samples are all at
    /// 200 of 255.
    fn converted(format: Pixel) -> u8 {
        let mut frame = alloc_video(format, 64, 64).unwrap();
        // SAFETY: a static descriptor or null; plain fields are read.
        #[allow(unsafe_code)]
        let (depth, shift) = unsafe {
            let descriptor = ffmpeg::ffi::av_pix_fmt_desc_get(format.into());
            let first = descriptor.as_ref().unwrap().comp[0];
            (first.depth, first.shift)
        };
        for plane in 0..frame.planes() {
            if depth == 32 {
                for sample in frame.data_mut(plane).chunks_exact_mut(4) {
                    sample.copy_from_slice(&(200.0_f32 / 255.0).to_le_bytes());
                }
            } else if depth == 8 {
                frame.data_mut(plane).fill(200);
            } else {
                let sample = (200_u32 * ((1 << depth) - 1) / 255) << shift;
                let bytes = u16::try_from(sample).unwrap().to_le_bytes();
                for pair in frame.data_mut(plane).chunks_exact_mut(2) {
                    pair.copy_from_slice(&bytes);
                }
            }
        }
        let from = ScaleSpec::new(format, 64, 64);
        let to = ScaleSpec::new(Pixel::NV12, 64, 64);
        Scaler::new(from, to).unwrap().run(&frame).unwrap().data(0)[500]
    }

    /// What is reported about the conversion is what the conversion does.
    #[test]
    fn the_reported_range_is_what_libswscale_made() {
        crate::ensure_initialized().unwrap();
        let full = ColorInfo {
            matrix: MatrixCoefficients::Bt709,
            range: ColorRange::Full,
            ..ColorInfo::default()
        };
        for format in [
            Pixel::GRAY8,
            Pixel::GRAY10LE,
            Pixel::GRAY12LE,
            Pixel::GRAY16LE,
            Pixel::GRAYF32LE,
            Pixel::YA8,
            Pixel::YA16LE,
            Pixel::YUVJ420P,
            Pixel::YUVJ422P,
            Pixel::YUVJ444P,
            Pixel::RGB24,
            Pixel::RGBA,
            Pixel::GBRP,
            Pixel::GBRP10LE,
            Pixel::GBRPF32LE,
            Pixel::RGB48LE,
            Pixel::YUV420P,
            Pixel::YUV422P,
            Pixel::YUV444P,
            Pixel::YUVA420P,
            Pixel::YUV420P10LE,
            Pixel::YUV422P10LE,
            Pixel::YUV444P12LE,
        ] {
            let luma = converted(format);
            // Full to limited range: 16 + 200 * 219 / 255 = 188.
            let compressed = luma.abs_diff(188) <= 1;
            assert!(compressed || luma.abs_diff(200) <= 1, "{format:?}: {luma}");
            let reported = color_after_nv12(format, full);
            assert_eq!(
                reported.range == ColorRange::Limited,
                compressed,
                "{format:?} gives {luma}, reported {reported:?}"
            );
        }
        // Without a tag too: these samples are full range by themselves.
        let untagged = color_after_nv12(Pixel::GRAYF32LE, ColorInfo::default());
        assert_eq!(untagged.range, ColorRange::Full);
        assert_eq!(
            color_after_nv12(Pixel::RGB24, full).matrix,
            MatrixCoefficients::Bt601
        );
        assert_eq!(
            color_after_nv12(Pixel::GRAY10LE, full).matrix,
            MatrixCoefficients::Bt709
        );
    }
}
