//! `AVHWFramesContext` / `AVHWDeviceContext` lifecycle scaffold (the `ffmpeg`
//! feature).
//!
//! This is the **only** module in the crate that touches raw libav FFI: every
//! other wrapper rides `ffmpeg_next`'s safe surface. The types here own an
//! `AVBufferRef`-counted hardware device / frames context and free it in `Drop`
//! via `av_buffer_unref`. [`HwDeviceContext`] is wired into the real decode and
//! encode paths: the decode stream creates one and calls
//! [`HwDeviceContext::attach_to_decoder`] (moving CUDA output frames to host via
//! [`transfer_hwframe_to_host`]), and the encoder attaches it via
//! [`HwDeviceContext::attach_to_encoder`]. [`HwFramesContext`] (the explicit
//! frames pool) is built and unit-tested but not yet bound in the decode path
//! (core-engine §7, §8.1, §12) — the remaining GPU-hwaccel scaffold.
//!
//! ## Safety contract (CLAUDE.md §7)
//! * Every `unsafe` block carries a `// SAFETY:` note stating the upheld
//!   invariant.
//! * Each handle owns exactly one ref on its `AVBufferRef` and releases it once
//!   in `Drop`; the pointer is never aliased out.
//! * The handles are `Send` (an owned ref-count may move threads) but **not**
//!   `Sync`: libav hardware contexts require external synchronization for shared
//!   access. They expose no interior mutability, so `!Sync` falls out of the raw
//!   pointer they hold (asserted in tests).
//! * No `extern "C"` callback is installed here; the `get_format`-style decoder
//!   callback that *will* live in the decode path must `catch_unwind` at the
//!   boundary and stay allocation-light (documented at its future call site).

// reason: this is the crate's designated raw-FFI module (CLAUDE.md §7). The
// workspace/crate lint is `unsafe_code = "deny"` (not `forbid`) precisely so
// the hardware-frame lifecycle can use raw libav FFI here; every `unsafe` block
// and `unsafe impl` below carries a `// SAFETY:` comment. No other module in
// the crate is allowed `unsafe`.
#![allow(unsafe_code)]

use std::ffi::CString;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

use ffmpeg::ffi;
use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;

use crate::error::{FfmpegError, Result};
pub use crate::hwdecode::HwDeviceKind;

/// Resolve a [`HwDeviceKind`] to the libav `AVHWDeviceType` discriminant.
///
/// The pure enum + its `libav_name` live in [`crate::hwdecode`] (always
/// compiled, GPU-free); this is the libav-touching resolution, so it lives here
/// in the crate's designated FFI module.
///
/// # Errors
/// Returns [`FfmpegError::UnknownHwDevice`] if `kind` is
/// [`HwDeviceKind::Software`] (no libav hardware device) or the linked `FFmpeg`
/// build does not know the device type.
fn to_av_type(kind: HwDeviceKind) -> Result<ffi::AVHWDeviceType> {
    let name = kind.libav_name();
    // `Software` maps to the empty name — there is no hardware device to open.
    if name.is_empty() {
        return Err(FfmpegError::UnknownHwDevice(name.to_owned()));
    }
    let name_c = CString::new(name).map_err(|_| FfmpegError::UnknownHwDevice(name.to_owned()))?;
    // SAFETY: `av_hwdevice_find_type_by_name` reads a NUL-terminated C string
    // (guaranteed by `CString`) and returns a plain enum by value; it has no
    // ownership effects and cannot fail destructively. `name_c` outlives the
    // call.
    let ty = unsafe { ffi::av_hwdevice_find_type_by_name(name_c.as_ptr()) };
    if ty == ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE {
        Err(FfmpegError::UnknownHwDevice(name.to_owned()))
    } else {
        Ok(ty)
    }
}

/// An owned reference to an `AVHWDeviceContext` (a GPU device handle).
///
/// Created with [`HwDeviceContext::create`]; the ref is released in `Drop`.
pub struct HwDeviceContext {
    /// Non-null `AVBufferRef*` owning one ref on the device context.
    ptr: NonNull<ffi::AVBufferRef>,
    kind: HwDeviceKind,
}

