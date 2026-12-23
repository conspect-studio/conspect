//! Safe demuxer over `libavformat` (the `ffmpeg` feature).
//!
//! [`Demuxer`] opens a URL/file, exposes each stream's parameters as a pure
//! [`StreamParams`] snapshot, reads coded packets, and seeks. It owns one
//! `AVFormatContext` (input) and frees it in `Drop` (via `ffmpeg_next`, which
//! owns the raw FFI). The context is `Send + !Sync` by construction.
//!
//! ## Timestamps are *input* timestamps
//! [`ReadPacket::pts`]/[`ReadPacket::dts`] are raw values in the stream's
//! time-base (carried alongside as [`StreamParams::time_base`]). They are
//! **input** timestamps — the engine rebases and the output clock re-stamps
//! everything (invariants #1/#3). Nothing read here is forwarded to a muxer
//! untouched.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ffmpeg::codec::Parameters;
use ffmpeg::format::stream::Disposition;
use ffmpeg::media::Type;
use ffmpeg_next as ffmpeg;

use multiview_core::stream::{
    Bcp47, StableStreamId, StreamDescriptor, StreamDetail, StreamInventory, StreamKind,
};
use multiview_core::time::Rational;

use crate::convert::{from_ff_rational, MediaKind};
use crate::decode::ensure_initialized;
use crate::error::{FfmpegError, Result};
use crate::idr::{is_idr, CodecKind, NalFraming};

/// A pure, owned snapshot of one stream's parameters.
///
/// Borrows nothing from the [`Demuxer`], so it can be stored, logged, or sent
/// across threads while the demuxer keeps reading.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct StreamParams {
    /// Index of this stream within the container.
    pub index: usize,
    /// The media kind (video / audio / other).
    pub kind: MediaKind,
    /// The codec id name (e.g. `"h264"`, `"aac"`), as reported by libav.
    pub codec_name: String,
    /// The stream time-base (exact rational; **never** a float fps).
    pub time_base: Rational,
    /// Average frame rate, if the container declares one (video streams).
    pub avg_frame_rate: Option<Rational>,
    /// Video width in pixels (`0` for non-video / unknown).
    pub width: u32,
    /// Video height in pixels (`0` for non-video / unknown).
    pub height: u32,
    /// Audio sample rate in Hz (`0` for non-audio / unknown).
    pub sample_rate: u32,
    /// Audio channel count (`0` for non-audio / unknown).
    pub channels: u16,
    /// The stream's `language` metadata tag (BCP-47 / ISO 639 as declared by the
    /// container), if present. Used to resolve a caption rendition by language.
    pub language: Option<String>,
}

/// A read coded packet plus the index of the stream it belongs to.
///
/// The packet's `pts`/`dts` are raw stream-time-base values — input timestamps,
/// never forwarded to a muxer without rebasing/re-stamping.
pub struct ReadPacket {
    /// The stream index this packet belongs to.
    pub stream_index: usize,
    /// The underlying libav packet (ref-counted; freed on drop).
    pub packet: ffmpeg::codec::packet::Packet,
}

impl ReadPacket {
    /// Raw presentation timestamp in stream time-base ticks, if present.
    #[must_use]
    pub fn pts(&self) -> Option<i64> {
        self.packet.pts()
    }

    /// Raw decode timestamp in stream time-base ticks, if present.
    #[must_use]
    pub fn dts(&self) -> Option<i64> {
        self.packet.dts()
    }

    /// Packet payload size in bytes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.packet.size()
    }

    /// Whether the packet is flagged as a keyframe.
    ///
    /// **Not** an IDR test (GP-1, ADR-0030): `FFmpeg` sets `AV_PKT_FLAG_KEY` for
    /// HEVC CRA / open-GOP and H.264 recovery-point-SEI I-frames too, whose
    /// leading pictures reference now-absent frames. For passthrough recovery
    /// re-anchoring use [`ReadPacket::is_idr`], the strict random-access test.
    #[must_use]
    pub fn is_key(&self) -> bool {
        self.packet.is_key()
    }

    /// Whether this access unit is a **strict** IDR / clean random-access point
    /// for `(codec, framing)` — the gate for re-anchoring a guarded passthrough
    /// on recovery (GP-1, ADR-0030 boundary 2).
    ///
    /// Unlike [`ReadPacket::is_key`] this inspects the coded NAL/OBU bytes:
    /// H.264 `nal_unit_type == 5`; HEVC `IDR_W_RADL (19)` / `IDR_N_LP (20)`
    /// (rejecting CRA / BLA); AV1 a KEY frame in a temporal unit carrying a
    /// sequence header. It returns `false` for an empty packet or any input it
    /// cannot positively classify (a missed IDR only delays recovery; a false
    /// IDR would splice garbage). Derive `(codec, framing)` once per stream with
    /// [`Demuxer::stream_idr_framing`].
    #[must_use]
    pub fn is_idr(&self, codec: CodecKind, framing: NalFraming) -> bool {
        self.packet
            .data()
            .is_some_and(|bytes| is_idr(bytes, codec, framing))
    }
}

/// Sentinel meaning "no deadline is armed" in [`ReadDeadline`].
const DEADLINE_DISARMED: u64 = 0;

/// A cancellation input for the libav interrupt callback (design C1, media
/// player runtime load): the open serves generation `mine`; a newer request
/// stores a different value in `current`, which aborts the open at the next
/// callback poll while the demuxer's cancel is armed. `stop` aborts
/// unconditionally.
///
/// The two `Arc`s keep the shared atomics alive for as long as the
/// `AVFormatContext` that polls them exists, whichever owner drops first.
#[derive(Debug, Clone)]
pub struct CancelToken {
    current: Arc<AtomicU64>,
    mine: u64,
    stop: Arc<AtomicBool>,
}

impl CancelToken {
    /// A token for an open serving generation `mine`, cancelled when
    /// `current != mine` (while armed) or when `stop` is set.
    #[must_use]
    pub fn new(current: Arc<AtomicU64>, mine: u64, stop: Arc<AtomicBool>) -> Self {
        Self {
            current,
            mine,
            stop,
        }
    }

    /// The generation this open serves.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.mine
    }

    /// Whether the token asks for an abort right now, given `armed`.
    #[must_use]
    pub fn is_cancelled(&self, armed: bool) -> bool {
        should_interrupt_cancellable(
            0,
            DEADLINE_DISARMED,
            self.current.load(Ordering::Acquire),
            self.mine,
            armed,
            self.stop.load(Ordering::Acquire),
        )
    }
}

/// Shared, lock-free interrupt state read by the `AVIOInterruptCB` callback.
///
/// The callback runs on a **foreign / libav I/O thread** while a call is blocked
/// (GP-0, ADR-0030). It must be allocation-light and must never let a Rust panic
/// unwind across the FFI boundary, so it does nothing but compare integers: an
/// `AtomicU64` deadline (nanoseconds since `base`, or [`DEADLINE_DISARMED`])
/// against the elapsed time and, for a cancellable open, the generation and stop
/// atomics of its [`CancelToken`]. The owning [`Demuxer`] keeps this `Box` alive
/// for the whole life of the context and frees it in `Drop` (no leak, unlike
/// `ffmpeg_next::format::input_with_interrupt`, which leaks the closure).
struct ReadDeadline {
    /// Monotonic base captured at construction; the deadline is relative to it.
    base: Instant,
    /// Nanoseconds-since-`base` past which a blocked read must abort, or
    /// [`DEADLINE_DISARMED`] when no deadline is armed.
    deadline_ns: AtomicU64,
    /// Absolute multi-call phase deadline; reads may only shorten it, never
    /// re-arm it farther out. Zero is disarmed.
    phase_deadline_ns: AtomicU64,
    /// The cancellation input, `None` for a deadline-only open.
    cancel: Option<CancelToken>,
    /// Whether a generation change cancels: set while opening, probing and
    /// priming, cleared before the clip is staged so a later generation can never
    /// abort reads of a committed clip.
    armed: AtomicBool,
    /// The context is being closed: nothing cancels it any more, so a stop does
    /// not keep libav from ending the session with its peer (an RTSP
    /// `TEARDOWN`, an RTMP `deleteStream`).
    closing: AtomicBool,
}

impl ReadDeadline {
    /// A fresh, disarmed deadline anchored at `now`.
    fn new() -> Self {
        Self::with_cancel(None)
    }

    /// A fresh, disarmed deadline with an optional (armed) cancellation token.
    fn with_cancel(cancel: Option<CancelToken>) -> Self {
        let armed = cancel.is_some();
        Self {
            base: Instant::now(),
            deadline_ns: AtomicU64::new(DEADLINE_DISARMED),
            phase_deadline_ns: AtomicU64::new(DEADLINE_DISARMED),
            cancel,
            armed: AtomicBool::new(armed),
            closing: AtomicBool::new(false),
        }
    }

    /// Arm the deadline to `timeout` from now (saturating into the `base`
    /// timeline; clamped away from the disarmed sentinel).
    fn arm(&self, timeout: Duration) {
        let elapsed = self.base.elapsed();
        let at = elapsed.saturating_add(timeout);
        let ns = u64::try_from(at.as_nanos()).unwrap_or(u64::MAX);
        // Never store the disarmed sentinel for a real deadline.
        self.deadline_ns
            .store(ns.max(DEADLINE_DISARMED + 1), Ordering::Release);
    }

    /// Arm a cumulative phase budget; individual reads preserve this absolute
    /// endpoint rather than extending it each time they start.
    fn arm_phase(&self, timeout: Duration) {
        let elapsed = self.base.elapsed();
        let at = elapsed.saturating_add(timeout);
        let ns = u64::try_from(at.as_nanos()).unwrap_or(u64::MAX);
        self.phase_deadline_ns
            .store(ns.max(DEADLINE_DISARMED + 1), Ordering::Release);
    }

    fn disarm_phase(&self) {
        self.phase_deadline_ns
            .store(DEADLINE_DISARMED, Ordering::Release);
    }