// SAFETY: the handle owns a heap `AVBufferRef` ref-count with no thread-affine
// interior state exposed; moving the owned ref between threads is sound. It is
// deliberately NOT `Sync` (no `unsafe impl Sync`): libav hardware contexts must
// be externally synchronized for shared access, and `*mut` is `!Sync` by
// default, so leaving `Sync` underived enforces that.
unsafe impl Send for HwDeviceContext {}

impl HwDeviceContext {
    /// Create a hardware device context for `kind`, optionally selecting a
    /// specific device (e.g. `"0"` / a DRM render node); `None` uses the
    /// default.
    ///
    /// This **requires a working GPU/driver at runtime**: with none present it
    /// returns a typed error instead of panicking, which is exactly how the
    /// GPU-free CI path exercises it.
    ///
    /// # Errors
    /// * [`FfmpegError::UnknownHwDevice`] — device type absent from this build.
    /// * [`FfmpegError::HwContext`] — libav could not create the device
    ///   (no driver / no device / bad selector).
    pub fn create(kind: HwDeviceKind, device: Option<&str>) -> Result<Self> {
        let ty = to_av_type(kind)?;
        let device_c = match device {
            Some(d) => {
                Some(CString::new(d).map_err(|_| FfmpegError::UnknownHwDevice(d.to_owned()))?)
            }
            None => None,
        };
        let device_ptr = device_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());

        let mut raw: *mut ffi::AVBufferRef = std::ptr::null_mut();
        // SAFETY: `out` is a valid out-pointer to `raw` for the created buffer
        // ref; `ty` is a valid enum; `device_ptr` is either null or a
        // NUL-terminated string that outlives the call (`device_c` is still in
        // scope); opts/flags are null/0. On success libav writes a non-null
        // owning ref to `raw`; on failure it leaves it null and returns
        // negative. We take ownership of exactly that one ref below.
        let out = std::ptr::addr_of_mut!(raw);
        let rc =
            unsafe { ffi::av_hwdevice_ctx_create(out, ty, device_ptr, std::ptr::null_mut(), 0) };
        if rc < 0 {
            return Err(FfmpegError::HwContext(ffmpeg::Error::from(rc)));
        }
        let ptr = NonNull::new(raw).ok_or(FfmpegError::HwContext(ffmpeg::Error::Bug))?;
        Ok(Self { ptr, kind })
    }

    /// The device family this context targets.
    #[must_use]
    pub const fn kind(&self) -> HwDeviceKind {
        self.kind
    }

    /// Borrow the raw `AVBufferRef*` (for wiring into a decoder/frames context).
    ///
    /// The pointer stays owned by `self`; callers must not free it.
    #[must_use]
    pub fn as_raw(&self) -> *mut ffi::AVBufferRef {
        self.ptr.as_ptr()
    }

    /// Attach this device context to a not-yet-opened codec `context` (decoder
    /// **or** encoder) so the codec runs its hardware path on this GPU.
    ///
    /// Sets the context's `hw_device_ctx` to a **new owning reference** on this
    /// device buffer (via `av_buffer_ref`), which libav frees when the codec
    /// context is freed; `self` keeps its own ref. Must be called **before**
    /// `avcodec_open2` (i.e. before `Decoder::open`/`Video::open_as`), which is
    /// the only time libav reads `hw_device_ctx`.
    ///
    /// This is the shared raw-FFI body behind [`Self::attach_to_decoder`] and
    /// [`Self::attach_to_encoder`]; both reach the same not-yet-opened
    /// `codec::context::Context` (the encoder via its `DerefMut` chain).
    ///
    /// # Errors
    /// Returns [`FfmpegError::HwContext`] if libav cannot take a new reference on
    /// the device buffer (out of memory) — the caller then degrades to software
    /// / the default device.
    fn attach_to_codec_ctx(&self, context: &mut ffmpeg::codec::context::Context) -> Result<()> {
        // SAFETY: `self.ptr` is a live, non-null owning ref on the device
        // context (the `NonNull` invariant). `av_buffer_ref` returns a NEW
        // independent owning ref (or null on OOM) without consuming ours. We
        // hand that new ref to the codec context's `hw_device_ctx`, which libav
        // takes ownership of and unrefs on `avcodec_free_context`. `context` is
        // exclusively borrowed `&mut`, so writing the field is not aliased.
        // `as_mut_ptr` is `unsafe` only because it hands out the raw context
        // pointer; we use it solely to write the single scalar field below.
        unsafe {
            let new_ref = ffi::av_buffer_ref(self.ptr.as_ptr());
            if new_ref.is_null() {
                return Err(FfmpegError::HwContext(ffmpeg::Error::Bug));
            }
            let ctx_ptr = context.as_mut_ptr();
            (*ctx_ptr).hw_device_ctx = new_ref;
        }
        Ok(())
    }

    /// Attach this device context to a not-yet-opened decoder `context` so the
    /// decoder runs its hardware path on this GPU.
    ///
    /// A thin wrapper over [`Self::attach_to_codec_ctx`]; see it for the
    /// reference-counting + ordering contract. Must be called **before**
    /// `Decoder::open`/`video()`.
    ///
    /// # Errors
    /// Returns [`FfmpegError::HwContext`] if libav cannot take a new reference on
    /// the device buffer (out of memory) — the caller then degrades to software.
    pub fn attach_to_decoder(&self, context: &mut ffmpeg::codec::context::Context) -> Result<()> {
        self.attach_to_codec_ctx(context)
    }

    /// Attach this device context to a not-yet-opened video `encoder` so the
    /// encoder runs its hardware path (e.g. NVENC) on this GPU — the encode-side
    /// mirror of [`Self::attach_to_decoder`].
    ///
    /// `encoder::video::Video` derefs (`DerefMut`) through `encoder::Encoder`
    /// down to the underlying `codec::context::Context`, so writing
    /// `hw_device_ctx` on the deref'd `&mut Context` configures the *same*
    /// not-yet-opened context libav reads in `avcodec_open2`. Must be called
    /// **before**
    /// [`Video::open_as`](ffmpeg::codec::encoder::video::Video::open_as), which is
    /// the only time libav reads `hw_device_ctx`. Pins the chosen CUDA ordinal so
    /// encode lands on the admission-selected GPU instead of defaulting to
    /// ordinal 0 (Tier-2 P1a).
    ///
    /// # Errors
    /// Returns [`FfmpegError::HwContext`] if libav cannot take a new reference on
    /// the device buffer (out of memory) — the caller then degrades to a
    /// default-device open (never a panic).
    pub fn attach_to_encoder(
        &self,
        encoder: &mut ffmpeg::codec::encoder::video::Video,
    ) -> Result<()> {
        // Auto-deref coerces `&mut Video` through its `DerefMut` chain
        // (Video -> Encoder -> codec::context::Context) to the `&mut Context`
        // parameter — the same not-yet-opened context libav reads in `open_as`.
        self.attach_to_codec_ctx(encoder)
    }
}

static D2H_BYTES: AtomicU64 = AtomicU64::new(0);
static H2D_BYTES: AtomicU64 = AtomicU64::new(0);
static RESIDENT_FRAMES: AtomicU64 = AtomicU64::new(0);

/// Observed explicit libav host/device transfers in this process. Values are
/// logical image bytes for successful copies; CUDA driver-internal traffic,
/// implicit codec copies and graphics API traffic are not observable here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CudaTransferSnapshot {
    /// Bytes passed to host image planes by explicit downloads.
    pub device_to_host_bytes: u64,
    /// Bytes passed to CUDA image planes by explicit uploads.
    pub host_to_device_bytes: u64,
    /// Decoded GPU frames successfully submitted without an explicit upload.
    pub resident_submissions: u64,
}

/// Read the process-wide CUDA transfer counters (not a transactional snapshot).
#[must_use]
pub fn cuda_transfer_snapshot() -> CudaTransferSnapshot {
    CudaTransferSnapshot {
        device_to_host_bytes: D2H_BYTES.load(Ordering::Relaxed),
        host_to_device_bytes: H2D_BYTES.load(Ordering::Relaxed),
        resident_submissions: RESIDENT_FRAMES.load(Ordering::Relaxed),
    }
}