    fn phase_deadline(&self) -> u64 {
        self.phase_deadline_ns.load(Ordering::Acquire)
    }

    fn restore_phase(&self, prior: u64) {
        self.phase_deadline_ns.store(prior, Ordering::Release);
    }

    /// Disarm the deadline (no read in progress).
    fn disarm(&self) {
        self.deadline_ns.store(DEADLINE_DISARMED, Ordering::Release);
    }

    /// Whether a blocked read should abort *now* because its deadline expired.
    fn expired(&self) -> bool {
        let deadline = self.deadline_ns.load(Ordering::Acquire);
        let now_ns = u64::try_from(self.base.elapsed().as_nanos()).unwrap_or(u64::MAX);
        should_interrupt(now_ns, deadline)
            || should_interrupt(now_ns, self.phase_deadline_ns.load(Ordering::Acquire))
    }

    /// Whether the cancellation input alone asks for an abort.
    fn cancelled(&self) -> bool {
        !self.closing.load(Ordering::Acquire)
            && self
                .cancel
                .as_ref()
                .is_some_and(|c| c.is_cancelled(self.armed.load(Ordering::Acquire)))
    }

    /// The full callback decision: deadline, generation or stop.
    fn should_abort(&self) -> bool {
        self.expired() || self.cancelled()
    }
}

/// An opened libav input for a caller that drives its own read loop. When opened
/// with [`StoppableInput::open`], raising the stop flag aborts a blocked open or
/// read. Closing it is never aborted, so libav can still end the session with
/// its peer (an RTSP `TEARDOWN`).
pub struct StoppableInput {
    input: ffmpeg::format::context::Input,
    open: Arc<AtomicBool>,
}

impl StoppableInput {
    /// Open `url` with `options`; `stop` aborts this open and every later read.
    ///
    /// # Errors
    /// The libav error of the open or the stream probe ([`ffmpeg::Error::Exit`]
    /// when `stop` aborted it).
    pub fn open(
        url: &str,
        options: ffmpeg::Dictionary<'_>,
        stop: &Arc<AtomicBool>,
    ) -> core::result::Result<Self, ffmpeg::Error> {
        let open = Arc::new(AtomicBool::new(true));
        let (callback_stop, callback_open) = (Arc::clone(stop), Arc::clone(&open));
        // libav polls this from its own threads: two atomic loads, no panic.
        // `ffmpeg_next` frees the closure when the context itself is closed.
        let input = ffmpeg::format::input_with_interrupt_and_dictionary(
            url,
            move || callback_stop.load(Ordering::Acquire) && callback_open.load(Ordering::Acquire),
            options,
        )?;
        Ok(Self { input, open })
    }
}

/// An input opened elsewhere, which no stop flag interrupts.
impl From<ffmpeg::format::context::Input> for StoppableInput {
    fn from(input: ffmpeg::format::context::Input) -> Self {
        Self {
            input,
            open: Arc::default(),
        }
    }
}

impl std::ops::Deref for StoppableInput {
    type Target = ffmpeg::format::context::Input;
    fn deref(&self) -> &Self::Target {
        &self.input
    }
}

impl std::ops::DerefMut for StoppableInput {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.input
    }
}

impl Drop for StoppableInput {
    fn drop(&mut self) {
        self.open.store(false, Ordering::Release);
    }
}

/// Pure interrupt-decision: abort iff a deadline is armed and `now_ns` reached it.
///
/// A `deadline_ns` of [`DEADLINE_DISARMED`] means "no deadline" → never interrupt.
/// Split out so the decision is exhaustively unit-testable with no libav and no
/// clock (GP-0). The callback only ever calls this with monotonic values.
#[must_use]
fn should_interrupt(now_ns: u64, deadline_ns: u64) -> bool {
    deadline_ns != DEADLINE_DISARMED && now_ns >= deadline_ns
}

/// Open a local capture device as a raw libav input context (for callers that
/// drive their own decode loop over `ffmpeg_next`'s `Input`, such as the
/// pipeline's ingest). Same semantics as [`Demuxer::open_device`] minus the
/// read deadline: `device_options` carry the device open options and the
/// usual libav `rw_timeout`. The format must be registered in the linked
/// `FFmpeg` (libavdevice).
///
/// # Errors
/// [`FfmpegError::Init`] or [`FfmpegError::OpenInput`] (format unavailable,
/// device missing/busy, permission denied).
pub fn open_device_input(
    input_format: &str,
    device: &str,
    device_options: &[(String, String)],
) -> Result<ffmpeg::format::context::Input> {
    // libav keeps the interrupt callback's opaque pointer for the context's
    // whole life, so it must outlive the returned Input: a single process-wide
    // deadline that is never armed. Device demuxers (AVFMT_NOFILE) ignore both
    // `rw_timeout` and the callback during open, so the open is unbounded in
    // libav: the CALLER must bound it (the pipeline runs it on a helper thread
    // with a deadline) and owns read supervision.
    static NEVER_ARMED: std::sync::OnceLock<ReadDeadline> = std::sync::OnceLock::new();
    ensure_initialized()?;
    ensure_devices_registered();
    let deadline = NEVER_ARMED.get_or_init(ReadDeadline::new);
    open_input_with_format(
        Path::new(device),
        Some(input_format),
        deadline,
        None,
        &[],
        device_options,
    )
}

/// Pure decision of the cancellable callback (design 3.2): abort if the
/// deadline is armed and expired, or if `armed` and `current != mine`, or if
/// `stop` is set.
#[must_use]
fn should_interrupt_cancellable(
    now_ns: u64,
    deadline_ns: u64,
    current: u64,
    mine: u64,
    armed: bool,
    stop: bool,
) -> bool {
    should_interrupt(now_ns, deadline_ns) || (armed && current != mine) || stop
}

/// Options for [`Demuxer::open_with_interrupt`] (GP-0, ADR-0030).
///
/// A live passthrough opens its demuxer with a read/write timeout so a stalled
/// TCP/RTSP/SRT/UDP read aborts within `rw_timeout` (via both the libav
/// `rw_timeout` option **and** the injected `AVIOInterruptCB`) instead of
/// blocking forever, letting recovery tear the wedged demuxer down.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct DemuxOptions {
    /// The read/write timeout. `None` opens with no timeout (like
    /// [`Demuxer::open`]); the interrupt callback is still installed but stays
    /// disarmed, so behaviour matches a bare open.
    rw_timeout: Option<Duration>,
    /// Extra libav open options, `(key, value)`, applied after `rw_timeout`.
    extra: &'static [(&'static str, &'static str)],
    /// Operator HTTP request headers (`user_agent` / `referer` open options).
    headers: HttpHeaders,
    /// Deadline for the open and probe only (falls back to `rw_timeout`).
    open_timeout: Option<Duration>,
}

/// Operator-set HTTP request headers for an HLS input (libav `user_agent` /
/// `referer` open options). Not secrets, but never logged by value. Values
/// holding any control character (header injection) are dropped on
/// construction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpHeaders {
    user_agent: Option<String>,
    referer: Option<String>,
}

impl HttpHeaders {
    /// Build from optional values, dropping empty or control-character values.
    #[must_use]
    pub fn new(user_agent: Option<&str>, referer: Option<&str>) -> Self {
        let clean = |v: Option<&str>| {
            v.filter(|v| !v.is_empty() && !v.chars().any(char::is_control))
                .map(str::to_owned)
        };
        Self {
            user_agent: clean(user_agent),
            referer: clean(referer),
        }
    }

    /// Whether no header is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.user_agent.is_none() && self.referer.is_none()
    }

    /// The `User-Agent` value, if set.
    #[must_use]
    pub fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }

    /// The `Referer` value, if set.
    #[must_use]
    pub fn referer(&self) -> Option<&str> {
        self.referer.as_deref()
    }

    /// The libav open options these headers become, in a fixed order.
    #[must_use]
    pub fn open_options(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(ua) = &self.user_agent {
            out.push(("user_agent", ua.clone()));
        }
        if let Some(r) = &self.referer {
            out.push(("referer", r.clone()));
        }
        out
    }
}

impl DemuxOptions {
    /// A fresh option set with no timeout.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the read/write timeout: a blocked open or read aborts within roughly
    /// this duration.
    #[must_use]
    pub fn with_rw_timeout(mut self, timeout: Duration) -> Self {
        self.rw_timeout = Some(timeout);
        self
    }

    /// Set extra libav open options (e.g. `seg_max_retry`), replacing any set
    /// before.
    #[must_use]
    pub const fn with_options(mut self, extra: &'static [(&'static str, &'static str)]) -> Self {
        self.extra = extra;
        self
    }

    /// Send these HTTP request headers on every request libav makes for this
    /// input (playlist, segments, redirects).
    #[must_use]
    pub fn with_http_headers(mut self, headers: HttpHeaders) -> Self {
        self.headers = headers;
        self
    }

    /// The configured HTTP request headers.
    #[must_use]
    pub const fn http_headers(&self) -> &HttpHeaders {
        &self.headers
    }

    /// Set a separate deadline for the open and stream probe; reads keep using
    /// the `rw_timeout`. Without it the open uses `rw_timeout`.
    #[must_use]
    pub fn with_open_timeout(mut self, timeout: Duration) -> Self {
        self.open_timeout = Some(timeout);
        self
    }

    /// The deadline the open and probe run under, if any.
    #[must_use]
    pub fn open_timeout(&self) -> Option<Duration> {
        self.open_timeout.or(self.rw_timeout)
    }

    /// The configured read/write timeout, if any.
    #[must_use]
    pub fn rw_timeout(&self) -> Option<Duration> {
        self.rw_timeout
    }

    /// The extra libav open options, in insertion order.
    #[must_use]
    pub const fn extra(&self) -> &'static [(&'static str, &'static str)] {
        self.extra
    }
}

/// A cumulative, panic-safe phase deadline. The earliest nested deadline
/// stays in force; dropping restores the exact earlier phase boundary.
pub struct PhaseDeadlineGuard {
    state: Option<Arc<ReadDeadline>>,
    previous: u64,
}