fn image_bytes(frame: &ffmpeg::frame::Video) -> u64 {
    // SAFETY: format and geometry are copied scalars; alignment 1 counts active
    // bytes including chroma rounding but excludes pitch padding.
    let n = unsafe {
        ffi::av_image_get_buffer_size(
            frame.format().into(),
            i32::try_from(frame.width()).unwrap_or(0),
            i32::try_from(frame.height()).unwrap_or(0),
            1,
        )
    };
    u64::try_from(n).unwrap_or(0)
}

fn add_count(counter: &AtomicU64, count: u64) {
    let mut old = counter.load(Ordering::Relaxed);
    while let Err(actual) = counter.compare_exchange_weak(
        old,
        old.saturating_add(count),
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        old = actual;
    }
}

pub(crate) fn count_resident_submission() {
    add_count(&RESIDENT_FRAMES, 1);
}

/// Request CUDA rather than the CUVID wrapper's native host output.
pub(crate) fn request_cuda_decode(context: &mut ffmpeg::codec::context::Context) {
    // SAFETY: caller owns the unopened codec context and mutably borrows it.
    unsafe {
        let ctx = context.as_mut_ptr();
        (*ctx).pix_fmt = Pixel::CUDA.into();
        (*ctx).get_format = Some(select_cuda);
    }
}

unsafe extern "C" fn select_cuda(
    _: *mut ffi::AVCodecContext,
    offered: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    use ffi::AVPixelFormat::{AV_PIX_FMT_CUDA, AV_PIX_FMT_NONE};
    std::panic::catch_unwind(|| {
        if offered.is_null() {
            return AV_PIX_FMT_NONE;
        }
        let mut entry = offered;
        // SAFETY: libav's get_format ABI supplies a list terminated by NONE.
        unsafe {
            while *entry != AV_PIX_FMT_NONE {
                if *entry == AV_PIX_FMT_CUDA {
                    return AV_PIX_FMT_CUDA;
                }
                entry = entry.add(1);
            }
        }
        AV_PIX_FMT_NONE
    })
    .unwrap_or(AV_PIX_FMT_NONE)
}

/// One immutable decoder surface. Cannot be used as a host image through
/// this API. Its `AVFrame` holds the decoder's buffer until all libav refs drop.
pub struct CudaDecodedSurface(ffmpeg::frame::Video);

impl CudaDecodedSurface {
    pub(crate) fn take_from(decoded: ffmpeg::frame::Video) -> Option<Self> {
        (is_cuda_frame(&decoded) && frames_info(&decoded).is_some()).then_some(Self(decoded))
    }

    /// Visible image dimensions, not allocation pitch or coded alignment.
    #[must_use]
    pub fn dimensions(&self) -> (u32, u32) {
        (self.0.width(), self.0.height())
    }

    /// Storage format of the device planes, not the opaque `CUDA` format.
    #[must_use]
    pub fn software_format(&self) -> Pixel {
        frames_info(&self.0).map_or(Pixel::None, |(_, pixel)| pixel)
    }

    /// Materialize a host frame on demand.
    ///
    /// # Errors
    /// Returns the underlying transfer or frame property copy error.
    pub fn download(&self) -> Result<ffmpeg::frame::Video> {
        let mut host = ffmpeg::frame::Video::empty();
        transfer_hwframe_to_host(&self.0, &mut host)?;
        Ok(host)
    }

    /// Retain the *same* device context, not a newly created context on an
    /// ordinal that might refer to the same physical device.
    ///
    /// # Errors
    /// Returns a hardware context error when a device ref cannot be acquired.
    pub fn device(&self) -> Result<HwDeviceContext> {
        // SAFETY: the AVFrame owns its pool which owns this device ref. An
        // additional reference is independently owned by the returned handle.
        #[allow(clippy::cast_ptr_alignment)]
        let ptr = unsafe {
            let frame = self.0.as_ptr();
            let pool = (*(*frame).hw_frames_ctx)
                .data
                .cast::<ffi::AVHWFramesContext>();
            ffi::av_buffer_ref((*pool).device_ref)
        };
        let ptr = NonNull::new(ptr).ok_or(FfmpegError::HwContext(ffmpeg::Error::Bug))?;
        Ok(HwDeviceContext {
            ptr,
            kind: HwDeviceKind::Cuda,
        })
    }

    /// Clone only libav buffer references, never the device planes.
    ///
    /// # Errors
    /// Returns an error when libav cannot allocate frame references.
    pub fn try_reference(&self) -> Result<Self> {
        let mut out = ffmpeg::frame::Video::empty();
        // SAFETY: `out` and the source are distinct live AVFrames. The new
        // ref retains buffers, not copies; C does not retain frame pointers.
        let rc = unsafe { ffi::av_frame_ref(out.as_mut_ptr(), self.0.as_ptr()) };
        hw_result(rc)?;
        Ok(Self(out))
    }

    pub(crate) fn reference_at(&self, pts: i64) -> Result<ffmpeg::frame::Video> {
        let mut out = self.try_reference()?.0;
        out.set_pts(Some(pts));
        out.set_kind(ffmpeg::picture::Type::None);
        Ok(out)
    }
}

fn frames_info(frame: &ffmpeg::frame::Video) -> Option<(*mut u8, Pixel)> {
    // SAFETY: the live AVFrame owns its frames context (when present), which
    // in turn owns its device ref. Only immutable fields are read here.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        let frames = (*frame.as_ptr()).hw_frames_ctx.as_ref()?;
        let ctx = frames.data.cast::<ffi::AVHWFramesContext>().as_ref()?;
        let device = ctx.device_ref.as_ref()?;
        (ctx.format == Pixel::CUDA.into()).then(|| (device.data, ctx.sw_format.into()))
    }
}

fn hw_result(rc: i32) -> Result<()> {
    if rc < 0 {
        Err(FfmpegError::HwContext(ffmpeg::Error::from(rc)))
    } else {
        Ok(())
    }
}

/// Whether a decoded frame is a CUDA hardware surface (pixel format
/// [`Pixel::CUDA`]) — i.e. its pixels live in device memory and must be
/// downloaded with [`transfer_hwframe_to_host`] before the host pipeline can
/// read them.
///
/// The `*_cuvid` wrapper decoders normally output host NV12 directly (they do
/// the NVDEC decode + download internally), in which case this is `false` and no
/// transfer is needed; this predicate exists so the decode loop stays correct if
/// a future build is configured to return CUDA frames.
#[must_use]
pub fn is_cuda_frame(frame: &ffmpeg::frame::Video) -> bool {
    frame.format() == Pixel::CUDA
}

/// The coded `(width, height)` a demuxed stream's codec parameters declare, or
/// `(0, 0)` when unknown/negative. Read before opening a decoder so the NVDEC
/// fused resize can be planned (inv #6).
#[must_use]
pub(crate) fn parameters_size(params: &ffmpeg::codec::Parameters) -> (u32, u32) {
    // SAFETY: `params` owns (or borrows from its stream) a valid
    // `AVCodecParameters` for the borrow's lifetime; `width`/`height` are plain
    // `int` scalar reads with no ownership or aliasing effects.
    let (w, h) = unsafe {
        let raw = params.as_ptr();
        ((*raw).width, (*raw).height)
    };
    (u32::try_from(w).unwrap_or(0), u32::try_from(h).unwrap_or(0))
}

/// A copy of `params` without its extradata.
pub(crate) fn without_extradata(params: &ffmpeg::codec::Parameters) -> ffmpeg::codec::Parameters {
    let mut copy = params.clone();
    // SAFETY: `copy` is a deep copy (`avcodec_parameters_copy`) that this
    // function alone holds. Its `extradata` was allocated by libav or is null,
    // which `av_freep` allows; `av_freep` frees it and nulls the pointer, and
    // the size is cleared with it, so nothing reads or frees it again.
    unsafe {
        let raw = copy.as_mut_ptr();
        ffi::av_freep(std::ptr::addr_of_mut!((*raw).extradata).cast());
        (*raw).extradata_size = 0;
    }
    copy
}