impl Drop for PhaseDeadlineGuard {
    fn drop(&mut self) {
        if let Some(state) = self.state.as_ref() {
            state.restore_phase(self.previous);
        }
    }
}

/// A safe demuxer bound to one opened input container.
///
/// Not `Sync`: the wrapped `AVFormatContext` requires external synchronization
/// for shared access (CLAUDE.md §7). It is `Send`, so it may move to the decode
/// thread that drives it.
pub struct Demuxer {
    /// The libav→resource attribution registration for this demuxer's
    /// `AVFormatContext*` (ADR-0060 §3.2, mechanism B). Declared **before**
    /// `input` so Rust's field-drop order removes the map entry **before** the
    /// `AVFormatContext` memory is freed (no lookup ever observes a freed pointer
    /// mapped to a stale id). `None` when no resource was owned at open time (the
    /// thread held no [`ResourceGuard`]) — honest: no guessed id.
    ///
    /// Held purely for its `Drop` (which removes the map entry); never read after
    /// construction, hence `dead_code`-allowed with this justification.
    #[allow(dead_code)]
    registration: Option<crate::log_bridge::AvContextRegistration>,
    input: ffmpeg::format::context::Input,
    /// The read-deadline state the injected `AVIOInterruptCB` reads. Arc-backed
    /// for stable callback pointer and an owned RAII phase guard; `None` for a
    /// bare [`Demuxer::open`]. The Arc outlives `AVFormatContext`: `input` (and
    /// the callback) is dropped before this field in declaration order.
    deadline: Option<Arc<ReadDeadline>>,
    /// The configured read timeout, replayed to arm the deadline per read.
    rw_timeout: Option<Duration>,
    /// The opened path/URL, for timeout error reporting.
    source: String,
    /// Opened through a libavdevice input format: EAGAIN ("no frame yet") is
    /// retried within the read deadline instead of failing the read.
    device: bool,
}

impl Drop for Demuxer {
    fn drop(&mut self) {
        if let Some(state) = self.deadline.as_ref() {
            state.closing.store(true, Ordering::Release);
        }
    }
}

impl Demuxer {
    /// Open `path` as a media container, probing its streams.
    ///
    /// # Errors
    /// * [`FfmpegError::Init`] — global libav init failed.
    /// * [`FfmpegError::OpenInput`] — the container could not be opened/probed.
    pub fn open(path: &Path) -> Result<Self> {
        ensure_initialized()?;
        let input = ffmpeg::format::input(&path).map_err(|source| FfmpegError::OpenInput {
            path: path.display().to_string(),
            source,
        })?;
        let registration = register_format_context(&input);
        Ok(Self {
            registration,
            input,
            deadline: None,
            rw_timeout: None,
            source: path.display().to_string(),
            device: false,
        })
    }

    /// Open `path` with an injected `AVIOInterruptCB` + `rw_timeout` (GP-0,
    /// ADR-0030 recovery teardown).
    ///
    /// Unlike [`Demuxer::open`], a blocked open or [`Demuxer::read_packet`] on a
    /// stalled live input aborts within `options.rw_timeout` instead of hanging:
    /// the timeout is handed to libav as the `rw_timeout` `AVOption` **and** an
    /// owned [`ReadDeadline`] is wired into the context's `interrupt_callback`,
    /// so a wedged read returns control and the demuxer can be torn down. With no
    /// `rw_timeout` set, this behaves like [`Demuxer::open`] (callback installed
    /// but never armed).
    ///
    /// # Errors
    /// * [`FfmpegError::Init`] — global libav init failed.
    /// * [`FfmpegError::ReadTimeout`] — the open exceeded `rw_timeout` (the input
    ///   never delivered a header; the wedged context was aborted).
    /// * [`FfmpegError::OpenInput`] — the container could not be opened/probed.
    pub fn open_with_interrupt(path: &Path, options: &DemuxOptions) -> Result<Self> {
        ensure_initialized()?;
        let source = path.display().to_string();
        let rw_timeout = options.rw_timeout();

        // The deadline box must outlive the AVFormatContext: libav stores a raw
        // pointer to it in `interrupt_callback`. We keep ownership here and arm
        // it for the duration of the (potentially blocking) open.
        let deadline = Arc::new(ReadDeadline::new());
        if let Some(timeout) = rw_timeout {
            deadline.arm(timeout);
        }

        let input = open_input_with_interrupt(
            path,
            deadline.as_ref(),
            rw_timeout,
            options.extra(),
            &options.headers.open_options(),
        )?;
        deadline.disarm();

        let registration = register_format_context(&input);
        Ok(Self {
            registration,
            input,
            deadline: Some(deadline),
            rw_timeout,
            source,
            device: false,
        })
    }

    /// Open a local capture device through a libavdevice input format
    /// (`avfoundation` on macOS, `dshow` on Windows): `device` is the device
    /// string that format expects (e.g. `"0"` or `"0:none"` for avfoundation,
    /// `"video=Name"` for dshow), and `options` are the device's open options
    /// (`video_size`, `framerate`, `pixel_format`). The open itself is NOT
    /// bounded inside libav (device demuxers ignore `rw_timeout` and the
    /// interrupt callback during open), so callers that must not block run it
    /// under their own deadline; `options.rw_timeout` arms per-read deadlines.
    ///
    /// # Errors
    /// * [`FfmpegError::Init`] — global libav init failed.
    /// * [`FfmpegError::OpenInput`] — the format is not in the linked `FFmpeg`,
    ///   or the device could not be opened (missing, busy, permission denied).
    pub fn open_device(
        input_format: &str,
        device: &str,
        options: &DemuxOptions,
        device_options: &[(String, String)],
    ) -> Result<Self> {
        ensure_initialized()?;
        ensure_devices_registered();
        let path = Path::new(device);
        let source = device.to_owned();
        let rw_timeout = options.rw_timeout();
        let deadline = Arc::new(ReadDeadline::new());
        if let Some(timeout) = rw_timeout {
            deadline.arm(timeout);
        }
        let input = open_input_with_format(
            path,
            Some(input_format),
            deadline.as_ref(),
            rw_timeout,
            options.extra(),
            device_options,
        )?;
        deadline.disarm();
        let registration = register_format_context(&input);
        Ok(Self {
            registration,
            input,
            deadline: Some(deadline),
            rw_timeout,
            source,
            device: true,
        })
    }