/// Download a hardware (e.g. CUDA/NVDEC) `src` frame into the host `dst` frame
/// via `av_hwframe_transfer_data` — the **budgeted CPU↔GPU copy** at the decode
/// boundary (core-engine §8.1). `dst` is left as a host frame in the surface
/// pool's software format (NV12 / P010), exactly what the rest of the pipeline
/// consumes (invariant #5).
///
/// On entry `dst` is reset to an empty frame so libav allocates a correctly
/// sized host buffer in the source's software format; on success its `pts` and
/// best-effort timestamp are copied across so downstream PTS handling is
/// unchanged.
///
/// # Errors
/// Returns [`FfmpegError::HwContext`] if the transfer fails (e.g. driver/device
/// error) — the caller logs once and degrades to software for that source, never
/// crashing the output (invariants #1/#2).
pub fn transfer_hwframe_to_host(
    src: &ffmpeg::frame::Video,
    dst: &mut ffmpeg::frame::Video,
) -> Result<()> {
    // A fresh destination so libav picks the surface pool's software format and
    // allocates a matching host buffer for the download.
    *dst = ffmpeg::frame::Video::empty();
    // SAFETY: `src` and `dst` are valid, distinct `AVFrame`s (owned by the
    // caller's bindings). `av_hwframe_transfer_data(dst, src, 0)` reads the GPU
    // surface referenced by `src->hw_frames_ctx` and writes host planes into
    // `dst`, allocating `dst`'s buffer; it does not take ownership of either
    // frame. The `&mut`/`&` borrows guarantee `dst != src` and exclusive write
    // access to `dst`. A negative return is a recoverable error surfaced below.
    let rc = unsafe { ffi::av_hwframe_transfer_data(dst.as_mut_ptr(), src.as_ptr(), 0) };
    if rc < 0 {
        return Err(FfmpegError::HwContext(ffmpeg::Error::from(rc)));
    }
    add_count(&D2H_BYTES, image_bytes(dst));
    // SAFETY: both frames are live and distinct. Libav copies or refs frame
    // properties (not pixels), including color, timestamps and A53 side data.
    hw_result(unsafe { ffi::av_frame_copy_props(dst.as_mut_ptr(), src.as_ptr()) })
}

impl Drop for HwDeviceContext {
    fn drop(&mut self) {
        let mut raw = self.ptr.as_ptr();
        // SAFETY: `raw` is the single owning ref this handle holds (non-null by
        // the `NonNull` invariant). `av_buffer_unref` takes the address of
        // `raw`, releases exactly one ref, and nulls the local pointer; we never
        // touch `self.ptr` again. This is a synchronous free — never run inside
        // a Tokio async destructor (CLAUDE.md §7); callers drop hardware handles
        // on their data-plane thread.
        unsafe {
            ffi::av_buffer_unref(std::ptr::addr_of_mut!(raw));
        }
    }
}

/// Geometry + format of a hardware frame pool to allocate.
#[derive(Debug, Clone, Copy)]
pub struct HwFramesSpec {
    /// The hardware pixel format (e.g. [`Pixel::CUDA`], [`Pixel::VAAPI`]).
    pub hw_format: Pixel,
    /// The software pixel format the surfaces decode to / are read back as
    /// (e.g. [`Pixel::NV12`], [`Pixel::P010LE`]).
    pub sw_format: Pixel,
    /// Surface width.
    pub width: u32,
    /// Surface height.
    pub height: u32,
    /// Initial pool size (surfaces pre-allocated); `0` lets libav choose.
    pub initial_pool_size: u32,
}

/// An owned reference to an `AVHWFramesContext` (a pool of GPU surfaces) tied to
/// a device context.
///
/// Created with [`HwFramesContext::create`]; the ref is released in `Drop`.
pub struct HwFramesContext {
    ptr: NonNull<ffi::AVBufferRef>,
    spec: HwFramesSpec,
}

// SAFETY: same contract as `HwDeviceContext` — owns one `AVBufferRef` ref,
// movable across threads, intentionally `!Sync`.
unsafe impl Send for HwFramesContext {}