    /// Open `path` with an interrupt callback that also honours a
    /// [`CancelToken`] (design C1, media-player runtime load).
    ///
    /// The callback aborts the open, the stream probe and any later read when
    /// the deadline expires, when the token's `current` generation moves away
    /// from the one this open serves (while armed), or when its `stop` flag is
    /// set. The token starts armed; call [`Demuxer::disarm_cancel`] once the
    /// clip is staged so a later generation cannot abort reads of a committed
    /// clip. `options.open_timeout()` bounds the open and probe; each read arms
    /// `options.rw_timeout()`.
    ///
    /// A libav call that never polls the callback (a kernel `open(2)` on a FIFO
    /// with no writer) cannot be cancelled; no exit time is promised.
    ///
    /// # Errors
    /// * [`FfmpegError::Cancelled`] — the token cancelled the open.
    /// * [`FfmpegError::ReadTimeout`] — the open exceeded its deadline.
    /// * [`FfmpegError::OpenInput`] — the container could not be opened/probed.
    pub fn open_cancellable(
        path: &Path,
        options: &DemuxOptions,
        token: CancelToken,
    ) -> Result<Self> {
        ensure_initialized()?;
        let source = path.display().to_string();
        // Checked before any libav call: an already-cancelled request never
        // touches the file.
        if token.is_cancelled(true) {
            return Err(FfmpegError::Cancelled { path: source });
        }
        let state = Arc::new(ReadDeadline::with_cancel(Some(token)));
        if let Some(timeout) = options.open_timeout() {
            state.arm(timeout);
        }
        let opened = open_input_with_interrupt(
            path,
            state.as_ref(),
            options.rw_timeout(),
            options.extra(),
            &options.http_headers().open_options(),
        );
        let expired = state.expired();
        let cancelled = state.cancelled();
        state.disarm();
        let input = match opened {
            Ok(input) => input,
            Err(_) if cancelled => return Err(FfmpegError::Cancelled { path: source }),
            Err(_) if expired => {
                return Err(FfmpegError::ReadTimeout {
                    path: source,
                    timeout_ms: options
                        .open_timeout()
                        .map_or(0, |t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX)),
                })
            }
            Err(other) => return Err(other),
        };
        let registration = register_format_context(&input);
        Ok(Self {
            registration,
            input,
            deadline: Some(state),
            rw_timeout: options.rw_timeout(),
            source,
            device: false,
        })
    }

    /// Stop a generation change from cancelling this demuxer's calls (the
    /// opener calls this just before staging). The deadline and `stop` still
    /// apply. A no-op for a demuxer opened without a token.
    pub fn disarm_cancel(&self) {
        if let Some(state) = self.deadline.as_ref() {
            state.armed.store(false, Ordering::Release);
        }
    }

    /// Whether this demuxer's [`CancelToken`] currently asks for an abort.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.deadline.as_ref().is_some_and(|d| d.cancelled())
    }

    /// Enter a cumulative phase deadline that automatically restores the
    /// previous deadline on normal return or Rust panic. Nested scopes take
    /// the EARLIEST boundary; per-read deadlines cannot erase it.
    #[must_use]
    pub fn phase_deadline(&self, timeout: Duration) -> PhaseDeadlineGuard {
        let Some(state) = self.deadline.as_ref() else {
            return PhaseDeadlineGuard {
                state: None,
                previous: DEADLINE_DISARMED,
            };
        };
        let previous = state.phase_deadline();
        state.arm_phase(timeout);
        if previous != DEADLINE_DISARMED {
            let current = state.phase_deadline();
            state.restore_phase(previous.min(current));
        }
        PhaseDeadlineGuard {
            state: Some(Arc::clone(state)),
            previous,
        }
    }

    /// Arm the cumulative deadline for a multi-call phase (seek/prime) of
    /// `timeout` from now. Per-read deadlines can be shorter, but each read
    /// preserves this absolute endpoint; an N-packet pump cannot extend it.
    pub fn arm_deadline(&self, timeout: Duration) {
        if let Some(state) = self.deadline.as_ref() {
            state.arm_phase(timeout);
        }
    }

    /// Disarm a deadline armed with [`Demuxer::arm_deadline`].
    pub fn disarm_deadline(&self) {
        if let Some(state) = self.deadline.as_ref() {
            state.disarm_phase();
        }
    }

    /// The opened libav input, for read-only stream inspection (frame rates,
    /// frame counts, codec parameters) that [`StreamParams`] does not carry.
    #[must_use]
    pub fn input(&self) -> &ffmpeg::format::context::Input {
        &self.input
    }

    /// The address of this demuxer's `AVFormatContext`, as a `usize`.
    ///
    /// This is the key under which the context is registered in the libav→
    /// resource attribution map (ADR-0060 §3.2) and the address a libav line's
    /// `parent_log_context_offset` walk resolves to. Returned as a `usize` so
    /// callers (tests, telemetry) can match a logged context without holding a
    /// raw pointer or touching libav memory.
    #[must_use]
    pub fn format_ctx_ptr(&self) -> usize {
        format_context_addr(&self.input)
    }

    /// The opened path or URL.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Snapshot every stream's parameters.
    #[must_use]
    pub fn streams(&self) -> Vec<StreamParams> {
        self.input
            .streams()
            .map(|stream| {
                let params = stream.parameters();
                let kind = MediaKind::from(params.medium());
                let codec_name = codec_id_name(params.id());
                let mut p = StreamParams {
                    index: stream.index(),
                    kind,
                    codec_name,
                    time_base: from_ff_rational(stream.time_base()),
                    avg_frame_rate: rate_opt(stream.avg_frame_rate()),
                    width: 0,
                    height: 0,
                    sample_rate: 0,
                    channels: 0,
                    language: stream.metadata().get("language").map(str::to_owned),
                };
                // Decode-side geometry/audio params come from the codec context
                // built from the stream parameters; build a throwaway context to
                // read them without taking ownership of a decoder here.
                if let Ok(ctx) = ffmpeg::codec::context::Context::from_parameters(params) {
                    match kind {
                        MediaKind::Video => {
                            if let Ok(v) = ctx.decoder().video() {
                                p.width = v.width();
                                p.height = v.height();
                            }
                        }
                        MediaKind::Audio => {
                            if let Ok(a) = ctx.decoder().audio() {
                                p.sample_rate = a.rate();
                                p.channels = a.channels();
                            }
                        }
                        // Subtitle streams carry no decode-side geometry/audio to
                        // read here; the caption decoder reads what it needs from
                        // the stream parameters (`stream_parameters`).
                        MediaKind::Subtitle | MediaKind::Other => {}
                    }
                }
                p
            })
            .collect()
    }

    /// Build the **full typed [`StreamInventory`]** of every elementary stream
    /// this container offers (RT-1, ADR-0034 §3).
    ///
    /// Unlike [`Demuxer::best_stream`] — which keeps only the single best stream
    /// of one kind and discards the rest — this surfaces **every** row: each
    /// audio track (with its BCP-47 language + channel layout), each subtitle
    /// track, and each non-AV data stream. The coarse libav [`MediaKind`] is
    /// lifted to the canonical [`StreamKind`]; a `kind = Other` row is refined by
    /// codec name into [`StreamKind::Data`] (SCTE-35 / KLV) or
    /// [`StreamKind::Timecode`] via `from_media_and_codec`, so a data essence is
    /// classified rather than dropped.
    ///
    /// The container `language` tag is parsed leniently onto a [`Bcp47`]:
    /// unparseable or `und` tags become `None` rather than failing the probe.
    /// Each stream gets a soft-tier [`StableStreamId`] from its
    /// `(kind, ordinal-within-kind, codec, language, title)` (the general/libav
    /// key path); TS/HLS hard keys are folded in by later RT slices.
    ///
    /// This is the **discovery half** of RT-1; it does not route anything. The
    /// owning input id is left `None` (the ingest layer that binds a configured
    /// input fills it in).
    #[must_use]
    pub fn inventory(&self) -> StreamInventory {
        // Geometry/audio params are resolved by `streams()` (it builds the
        // throwaway codec context); zip that with a parallel pass over the libav
        // streams for disposition + title, which `StreamParams` does not carry.
        // Both iterate `self.input.streams()` in container order, so they align.
        let params = self.streams();
        // Per-kind ordinal counter (ordinal-within-kind for the soft id key).
        let mut ordinals: HashMap<char, u32> = HashMap::new();

        let streams = self
            .input
            .streams()
            .zip(params)
            .map(|(stream, p)| {
                let kind = StreamKind::from_coarse_and_codec(p.kind.into(), &p.codec_name);
                let disposition = stream.disposition();
                let language = p.language.as_deref().and_then(parse_language);
                // Bind the metadata ref once: `get` borrows it, so reading two
                // keys off a temporary `DictionaryRef` would dangle.
                let metadata = stream.metadata();
                let title = metadata
                    .get("title")
                    .or_else(|| metadata.get("handler_name"))
                    .map(str::to_owned);

                // Ordinal within this kind's routing family (scope char), so two
                // same-codec/same-language tracks get distinct soft ids.
                let scope = kind_scope_char(kind);
                let ordinal = ordinals.entry(scope).or_insert(0);
                let this_ordinal = *ordinal;
                *ordinal = ordinal.saturating_add(1);

                let id = StableStreamId::from_general(
                    kind,
                    this_ordinal,
                    &p.codec_name,
                    language.as_ref(),
                    title.as_deref(),
                );

                let detail = stream_detail(kind, &p, disposition);

                StreamDescriptor::new(id, kind, p.codec_name.clone(), detail)
                    .with_language(language)
                    .with_title(title)
                    .with_default(disposition.contains(Disposition::DEFAULT))
            })
            .collect();

        StreamInventory::from_streams(streams)
    }

    /// Index of the "best" stream of `kind`, per libav's heuristic.
    #[must_use]
    pub fn best_stream(&self, kind: MediaKind) -> Option<usize> {
        let ty = match kind {
            MediaKind::Video => Type::Video,
            MediaKind::Audio => Type::Audio,
            MediaKind::Subtitle => Type::Subtitle,
            MediaKind::Other => return None,
        };
        self.input.streams().best(ty).map(|s| s.index())
    }

    /// The stream indices of every program of this input, in program order.
    ///
    /// A multi-program HLS master (one program per variant) or a multi-program
    /// TS reports one row per program; a single-program input reports one row
    /// (or none when the container declares no programs).
    #[must_use]
    pub fn program_stream_indices(&self) -> Vec<Vec<usize>> {
        program_streams(&self.input)
    }

    /// The first audio stream of the first program that has one, but only when
    /// the input is multi-program (more than one program with streams);
    /// [`None`] for a single-program input, where [`Demuxer::best_stream`]
    /// suffices.
    #[must_use]
    pub fn first_program_audio(&self) -> Option<usize> {
        let programs: Vec<Vec<usize>> = self
            .program_stream_indices()
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        if programs.len() < 2 {
            return None;
        }
        let streams = self.streams();
        programs.iter().find_map(|p| {
            let mut audio: Vec<usize> = p
                .iter()
                .copied()
                .filter(|i| {
                    streams
                        .iter()
                        .any(|s| s.index == *i && s.kind == MediaKind::Audio)
                })
                .collect();
            audio.sort_unstable();
            audio.first().copied()
        })
    }

    /// Clone the codec [`Parameters`] of the stream at `index`, or [`None`] if
    /// there is no such stream.
    ///
    /// This is what [`crate::caption_decode::CaptionDecoder::from_parameters`]
    /// consumes: a self-contained snapshot of the stream's codec parameters
    /// (codec id, extradata, geometry) that borrows nothing from the demuxer, so
    /// the caption decoder can be built on the input thread while the demuxer
    /// keeps reading.
    #[must_use]
    pub fn stream_parameters(&self, index: usize) -> Option<Parameters> {
        // ffmpeg-next's stream Parameters retains the input destructor through
        // an Rc. Deep-copy here: that destructor must not escape Demuxer and run
        // after its boxed interrupt callback state has been freed.
        self.input.stream(index).map(|s| s.parameters().clone())
    }

    /// Derive the `(codec, framing)` pair to pass to
    /// [`ReadPacket::is_idr`] for the stream at `index` (GP-1, ADR-0030).
    ///
    /// The codec comes from the stream's codec id; the framing is read from the
    /// stream's extradata — an avcC/hvcC config record (first byte `0x01`) means
    /// length-prefixed NALs with codec-specific length-size fields (avcC byte 4,
    /// hvcC byte 21),
    /// otherwise the elementary stream is Annex-B (start codes), and AV1 is always
    /// the OBU stream. Returns [`None`] for a non-existent stream or a codec whose
    /// random-access structure this classifier does not model.
    #[must_use]
    pub fn stream_idr_framing(&self, index: usize) -> Option<(CodecKind, NalFraming)> {
        stream_framing(&self.input.stream(index)?.parameters())
    }

    /// Read the next coded packet from any stream, or [`None`] at end-of-stream.
    ///
    /// When opened via [`Demuxer::open_with_interrupt`] with a `rw_timeout`, a
    /// read stalled on a wedged live input aborts within the timeout and returns
    /// [`FfmpegError::ReadTimeout`] (rather than blocking forever) so recovery can
    /// tear the demuxer down (GP-0, ADR-0030).
    ///
    /// # Errors
    /// * [`FfmpegError::ReadTimeout`] — the read exceeded the configured timeout.
    /// * [`FfmpegError::Decode`] — a read error other than clean EOF / timeout.
    pub fn read_packet(&mut self) -> Result<Option<ReadPacket>> {
        // Arm the per-read deadline so the interrupt callback aborts a blocked
        // read; disarm it again whatever the outcome.
        if let (Some(deadline), Some(timeout)) = (self.deadline.as_ref(), self.rw_timeout) {
            deadline.arm(timeout);
        }
        let mut packet = ffmpeg::codec::packet::Packet::empty();
        // Device demuxers (avfoundation, dshow) are non-blocking: EAGAIN means
        // "no frame yet", not failure. Retry it, bounded by the armed read
        // deadline (or a short fixed budget when none is armed), so a wedged
        // device still surfaces as a timeout rather than a busy loop.
        let again_budget = std::time::Instant::now() + Duration::from_secs(2);
        let outcome = loop {
            match packet.read(&mut self.input) {
                Err(ffmpeg::Error::Other { errno })
                    if self.device && errno == ffmpeg::util::error::EAGAIN =>
                {
                    let expired = self.deadline.as_ref().is_some_and(|d| d.expired());
                    let budget_spent =
                        self.rw_timeout.is_none() && std::time::Instant::now() >= again_budget;
                    if expired || budget_spent {
                        break Err(ffmpeg::Error::Other { errno });
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                other => break other,
            }
        };
        let expired = self.deadline.as_ref().is_some_and(|d| d.expired());
        let cancelled = self.deadline.as_ref().is_some_and(|d| d.cancelled());
        if let Some(deadline) = self.deadline.as_ref() {
            deadline.disarm();
        }

        match outcome {
            Ok(()) => {
                let stream_index = packet.stream();
                Ok(Some(ReadPacket {
                    stream_index,
                    packet,
                }))
            }
            Err(ffmpeg::Error::Eof) => Ok(None),
            // A read aborted by the interrupt callback surfaces as a libav error;
            // disambiguate it from a real decode error by the armed deadline.
            Err(other) => {
                if cancelled {
                    Err(FfmpegError::Cancelled {
                        path: self.source.clone(),
                    })
                } else if expired {
                    Err(FfmpegError::ReadTimeout {
                        path: self.source.clone(),
                        timeout_ms: self
                            .rw_timeout
                            .map_or(0, |t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX)),
                    })
                } else {
                    Err(FfmpegError::Decode(other))
                }
            }
        }
    }

    /// Read the next packet belonging to `stream_index`, skipping others, or
    /// [`None`] at end-of-stream.
    ///
    /// # Errors
    /// Returns [`FfmpegError::Decode`] for a read error other than clean EOF.
    pub fn read_packet_for(&mut self, stream_index: usize) -> Result<Option<ReadPacket>> {
        loop {
            match self.read_packet()? {
                Some(pkt) if pkt.stream_index == stream_index => return Ok(Some(pkt)),
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }

    /// Seek the container to `timestamp` (in libav `AV_TIME_BASE` units,
    /// i.e. microseconds), landing on or before the target.
    ///
    /// # Errors
    /// Returns [`FfmpegError::Decode`] if the seek fails.
    pub fn seek(&mut self, timestamp: i64) -> Result<()> {
        // `Input::seek` takes a target plus a min/max bracket; the full range
        // lets libav pick the nearest keyframe around the target.
        self.input.seek(timestamp, ..).map_err(FfmpegError::Decode)
    }
}

/// Mark every subtitle-medium stream in `input` `AVDISCARD_ALL` so libav stops
/// fetching it (HLS: `recheck_discard_flags` drops the rendition on the first
/// read), **except** the optional routed stream named by `keep` (ADR-T011).
///
/// This is **defence-in-depth** against the HLS `WebVTT`-rendition footgun: libav
/// can fold a `TYPE=SUBTITLES` rendition into the one shared `AVFormatContext` it
/// opens for the video, so a corrupt/404/expired `.vtt` either aborts the open or
/// makes `av_read_frame` return that rendition's error for the whole context —
/// blacking out the video tile. The PRIMARY guard is the caller's **variant-pin
/// pre-open** (point the main demuxer at one VIDEO variant media playlist, which
/// carries no SUBTITLES rendition), because on `FFmpeg` **8.x** the open ABORTS while
/// loading the rendition's first `.vtt` segment — *before* this post-open discard
/// could run (8.x removed the `strict` rendition gate that 7.x used to drop it
/// pre-probe). This discard remains as a backstop on the fall-through path (the
/// master could not be fetched/parsed, or a build still folds a subtitle in): the
/// main demuxer needs nothing from a `WebVTT` rendition (the isolated
/// `read_captions` reader is the sole `WebVTT` path), so discarding it loses no
/// stream while keeping the video alive.
///
/// `keep` (a routed in-container DVB-sub stream index — the MPEG-TS DVB-sub
/// route) is preserved. **Audio renditions are never touched**: the guard keys
/// strictly on `medium() == Subtitle`, so an HLS audio rendition (also folded
/// into the shared context) keeps flowing. Returns how many streams were
/// discarded.
///
/// Must be called **before the first `read_packet`**: libav's HLS demuxer fires
/// `recheck_discard_flags` one-shot on the first packet, so a discard set later
/// would not stop the rendition fetch.
#[allow(unsafe_code)]
#[must_use]
pub fn discard_unrouted_subtitles(
    input: &mut ffmpeg::format::context::Input,
    keep: Option<usize>,
) -> usize {
    let mut discarded = 0usize;
    for mut stream in input.streams_mut() {
        if stream.parameters().medium() != Type::Subtitle {
            continue;
        }
        if Some(stream.index()) == keep {
            continue;
        }
        // SAFETY: `stream.as_mut_ptr()` is the live `AVStream` this `StreamMut`
        // wraps (owned by the `AVFormatContext` we hold `&mut`). `discard` is a
        // plain enum field; we write `AVDISCARD_ALL`. ffmpeg-next 8.1's `StreamMut`
        // exposes no `set_discard`, so the one-field write is the supported way
        // (mirrors the `avio_fetch`/`hwframe` raw-field islands in this crate).
        unsafe {
            (*stream.as_mut_ptr()).discard = ffmpeg::ffi::AVDiscard::AVDISCARD_ALL;
        }
        discarded = discarded.saturating_add(1);
    }
    discarded
}

/// The stream indices of every program of `input`, in program order (see
/// [`Demuxer::program_stream_indices`]).
#[allow(unsafe_code)]
#[must_use]
pub fn program_streams(input: &ffmpeg::format::context::Input) -> Vec<Vec<usize>> {
    // SAFETY: `Input::as_ptr` is the live `AVFormatContext` this `Input`
    // owns, valid for the borrow of `input`. `programs` is an array of
    // `nb_programs` valid `AVProgram*` and each `stream_index` an array of
    // `nb_stream_indexes` `u32`; we read them (never write) and null-check
    // every pointer before dereferencing.
    unsafe {
        let ctx = input.as_ptr();
        if ctx.is_null() || (*ctx).programs.is_null() {
            return Vec::new();
        }
        let count = usize::try_from((*ctx).nb_programs).unwrap_or(0);
        (0..count)
            .filter_map(|i| {
                let program = *(*ctx).programs.add(i);
                if program.is_null() || (*program).stream_index.is_null() {
                    return None;
                }
                let n = usize::try_from((*program).nb_stream_indexes).unwrap_or(0);
                Some(
                    (0..n)
                        .map(|j| {
                            usize::try_from(*(*program).stream_index.add(j)).unwrap_or(usize::MAX)
                        })
                        .collect(),
                )
            })
            .collect()
    }
}

/// One subtitle stream of an opened input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    /// The stream index within the container.
    pub index: usize,
    /// The container's own stream id: the PID in an MPEG transport stream.
    pub id: i32,
    /// The codec name, as in [`StreamParams::codec_name`].
    pub codec_name: String,
    /// The language tag, when the container gives one.
    pub language: Option<String>,
    /// The stream time-base.
    pub time_base: Rational,
}

/// The subtitle streams of `input`, in container order.
#[must_use]
pub fn subtitle_tracks(input: &ffmpeg::format::context::Input) -> Vec<SubtitleTrack> {
    input
        .streams()
        .filter(|stream| stream.parameters().medium() == Type::Subtitle)
        .map(|stream| SubtitleTrack {
            index: stream.index(),
            id: stream.id(),
            codec_name: codec_id_name(stream.parameters().id()),
            language: stream.metadata().get("language").map(str::to_owned),
            time_base: from_ff_rational(stream.time_base()),
        })
        .collect()
}

/// The address of an opened input's `AVFormatContext`, as a `usize` map key.
///
/// libav logs against the `AVFormatContext` (and child contexts whose
/// `parent_log_context_offset` reaches it), so its address is the attribution
/// key (ADR-0060 §3.2). Returned as a `usize`: it is only ever compared as a map
/// key, never dereferenced through this value.
#[allow(unsafe_code)]
#[must_use]
fn format_context_addr(input: &ffmpeg::format::context::Input) -> usize {
    // SAFETY: `Input::as_ptr` returns the live `*const AVFormatContext` this
    // `Input` owns; we only read its address (never dereference it here). The
    // pointer is valid for the borrow of `input`.
    let ptr = unsafe { input.as_ptr() };
    // reason(allow): pointer→address cast for a map key only (never cast back /
    // dereferenced); `<*const T>::addr()` is MSRV-1.84 and this crate is 1.82, so
    // `as usize` is the only option until the MSRV moves.
    #[allow(clippy::as_conversions)]
    {
        ptr as usize
    }
}

/// Register an opened input's `AVFormatContext*` in the libav→resource map for
/// the resource the current thread owns, if any (ADR-0060 §3.2, mechanism B).
///
/// The ingest/output thread enters its [`ResourceGuard`](crate::log_bridge::ResourceGuard)
/// **before** opening the demuxer (verified in `multiview-cli`'s `pipeline.rs`:
/// `ingest_resource_scope` / the output `ResourceGuard::enter` precede
/// `Demuxer::open`), so [`current_resource`](crate::log_bridge::current_resource)
/// is set here and the format context is tagged with that resource id. A libav
/// line emitted later on a libav-owned decoder / HLS sub-demuxer thread (where
/// the thread-local is **not** set) is then attributed by walking
/// `parent_log_context_offset` up to this registered format context.
///
/// Returns [`None`] when no resource is owned at open time — honest: no guessed
/// id (mechanism C). The returned guard is held in the [`Demuxer`] and removes
/// the entry on drop, ordered before the `AVFormatContext` is freed.
#[must_use]
fn register_format_context(
    input: &ffmpeg::format::context::Input,
) -> Option<crate::log_bridge::AvContextRegistration> {
    let context = crate::log_bridge::current_resource()?;
    let addr = format_context_addr(input);
    Some(crate::log_bridge::register_av_context(addr, context))
}

/// Human-readable codec id name (e.g. `"h264"`), or `"unknown"`.
fn codec_id_name(id: ffmpeg::codec::Id) -> String {
    // `Id` implements `Debug` as the libav constant name; the canonical short
    // name comes from the codec descriptor when available.
    ffmpeg::codec::decoder::find(id).map_or_else(
        || format!("{id:?}").to_ascii_lowercase(),
        |c| c.name().to_owned(),
    )
}

/// Treat libav's `0/0` / `0/1` "no rate" sentinels as absent.
fn rate_opt(rate: ffmpeg::Rational) -> Option<Rational> {
    if rate.numerator() == 0 {
        None
    } else {
        Some(from_ff_rational(rate))
    }
}

/// Parse a raw container `language` tag onto a [`Bcp47`], **leniently**: an
/// unparseable or `und` (undetermined) tag becomes [`None`] rather than failing
/// the probe (RT-1: discovery must never reject a stream over a bad language
/// metadata value).
fn parse_language(raw: &str) -> Option<Bcp47> {
    Bcp47::parse(raw).ok()
}

/// The routing-family scope character a [`StreamKind`] belongs to, used only to
/// key the per-kind ordinal counter for the soft [`StableStreamId`].
///
/// Mirrors `multiview-core`'s kind scoping (video `v` / audio `a` / subtitle `s`
/// / data `d` / timecode `t`): two same-codec/same-language tracks of one family
/// must get distinct ordinals so their soft ids do not collide.
const fn kind_scope_char(kind: StreamKind) -> char {
    match kind {
        StreamKind::Video => 'v',
        StreamKind::Audio => 'a',
        StreamKind::Subtitle => 's',
        StreamKind::Timecode(_) => 't',
        // `StreamKind::Data(_)` plus the `#[non_exhaustive]` fallthrough: a data
        // stream — and any future kind — defaults to the generic data scope so it
        // still gets a stable per-family ordinal.
        StreamKind::Data(_) | _ => 'd',
    }
}

/// Build the kind-specific [`StreamDetail`] for one elementary stream from its
/// probed [`StreamParams`] + libav disposition.
fn stream_detail(kind: StreamKind, p: &StreamParams, disposition: Disposition) -> StreamDetail {
    match kind {
        StreamKind::Video => StreamDetail::Video {
            width: p.width,
            height: p.height,
            frame_rate: p.avg_frame_rate,
        },
        StreamKind::Audio => StreamDetail::Audio {
            channels: p.channels,
            sample_rate: p.sample_rate,
        },
        StreamKind::Subtitle => StreamDetail::Subtitle {
            forced: disposition.contains(Disposition::FORCED),
        },
        // Data (SCTE-35 / KLV) and timecode are passthrough: no AV detail to
        // probe. `StreamKind` is `#[non_exhaustive]`; an unmodelled future kind
        // is likewise carried as a passthrough rather than dropped.
        StreamKind::Data(_) | StreamKind::Timecode(_) | _ => StreamDetail::Passthrough,
    }
}

// ---------------------------------------------------------------------------
// GP-0 FFI: interrupt callback + rw_timeout open (ADR-0030 recovery teardown).
//
// reason: combining an `AVIOInterruptCB` with a `rw_timeout` option dict on the
// open has no safe `ffmpeg_next` wrapper (`input_with_interrupt` installs no
// options and leaks the closure; `input_with_dictionary` installs no callback),
// so the open path below drives the raw libav FFI directly. The crate is
// `unsafe_code = deny`; every `unsafe` operation carries a `// SAFETY:` note and
// is bounded to libav objects we own. The interrupt callback never allocates and
// never unwinds across the FFI boundary.
#[allow(unsafe_code)]
mod ffi_open {
    use std::ffi::CString;
    use std::ptr;
    use std::time::Duration;

    use ffmpeg::ffi;

    /// Register libavdevice's input devices (avfoundation, dshow, …) once. A
    /// build without libavdevice registers nothing; `open_device` then reports
    /// the format as unavailable.
    pub(super) fn ensure_devices_registered() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // SAFETY: avdevice_register_all only populates libav's static device
            // registry; it is idempotent and has no preconditions.
            unsafe { ffi::avdevice_register_all() };
        });
    }
    use ffmpeg_next as ffmpeg;
    use libc::{c_int, c_void};

    use super::ReadDeadline;
    use crate::error::{FfmpegError, Result};

    /// `extern "C"` interrupt callback libav polls while a call is blocked.
    ///
    /// `opaque` is the `*const ReadDeadline` we installed. The body only reads a
    /// few atomics + a monotonic clock and returns `1` to abort or `0` to
    /// continue — no allocation. It is panic-free and is also wrapped in
    /// [`guarded`], so a Rust panic can never unwind into libav.
    extern "C" fn interrupt_cb(opaque: *mut c_void) -> c_int {
        if opaque.is_null() {
            return 0;
        }
        guarded(|| {
            // SAFETY: `opaque` is the `&ReadDeadline` pointer installed in
            // `open_input_with_interrupt`; the owning `Box<ReadDeadline>` lives in
            // the `Demuxer` for at least as long as the `AVFormatContext` that
            // holds this callback (the context is closed in `Demuxer::drop`
            // before the box is freed, by field declaration order; on a failed
            // open the box outlives the call that freed the context), so the
            // reference is valid here.
            let deadline: &ReadDeadline = unsafe { &*opaque.cast::<ReadDeadline>() };
            deadline.should_abort()
        })
    }

    /// Run the callback decision `decide`, mapping `true` to `1` (abort) and a
    /// caught panic to `1` as well: a panic must never cross the FFI boundary.
    pub(super) fn guarded(decide: impl FnOnce() -> bool + std::panic::UnwindSafe) -> c_int {
        std::panic::catch_unwind(decide).map_or(1, c_int::from)
    }

    /// Open `path` with the interrupt callback wired to `deadline` and, if set,
    /// the `rw_timeout` `AVOption`, returning a wrapped [`Input`](ffmpeg::format::context::Input).
    ///
    /// `deadline` must outlive the returned context (the caller keeps the owning
    /// `Box` alive in the `Demuxer`).
    pub(super) fn open_input_with_interrupt(
        path: &std::path::Path,
        deadline: &ReadDeadline,
        rw_timeout: Option<Duration>,
        extra: &[(&'static str, &'static str)],
        headers: &[(&'static str, String)],
    ) -> Result<ffmpeg::format::context::Input> {
        let owned: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        open_input_with_format(path, None, deadline, rw_timeout, extra, &owned)
    }

    /// [`open_input_with_interrupt`] with an explicit input format (a
    /// libavdevice demuxer such as `avfoundation` / `dshow`, which cannot be
    /// probed from a URL) and owned runtime options.
    pub(super) fn open_input_with_format(
        path: &std::path::Path,
        input_format: Option<&str>,
        deadline: &ReadDeadline,
        rw_timeout: Option<Duration>,
        extra: &[(&'static str, &'static str)],
        owned: &[(String, String)],
    ) -> Result<ffmpeg::format::context::Input> {
        let source = path.display().to_string();
        let curl = CString::new(source.as_str())
            .map_err(|_| open_err(&source, "path has an interior NUL"))?;

        // SAFETY: avformat_alloc_context returns an owned context or null. We
        // install the interrupt callback on it, hand it to avformat_open_input
        // (which adopts it on success and frees + nulls it on failure), and free
        // it ourselves on every early-return path before the open.
        let mut ps_io = unsafe { ffi::avformat_alloc_context() };
        if ps_io.is_null() {
            return Err(open_err(&source, "avformat_alloc_context returned null"));
        }
        // SAFETY: `ps_io` is the freshly-allocated context; `deadline` is a valid
        // reference whose owning `Box` outlives the context. We point the
        // interrupt callback's opaque at it.
        unsafe {
            (*ps_io).interrupt_callback = ffi::AVIOInterruptCB {
                callback: Some(interrupt_cb),
                opaque: ptr::from_ref(deadline).cast::<c_void>().cast_mut(),
            };
        }

        // Build the rw_timeout option dict (microseconds), if requested. On any
        // setup failure we must free the context we still own.
        let mut opts: *mut ffi::AVDictionary = ptr::null_mut();
        if let Some(timeout) = rw_timeout {
            let micros = u64::try_from(timeout.as_micros()).unwrap_or(u64::MAX);
            let set = build_timeout_dict(&mut opts, micros);
            if set.is_err() {
                // SAFETY: frees the partial dict and the allocated-but-unopened
                // context (both owned by us; close_input handles a non-opened ctx).
                unsafe {
                    ffi::av_dict_free(&raw mut opts);
                    ffi::avformat_close_input(&raw mut ps_io);
                }
                return Err(open_err(&source, "av_dict_set(rw_timeout) failed"));
            }
        }

        for (key, value) in extra
            .iter()
            .map(|(k, v)| (*k, *v))
            .chain(owned.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        {
            if set_option(&mut opts, key, value).is_err() {
                // SAFETY: as above, both are still owned here.
                unsafe {
                    ffi::av_dict_free(&raw mut opts);
                    ffi::avformat_close_input(&raw mut ps_io);
                }
                return Err(open_err(&source, "av_dict_set(open option) failed"));
            }
        }

        // An explicit input format (libavdevice) is looked up by name; a name
        // the linked FFmpeg does not register is an open error, not a probe.
        let format_ptr = match input_format {
            None => ptr::null(),
            Some(name) => {
                let Ok(cname) = CString::new(name) else {
                    // SAFETY: both still owned here.
                    unsafe {
                        ffi::av_dict_free(&raw mut opts);
                        ffi::avformat_close_input(&raw mut ps_io);
                    }
                    return Err(open_err(&source, "input format has an interior NUL"));
                };
                // SAFETY: av_find_input_format reads a valid C string and returns
                // a static registry entry or null.
                let found = unsafe { ffi::av_find_input_format(cname.as_ptr()) };
                if found.is_null() {
                    // SAFETY: both still owned here.
                    unsafe {
                        ffi::av_dict_free(&raw mut opts);
                        ffi::avformat_close_input(&raw mut ps_io);
                    }
                    return Err(open_err(
                        &source,
                        "input format is not available in the linked FFmpeg",
                    ));
                }
                found
            }
        };
        // SAFETY: `ps_io` is our allocated context; `curl` is a valid CString for
        // the call; `format_ptr` is null or a static registry entry; `opts` is
        // our live dict (or null). On success libav adopts the context (we wrap
        // it); on failure it frees and nulls it.
        let open = unsafe {
            ffi::avformat_open_input(&raw mut ps_io, curl.as_ptr(), format_ptr, &raw mut opts)
        };
        // SAFETY: av_dict_free is null-safe; frees any entries open_input left.
        unsafe { ffi::av_dict_free(&raw mut opts) };
        if open < 0 {
            // avformat_open_input already freed + nulled the context on error.
            return Err(FfmpegError::OpenInput {
                path: source,
                source: ffmpeg::Error::from(open),
            });
        }

        // SAFETY: `ps_io` is the opened context; find_stream_info probes it.
        let info = unsafe { ffi::avformat_find_stream_info(ps_io, ptr::null_mut()) };
        if info < 0 {
            // SAFETY: close the opened context we still own before returning.
            unsafe { ffi::avformat_close_input(&raw mut ps_io) };
            return Err(FfmpegError::OpenInput {
                path: source,
                source: ffmpeg::Error::from(info),
            });
        }

        // SAFETY: `ps_io` is a valid, opened input context; `Input::wrap` adopts
        // it and frees it via `avformat_close_input` in its destructor.
        Ok(unsafe { ffmpeg::format::context::Input::wrap(ps_io) })
    }

    /// Set the `rw_timeout` (microseconds) `AVOption` into the `opts` dict.
    ///
    /// `opts` must point at a (possibly-null) dictionary slot owned by the caller,
    /// who frees it on every path. Returns `Err(())` if the key/value held an
    /// interior NUL or `av_dict_set` failed.
    fn build_timeout_dict(
        opts: &mut *mut ffi::AVDictionary,
        micros: u64,
    ) -> core::result::Result<(), ()> {
        set_option(opts, "rw_timeout", &micros.to_string())
    }

    /// Set one option in the caller's dict.
    fn set_option(
        opts: &mut *mut ffi::AVDictionary,
        key: &str,
        value: &str,
    ) -> core::result::Result<(), ()> {
        let to_key = CString::new(key).map_err(|_| ())?;
        let to_val = CString::new(value).map_err(|_| ())?;
        // SAFETY: `opts` is the caller's dict slot (null or live); av_dict_set
        // allocates/links the entry. The caller frees the dict on every path.
        let r = unsafe { ffi::av_dict_set(opts, to_key.as_ptr(), to_val.as_ptr(), 0) };
        if r < 0 {
            Err(())
        } else {
            Ok(())
        }
    }

    /// Build a [`FfmpegError::OpenInput`]-shaped error for a setup failure that
    /// prevented the open from starting (interior NUL, allocation failure), as an
    /// EINVAL-wrapped libav error.
    fn open_err(source: &str, _reason: &'static str) -> FfmpegError {
        FfmpegError::OpenInput {
            path: source.to_owned(),
            source: ffmpeg::Error::from(ffi::AVERROR(libc::EINVAL)),
        }
    }
}

use ffi_open::{ensure_devices_registered, open_input_with_format, open_input_with_interrupt};

/// The `(codec, framing)` pair of a demuxed stream's codec parameters (see
/// [`Demuxer::stream_idr_framing`]), for callers that hold the parameters of
/// an `Input` they opened themselves. `None` for a codec the IDR classifier
/// does not model or a malformed avcC/hvcC record.
#[must_use]
pub fn stream_framing(params: &Parameters) -> Option<(CodecKind, NalFraming)> {
    let codec = match params.id() {
        ffmpeg::codec::Id::H264 => CodecKind::H264,
        ffmpeg::codec::Id::HEVC => CodecKind::Hevc,
        ffmpeg::codec::Id::AV1 => CodecKind::Av1,
        _ => return None,
    };
    let framing = match codec {
        // AV1 is carried as the low-overhead OBU stream.
        CodecKind::Av1 => NalFraming::Obu,
        // H.264 / HEVC: avcC/hvcC extradata ⇒ length-prefixed; else Annex-B.
        CodecKind::H264 | CodecKind::Hevc => nal_framing_from_extradata(params)?,
        CodecKind::Other => return None,
    };
    Some((codec, framing))
}

/// The raw video facts of a demuxed stream's codec parameters that the
/// passthrough match rules need (output-routing §12.5): plain libav scalars
/// (ISO/IEC 23091-2 code points for the colour fields, which libav's enums
/// equal) plus a copy of the extradata. Read once per (re)connect, never per
/// packet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoStreamFacts {
    /// `profile` (libav; `-99` unknown).
    pub profile: i32,
    /// `level` (libav; `-99` unknown).
    pub level: i32,
    /// Width in pixels (`0` unknown).
    pub width: u32,
    /// Height in pixels (`0` unknown).
    pub height: u32,
    /// `color_primaries` code point (2 = unspecified).
    pub color_primaries: i32,
    /// `color_trc` code point (2 = unspecified).
    pub color_trc: i32,
    /// `color_space` (matrix coefficients) code point (2 = unspecified).
    pub color_space: i32,
    /// `color_range` (libav: 0 unspecified, 1 MPEG/limited, 2 JPEG/full).
    pub color_range: i32,
    /// `field_order` (libav: 0 unknown, 1 progressive, 2..=5 interlaced).
    pub field_order: i32,
    /// `bits_per_raw_sample` (`0` unknown).
    pub bits_per_raw_sample: i32,
    /// The codec extradata (avcC/hvcC or Annex-B sets; empty when none).
    /// Empty when [`Self::extradata_oversize`] is set: never truncated.
    pub extradata: Vec<u8>,
    /// The stream's extradata exceeded [`MAX_FACTS_EXTRADATA`] and was not
    /// copied. A caller that needs the decoder configuration (passthrough)
    /// must refuse the connection rather than use a partial one.
    pub extradata_oversize: bool,
}

/// Largest codec extradata [`video_stream_facts`] copies (64 KiB). A real
/// avcC/hvcC record is a few hundred bytes (H.264 SPS/PPS, HEVC VPS/SPS/PPS
/// with SEI): 64 KiB leaves two orders of magnitude of headroom while a
/// hostile container (libav accepts ~2 GiB) costs nothing per connection.
pub const MAX_FACTS_EXTRADATA: usize = 64 * 1024;

/// A copy of `extradata` when it is within [`MAX_FACTS_EXTRADATA`]; `None`
/// (nothing copied) when over. The length is checked before the copy.
#[must_use]
pub fn bounded_extradata(extradata: &[u8]) -> Option<Vec<u8>> {
    (extradata.len() <= MAX_FACTS_EXTRADATA).then(|| extradata.to_vec())
}

/// Read [`VideoStreamFacts`] from `params`.
#[must_use]
#[allow(unsafe_code)]
// reason(allow as_conversions): the colour / field-order fields are bindgen
// `#[repr(u32)]` C enums; `as u32` is the only discriminant read (no From).
#[allow(clippy::as_conversions)]
pub fn video_stream_facts(params: &Parameters) -> VideoStreamFacts {
    // SAFETY: `params.as_ptr()` is a valid `AVCodecParameters` for the borrow
    // of `params`. Every field read here is a plain scalar (or the extradata
    // pointer + size, copied into an owned Vec within the borrow). Nothing is
    // written and no pointer escapes.
    unsafe {
        let raw = params.as_ptr();
        let len = usize::try_from((*raw).extradata_size).unwrap_or(0);
        let (extradata, extradata_oversize) = if (*raw).extradata.is_null() || len == 0 {
            (Vec::new(), false)
        } else if len > MAX_FACTS_EXTRADATA {
            // Checked on the length: an oversize record is never copied.
            (Vec::new(), true)
        } else {
            let bytes = std::slice::from_raw_parts((*raw).extradata, len);
            (bounded_extradata(bytes).unwrap_or_default(), false)
        };
        VideoStreamFacts {
            profile: (*raw).profile,
            level: (*raw).level,
            width: u32::try_from((*raw).width).unwrap_or(0),
            height: u32::try_from((*raw).height).unwrap_or(0),
            color_primaries: i32::try_from((*raw).color_primaries as u32).unwrap_or(2),
            color_trc: i32::try_from((*raw).color_trc as u32).unwrap_or(2),
            color_space: i32::try_from((*raw).color_space as u32).unwrap_or(2),
            color_range: i32::try_from((*raw).color_range as u32).unwrap_or(0),
            field_order: i32::try_from((*raw).field_order as u32).unwrap_or(0),
            bits_per_raw_sample: (*raw).bits_per_raw_sample,
            extradata,
            extradata_oversize,
        }
    }
}

/// Read the NAL framing of an H.264 / HEVC stream from its codec extradata.
///
/// avcC and hvcC config records use different length-size offsets. Delegate
/// to the same checked parser as encoder output; unknown/truncated records do
/// not silently inherit the wrong codec framing.
#[allow(unsafe_code)]
fn nal_framing_from_extradata(params: &Parameters) -> Option<NalFraming> {
    // SAFETY: `params.as_ptr()` is a valid `AVCodecParameters` for the lifetime
    // of the borrow. `extradata`/`extradata_size` are plain fields; we read the
    // pointer + length and build a bounded slice (or treat absent/short as
    // Annex-B). We never write through the pointer or outlive `params`.
    let extradata: &[u8] = unsafe {
        let raw = params.as_ptr();
        let ptr = (*raw).extradata;
        let len = usize::try_from((*raw).extradata_size).unwrap_or(0);
        if ptr.is_null() || len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(ptr, len)
        }
    };
    crate::packet::nal_framing_from_config(params.id(), extradata)
}