impl HwFramesContext {
    /// Allocate and initialize a hardware frames context (surface pool) on
    /// `device` with the given `spec`.
    ///
    /// # Errors
    /// * [`FfmpegError::HwContext`] — allocation or initialization failed
    ///   (e.g. the device cannot back the requested format/size).
    pub fn create(device: &HwDeviceContext, spec: HwFramesSpec) -> Result<Self> {
        // SAFETY: `device.as_raw()` is a live, non-null `AVBufferRef*` owned by
        // `device` which outlives this call. `av_hwframe_ctx_alloc` returns a
        // new owning ref (or null) derived from it; it does not consume the
        // device ref.
        let raw = unsafe { ffi::av_hwframe_ctx_alloc(device.as_raw()) };
        let ptr = NonNull::new(raw).ok_or(FfmpegError::HwContext(ffmpeg::Error::Bug))?;

        // SAFETY: `ptr` is the just-allocated, non-null frames-context buffer.
        // Its `.data` is an `AVHWFramesContext*` (libav guarantees this for a
        // buffer from `av_hwframe_ctx_alloc`, and that the storage is correctly
        // aligned for the struct). We write only scalar configuration fields
        // before init; no aliasing, the pointer is exclusively ours here.
        // reason (cast_ptr_alignment): libav allocates `data` aligned for
        // `AVHWFramesContext`; the `*mut u8` field type is just how the C ABI
        // exposes an opaque pointer.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            let frames = ptr.as_ptr();
            let ctx = (*frames).data.cast::<ffi::AVHWFramesContext>();
            (*ctx).format = pixel_to_av(spec.hw_format);
            (*ctx).sw_format = pixel_to_av(spec.sw_format);
            (*ctx).width = i32::try_from(spec.width).unwrap_or(i32::MAX);
            (*ctx).height = i32::try_from(spec.height).unwrap_or(i32::MAX);
            (*ctx).initial_pool_size = i32::try_from(spec.initial_pool_size).unwrap_or(i32::MAX);
        }

        // SAFETY: `ptr` is a valid, configured frames-context ref. `av_hwframe_ctx_init`
        // finalizes the pool and returns negative on failure without taking
        // ownership of our ref; on failure we still own `ptr` and free it via the
        // `Drop` of the temporary handle constructed below.
        let rc = unsafe { ffi::av_hwframe_ctx_init(ptr.as_ptr()) };
        let handle = Self { ptr, spec };
        if rc < 0 {
            // `handle`'s `Drop` releases the ref; surface the typed error.
            drop(handle);
            return Err(FfmpegError::HwContext(ffmpeg::Error::from(rc)));
        }
        Ok(handle)
    }

    /// Attach this pool to an unopened encoder and configure opaque CUDA input.
    pub(crate) fn attach_to_encoder(
        &self,
        ctx: &mut ffmpeg::codec::encoder::video::Video,
    ) -> Result<()> {
        // SAFETY: this is an unopened, exclusively borrowed encoder. On
        // success its context owns the additional pool reference.
        unsafe {
            let raw = ctx.as_mut_ptr();
            if !(*raw).hw_frames_ctx.is_null() {
                return Err(FfmpegError::FrameMismatch(
                    "encoder already has a hardware pool",
                ));
            }
            let frames = ffi::av_buffer_ref(self.as_raw());
            if frames.is_null() {
                return Err(FfmpegError::HwContext(ffmpeg::Error::Bug));
            }
            (*raw).hw_frames_ctx = frames;
        }
        ctx.set_format(Pixel::CUDA);
        Ok(())
    }

    pub(crate) fn accepts(&self, surface: &CudaDecodedSurface) -> bool {
        // SAFETY: the live pool owns its device. No writes or raw refs escape.
        #[allow(clippy::cast_ptr_alignment)]
        let device = unsafe {
            let ctx = (*self.as_raw()).data.cast::<ffi::AVHWFramesContext>();
            (*(*ctx).device_ref).data
        };
        surface.dimensions() == (self.spec.width, self.spec.height)
            && frames_info(&surface.0) == Some((device, self.spec.sw_format))
    }

    pub(crate) fn upload(&self, host: &ffmpeg::frame::Video) -> Result<ffmpeg::frame::Video> {
        if host.format() != self.spec.sw_format
            || (host.width(), host.height()) != (self.spec.width, self.spec.height)
        {
            return Err(FfmpegError::FrameMismatch(
                "host input does not match encoder pool",
            ));
        }
        let mut dst = ffmpeg::frame::Video::empty();
        // SAFETY: the context is initialized and dst is an owned empty frame.
        hw_result(unsafe { ffi::av_hwframe_get_buffer(self.as_raw(), dst.as_mut_ptr(), 0) })?;
        // SAFETY: dst owns hardware buffers; host is distinct and was checked
        // for the exact software format and geometry this transfer expects.
        hw_result(unsafe { ffi::av_hwframe_transfer_data(dst.as_mut_ptr(), host.as_ptr(), 0) })?;
        add_count(&H2D_BYTES, image_bytes(host));
        // SAFETY: both frames remain valid, and only dst is written.
        hw_result(unsafe { ffi::av_frame_copy_props(dst.as_mut_ptr(), host.as_ptr()) })?;
        Ok(dst)
    }

    /// The spec this pool was created with.
    #[must_use]
    pub const fn spec(&self) -> HwFramesSpec {
        self.spec
    }

    /// Borrow the raw `AVBufferRef*` (for wiring into a decoder's
    /// `hw_frames_ctx`). Stays owned by `self`.
    #[must_use]
    pub fn as_raw(&self) -> *mut ffi::AVBufferRef {
        self.ptr.as_ptr()
    }
}

impl Drop for HwFramesContext {
    fn drop(&mut self) {
        let mut raw = self.ptr.as_ptr();
        // SAFETY: `raw` is the single owning ref this handle holds (non-null).
        // `av_buffer_unref` takes the address of `raw`, releases exactly one
        // ref, and nulls the local; we never reuse `self.ptr`. Synchronous
        // free — not inside an async destructor (CLAUDE.md §7).
        unsafe {
            ffi::av_buffer_unref(std::ptr::addr_of_mut!(raw));
        }
    }
}

/// Convert an `ffmpeg_next` [`Pixel`] into the raw `AVPixelFormat` enum the FFI
/// fields expect. This goes through `ffmpeg_next`'s own `From` impl, so it
/// stays correct across versions.
fn pixel_to_av(format: Pixel) -> ffi::AVPixelFormat {
    format.into()
}

#[cfg(test)]
mod cuda_tests {
    use super::*;
    use ffmpeg::frame::Video;

    #[test]
    fn cuda_logical_bytes_exclude_stride_padding_and_count_chroma() {
        let _ = crate::decode::ensure_initialized();
        let nv12 = Video::new(Pixel::NV12, 18, 10);
        let p010 = Video::new(Pixel::P010LE, 18, 10);
        assert!(nv12.stride(0) > 18);
        assert_eq!(image_bytes(&nv12), 270);
        assert_eq!(image_bytes(&p010), 540);
    }

    #[test]
    fn cuda_failed_download_does_not_count_or_return_pixels() {
        let mut host = Video::empty();
        let input = Video::new(Pixel::NV12, 32, 32);
        let before = cuda_transfer_snapshot();
        assert!(transfer_hwframe_to_host(&input, &mut host).is_err());
        assert_eq!(cuda_transfer_snapshot(), before);
        assert!(CudaDecodedSurface::take_from(input).is_none());
    }

    #[test]
    fn cuda_format_callback_does_not_select_lossy_host_fallback() {
        use ffi::AVPixelFormat::{AV_PIX_FMT_CUDA, AV_PIX_FMT_NONE, AV_PIX_FMT_NV12};
        let offered = [AV_PIX_FMT_NV12, AV_PIX_FMT_CUDA, AV_PIX_FMT_NONE];
        let only_host = [AV_PIX_FMT_NV12, AV_PIX_FMT_NONE];
        // SAFETY: both borrowed arrays have the required NONE terminator.
        unsafe {
            assert_eq!(
                select_cuda(std::ptr::null_mut(), offered.as_ptr()),
                AV_PIX_FMT_CUDA
            );
            assert_eq!(
                select_cuda(std::ptr::null_mut(), only_host.as_ptr()),
                AV_PIX_FMT_NONE
            );
        }
    }
}