#[cfg(test)]
mod interrupt_logic_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::time::Duration;

    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;

    use super::{
        ffi_open::guarded, should_interrupt, should_interrupt_cancellable, CancelToken,
        DemuxOptions, Demuxer, ReadDeadline, DEADLINE_DISARMED,
    };
    use crate::error::FfmpegError;

    #[test]
    fn owned_phase_guard_keeps_callback_state_alive_after_demux_owner_drops() {
        let state = Arc::new(ReadDeadline::new());
        let owner = Arc::clone(&state);
        let guard = super::PhaseDeadlineGuard {
            state: Some(Arc::clone(&state)),
            previous: DEADLINE_DISARMED,
        };
        let weak = Arc::downgrade(&state);
        drop(owner);
        drop(state);
        assert!(
            weak.upgrade().is_some(),
            "guard owns callback state independently"
        );
        drop(guard);
        assert!(
            weak.upgrade().is_none(),
            "state released after last callback/guard owner"
        );
    }

    #[test]
    fn nested_owned_phase_guard_restores_deadline_on_unwind() {
        let state = Arc::new(ReadDeadline::new());
        let previous = state.phase_deadline();
        state.arm_phase(std::time::Duration::from_secs(5));
        let outer = state.phase_deadline();
        assert_ne!(outer, previous);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _nested = super::PhaseDeadlineGuard {
                state: Some(Arc::clone(&state)),
                previous: outer,
            };
            state.arm_phase(std::time::Duration::ZERO);
            assert!(state.expired());
            panic!("inject panic inside phase");
        }));
        assert!(caught.is_err());
        assert_eq!(state.phase_deadline(), outer);
        state.disarm_phase();
        assert_eq!(state.phase_deadline(), previous);
    }

    #[test]
    fn cumulative_phase_deadline_survives_each_per_read_arm_and_disarm() {
        let state = ReadDeadline::new();
        state.arm_phase(std::time::Duration::ZERO);
        state.arm(std::time::Duration::from_secs(300));
        state.disarm();
        assert!(
            state.expired(),
            "per-read disarm cannot erase the expired phase"
        );
        state.disarm_phase();
        assert!(!state.expired(), "phase disarm clears only the phase");
    }

    /// Every combination of (deadline expired, `current != mine`, armed, stop):
    /// abort iff expired, or (armed and superseded), or stop.
    #[test]
    fn should_interrupt_cancellable_truth_table() {
        for expired in [false, true] {
            for superseded in [false, true] {
                for armed in [false, true] {
                    for stop in [false, true] {
                        let (now, deadline) = if expired { (10, 5) } else { (1, 5) };
                        let current = if superseded { 8 } else { 7 };
                        let want = expired || (armed && superseded) || stop;
                        assert_eq!(
                            should_interrupt_cancellable(now, deadline, current, 7, armed, stop),
                            want,
                            "expired={expired} superseded={superseded} armed={armed} stop={stop}"
                        );
                    }
                }
            }
        }
        // A disarmed deadline never fires on its own.
        assert!(!should_interrupt_cancellable(
            u64::MAX,
            DEADLINE_DISARMED,
            7,
            7,
            true,
            false
        ));
    }

    fn token(current: &Arc<AtomicU64>, mine: u64, stop: &Arc<AtomicBool>) -> CancelToken {
        CancelToken::new(Arc::clone(current), mine, Arc::clone(stop))
    }

    #[test]
    fn callback_cancels_on_a_newer_generation_while_armed() {
        let current = Arc::new(AtomicU64::new(3));
        let stop = Arc::new(AtomicBool::new(false));
        let state = ReadDeadline::with_cancel(Some(token(&current, 3, &stop)));
        assert!(!state.should_abort(), "own generation: keep going");
        current.store(4, Ordering::Release);
        assert!(state.should_abort(), "a newer generation cancels");
    }

    #[test]
    fn callback_does_not_cancel_after_disarm() {
        let current = Arc::new(AtomicU64::new(3));
        let stop = Arc::new(AtomicBool::new(false));
        let state = ReadDeadline::with_cancel(Some(token(&current, 3, &stop)));
        state.armed.store(false, Ordering::Release);
        current.store(9, Ordering::Release);
        assert!(
            !state.should_abort(),
            "a staged clip's reads are never aborted by a later generation"
        );
        stop.store(true, Ordering::Release);
        assert!(state.should_abort(), "stop still aborts after disarm");
    }

    #[test]
    fn deadline_only_state_ignores_cancellation() {
        let state = ReadDeadline::new();
        assert!(!state.cancelled());
        assert!(!state.should_abort());
    }

    #[test]
    fn catch_unwind_maps_a_panic_to_abort() {
        // Test-only injection: the guarded decision panics. The callback must
        // return 1 (abort) and the panic must not escape.
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let code = guarded(|| panic!("injected callback panic"));
        std::panic::set_hook(prev);
        assert_eq!(code, 1, "a caught panic aborts");
        assert_eq!(guarded(|| false), 0);
        assert_eq!(guarded(|| true), 1);
    }

    #[test]
    fn open_cancellable_refuses_an_already_superseded_request() {
        let current = Arc::new(AtomicU64::new(5));
        let stop = Arc::new(AtomicBool::new(false));
        let err = Demuxer::open_cancellable(
            Path::new("/nonexistent/never-opened.mov"),
            &DemuxOptions::new(),
            token(&current, 4, &stop),
        )
        .err()
        .expect("superseded open must fail");
        assert!(
            matches!(err, FfmpegError::Cancelled { .. }),
            "named cancellation, got {err}"
        );
    }

    #[test]
    fn open_cancellable_reports_a_missing_file_as_open_input() {
        let current = Arc::new(AtomicU64::new(1));
        let stop = Arc::new(AtomicBool::new(false));
        let err = Demuxer::open_cancellable(
            Path::new("/nonexistent/missing.mov"),
            &DemuxOptions::new(),
            token(&current, 1, &stop),
        )
        .err()
        .expect("a missing file fails");
        assert!(matches!(err, FfmpegError::OpenInput { .. }), "got {err}");
    }

    #[test]
    fn open_cancellable_with_stop_set_is_cancelled() {
        let current = Arc::new(AtomicU64::new(1));
        let stop = Arc::new(AtomicBool::new(true));
        let err = Demuxer::open_cancellable(
            Path::new("/nonexistent/x.mov"),
            &DemuxOptions::new(),
            token(&current, 1, &stop),
        )
        .err()
        .expect("stopped open fails");
        assert!(matches!(err, FfmpegError::Cancelled { .. }), "got {err}");
    }

    #[test]
    fn disarmed_deadline_never_interrupts() {
        // The sentinel (no deadline armed) must never abort a read, no matter how
        // large the elapsed time — a healthy read must run to completion.
        assert!(!should_interrupt(0, DEADLINE_DISARMED));
        assert!(!should_interrupt(u64::MAX, DEADLINE_DISARMED));
    }

    #[test]
    fn armed_deadline_interrupts_only_at_or_past_the_deadline() {
        // Before the deadline: keep reading. At/after it: abort.
        assert!(!should_interrupt(99, 100));
        assert!(should_interrupt(100, 100));
        assert!(should_interrupt(101, 100));
    }

    #[test]
    fn arm_then_expire_via_a_zero_timeout_fires_immediately() {
        // Arming a zero (or tiny) timeout means a blocked read aborts at once.
        let d = ReadDeadline::new();
        assert!(!d.expired(), "a fresh deadline is disarmed");
        d.arm(Duration::from_nanos(0));
        // Any nonzero elapsed time is already >= a now+0 deadline.
        assert!(d.expired(), "a zero-timeout deadline expires immediately");
    }

    #[test]
    fn arm_with_a_large_timeout_does_not_expire_immediately() {
        let d = ReadDeadline::new();
        d.arm(Duration::from_secs(3600));
        assert!(
            !d.expired(),
            "a one-hour deadline must not be already expired"
        );
    }

    #[test]
    fn disarm_clears_an_armed_deadline() {
        let d = ReadDeadline::new();
        d.arm(Duration::from_nanos(0));
        assert!(d.expired());
        d.disarm();
        assert!(!d.expired(), "disarm must stop the interrupt firing");
    }

    #[test]
    fn options_round_trip_the_timeout() {
        assert_eq!(DemuxOptions::new().rw_timeout(), None);
        let opts = DemuxOptions::new().with_rw_timeout(Duration::from_millis(250));
        assert_eq!(opts.rw_timeout(), Some(Duration::from_millis(250)));
    }
}

#[cfg(test)]
mod stream_facts_tests {
    #![allow(clippy::unwrap_used)]

    use super::{bounded_extradata, MAX_FACTS_EXTRADATA};

    /// #344 D2a review R1-A-1: an attacker-sized extradata is never copied;
    /// the bound is checked on the length before the copy.
    #[test]
    fn extradata_over_the_bound_is_refused_before_any_copy() {
        let ok = vec![7_u8; MAX_FACTS_EXTRADATA];
        assert_eq!(bounded_extradata(&ok).unwrap().len(), MAX_FACTS_EXTRADATA);
        let big = vec![7_u8; MAX_FACTS_EXTRADATA + 1];
        assert!(bounded_extradata(&big).is_none());
        assert_eq!(bounded_extradata(&[]).unwrap(), Vec::<u8>::new());
    }
}
