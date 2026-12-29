//! `PassthroughLive`: a routing key that passes one source's compressed video
//! through to an output slot (output-routing §12.5, issue #344 D2a).
//!
//! It is a [`LiveEncoder`] so the router and dispatcher treat it exactly like
//! an encoded key (ADR-0108 moves, parameter-set comparison, HLS
//! discontinuity, linger, readback). Per [`VideoEncodeWorker::encode`] call it
//! ignores the canvas and returns **exactly one** video packet for
//! `item.tick`, from the D1 [`PassthroughClock`]:
//!
//! * the source AU, re-stamped `dts = tick` and `pts = tick + reorder +
//!   delay` (the source's own reorder, plus the clock's bounded presentation
//!   delay);
//! * a repeat AU (H.264 drift correction, one [`RepeatAuBuilder`] per
//!   parameter generation, built once);
//! * the **format slate** AU: a closed black GOP baked once at open with the
//!   slot's own encoder (`VideoRenditionEncoder` at the slot format), after
//!   which no encoder session is held. Entering the slate always starts at
//!   its IDR.
//!
//! `GapFill` already calls `encode` for every tick a dropped offer missed, so
//! one AU per tick holds across drops (invariant #1).
//!
//! **Never blocking.** `encode` drains the tap with `try_recv` only (bounded
//! per tick by the clock), takes no lock and never waits; the bake happens on
//! the routing-open thread inside the opener, never on the worker.
//!
//! **Watermark.** DTS is the tick for every packet, so the worker proves
//! [`ReorderBound::DtsIsTick`]: after the call for tick `T` no packet with
//! `DTS < T + 1` can follow, whatever the PTS (B-frame reorder rides PTS).
//!
//! D2b seams: the router's P0 decision opens this through a passthrough
//! opener, reads [`PassthroughStatus`] for the readback / picture bridge, and
//! the audio rail reads [`PassthroughStatus::delay_ticks`].

use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

use ffmpeg_next::codec::packet::{Flags, Packet};
use multiview_compositor::pipeline::Nv12Image;
use multiview_core::time::Rational;
use multiview_ffmpeg::h264_repeat::RepeatAuBuilder;
use multiview_ffmpeg::idr::{self, CodecKind, NalFraming, ParameterSetScan, RapParameterSets};
use multiview_ffmpeg::EncodedPacket;
use multiview_output::passthrough::clock::MAX_DRAIN_PER_TICK;
use multiview_output::passthrough::{
    BridgeReason, ClockState, Emission, MatchMiss, PassthroughClock, RepeatSource, SlateLoop,
    SlotGate, SlotSpec, SourceTraits, StreamMeter, TapAu, TapReader, MAX_AU_BYTES,
};

use crate::output_routing::LiveEncoder;
use crate::pipeline::PipelineError;
use crate::rendition_dispatch::{MoveGate, ParameterSets};
use crate::rendition_workers::{BakedTick, ReorderBound, VideoEncodeWorker};

/// Most packets a slate bake keeps (one closed GOP).
pub const MAX_SLATE_PACKETS: usize = 300;

/// What the key emitted on its last tick ([`PassthroughStatus::state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassthroughState {
    /// No tick emitted yet.
    Idle,
    /// A source AU (path P0).
    Passthrough,
    /// A synthesised repeat AU (still P0).
    Repeat,
    /// The format slate (bridging).
    Slate,
}

impl PassthroughState {
    const fn code(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Passthrough => 1,
            Self::Repeat => 2,
            Self::Slate => 3,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Passthrough,
            2 => Self::Repeat,
            3 => Self::Slate,
            _ => Self::Idle,
        }
    }

    /// Kebab-case name for the readback.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Passthrough => "passthrough",
            Self::Repeat => "repeat",
            Self::Slate => "slate",
        }
    }
}

/// The bridge reason codes on [`PassthroughStatus::reason`] (0 = none).
pub(crate) fn reason_code(reason: BridgeReason) -> u8 {
    match reason {
        BridgeReason::NotArmed => 1,
        BridgeReason::AwaitingIdr => 2,
        BridgeReason::Starting => 3,
        BridgeReason::Stall => 4,
        BridgeReason::Late => 5,
        BridgeReason::JitterOverflow => 6,
        BridgeReason::ParameterChange => 7,
        BridgeReason::ParametersNoLongerMatch => 8,
        BridgeReason::SlateNotReady => 9,
        BridgeReason::Malformed => 10,
        BridgeReason::PresentationDelay => 11,
    }
}

/// The bridge reason for a [`PassthroughStatus::reason`] code.
#[must_use]
pub fn reason_from_code(code: u8) -> Option<BridgeReason> {
    Some(match code {
        1 => BridgeReason::NotArmed,
        2 => BridgeReason::AwaitingIdr,
        3 => BridgeReason::Starting,
        4 => BridgeReason::Stall,
        5 => BridgeReason::Late,
        6 => BridgeReason::JitterOverflow,
        7 => BridgeReason::ParameterChange,
        8 => BridgeReason::ParametersNoLongerMatch,
        9 => BridgeReason::SlateNotReady,
        10 => BridgeReason::Malformed,
        11 => BridgeReason::PresentationDelay,
        _ => return None,
    })
}

/// Lock-free readback of one passthrough key, written by its worker thread
/// once per tick and read by the router / readback / audio (D2b).
#[derive(Debug, Default)]
pub struct PassthroughStatus {
    state: AtomicU8,
    reason: AtomicU8,
    /// Ticks between the emitted AU's arrival (its source time on the run's
    /// clock) and the tick it is emitted on (D2b: exact, from the AU's own
    /// `arrival_ns`; a repeat keeps the previous AU's; 0 on the slate).
    delay_ticks: AtomicU32,
    /// The last tick emitted.
    last_tick: AtomicU64,
    /// Source AUs emitted.
    pub aus: AtomicU64,
    /// Repeat AUs emitted.
    pub repeats: AtomicU64,
    /// Slate ticks emitted.
    pub slate_ticks: AtomicU64,
    /// Runs started (moves into P0 inside the key).
    pub runs: AtomicU64,
    /// Runs ended by a stall.
    pub stalls: AtomicU64,
    /// Runs ended by a parameter change.
    pub param_changes: AtomicU64,
    /// AUs dropped by drift corrections.
    pub drift_drops: AtomicU64,
    /// The match verdict of the key's meter (D2b): 0 = not evaluated (no
    /// matcher), 1 = matches, else a [`MatchMiss`] code ([`miss_code`]).
    verdict: AtomicU8,
    /// Runs may start only at a tick at or after this one (D2b router
    /// control; 0 = always, `u64::MAX` = never). A run start is a move
    /// point, so the router lets one happen only after it asked the
    /// dispatcher for the move (a run that started earlier is never one).
    allow_from: AtomicU64,
    /// Consecutive on-time ticks seen by the clock's stability probe.
    stable: AtomicU32,
    /// The parameter generation of the last run (0 = none yet).
    run_gen: AtomicU64,
    /// The parameter generation of the newest AU drained.
    latest_gen: AtomicU64,
    /// Re-arm requests (D2b): the key drops a run nobody reads so that the
    /// next strict IDR starts a new run (a move point).
    rearm: AtomicU64,
}

/// The wire code of a [`MatchMiss`] on [`PassthroughStatus`] (2..).
#[must_use]
pub const fn miss_code(miss: MatchMiss) -> u8 {
    match miss {
        MatchMiss::NotCfr => 2,
        MatchMiss::CodecDiffers => 3,
        MatchMiss::ProfileAbove => 4,
        MatchMiss::LevelAbove => 5,
        MatchMiss::SizeDiffers => 6,
        MatchMiss::RateDiffers => 7,
        MatchMiss::ScanDiffers => 8,
        MatchMiss::ColourDiffers => 9,
        MatchMiss::DepthOrChroma => 10,
        MatchMiss::GopTooLong => 11,
        MatchMiss::BitrateAbove => 12,
        MatchMiss::BFramesNotAllowed => 13,
        MatchMiss::NoStrictRap => 14,
        MatchMiss::NotEnoughHistory => 15,
    }
}

/// The [`MatchMiss`] of a [`miss_code`].
#[must_use]
pub const fn miss_from_code(code: u8) -> Option<MatchMiss> {
    Some(match code {
        2 => MatchMiss::NotCfr,
        3 => MatchMiss::CodecDiffers,
        4 => MatchMiss::ProfileAbove,
        5 => MatchMiss::LevelAbove,
        6 => MatchMiss::SizeDiffers,
        7 => MatchMiss::RateDiffers,
        8 => MatchMiss::ScanDiffers,
        9 => MatchMiss::ColourDiffers,
        10 => MatchMiss::DepthOrChroma,
        11 => MatchMiss::GopTooLong,
        12 => MatchMiss::BitrateAbove,
        13 => MatchMiss::BFramesNotAllowed,
        14 => MatchMiss::NoStrictRap,
        15 => MatchMiss::NotEnoughHistory,
        _ => return None,
    })
}

impl PassthroughStatus {
    /// What the last tick emitted.
    #[must_use]
    pub fn state(&self) -> PassthroughState {
        PassthroughState::from_u8(self.state.load(Ordering::Acquire))
    }

    /// Why the last tick bridged (`None` while passing through).
    #[must_use]
    pub fn reason(&self) -> Option<BridgeReason> {
        reason_from_code(self.reason.load(Ordering::Acquire))
    }

    /// The emitted AU's source-time delay in ticks (0 on the slate).
    #[must_use]
    pub fn delay_ticks(&self) -> u32 {
        self.delay_ticks.load(Ordering::Acquire)
    }

    /// The last tick emitted.
    #[must_use]
    pub fn last_tick(&self) -> u64 {
        self.last_tick.load(Ordering::Acquire)
    }

    /// The meter's verdict: `None` before the first evaluation (or with no
    /// matcher), `Some(Ok(()))` when the source matches the slot.
    #[must_use]
    pub fn verdict(&self) -> Option<Result<(), MatchMiss>> {
        match self.verdict.load(Ordering::Acquire) {
            0 => None,
            1 => Some(Ok(())),
            code => Some(Err(
                miss_from_code(code).unwrap_or(MatchMiss::NotEnoughHistory)
            )),
        }
    }

    /// Let runs start from tick `tick` on (`u64::MAX`: none).
    pub fn allow_runs_from(&self, tick: u64) {
        self.allow_from.store(tick, Ordering::Release);
    }

    /// Ask the key to end its current run and wait for the next strict IDR
    /// (a fresh run start, i.e. a move point). Only for a key no output
    /// reads: the router never re-arms a subscribed key.
    pub fn request_rearm(&self) {
        self.rearm.fetch_add(1, Ordering::AcqRel);
    }

    /// The tick runs may start from.
    #[must_use]
    pub fn runs_allowed_from(&self) -> u64 {
        self.allow_from.load(Ordering::Acquire)
    }

    /// Consecutive on-time ticks of the source (the clock's probe).
    #[must_use]
    pub fn stable_ticks(&self) -> u32 {
        self.stable.load(Ordering::Acquire)
    }

    /// The parameter generation of the last run (0 = none).
    #[must_use]
    pub fn run_gen(&self) -> u64 {
        self.run_gen.load(Ordering::Acquire)
    }

    /// The parameter generation of the newest AU the key drained.
    #[must_use]
    pub fn latest_gen(&self) -> u64 {
        self.latest_gen.load(Ordering::Acquire)
    }
}

/// The baked format slate: one closed GOP, every packet a forward-predicted
/// picture, the first one an IDR with its parameter sets in band.
#[derive(Debug, Clone)]
pub struct FormatSlate {
    packets: Arc<[Arc<[u8]>]>,
}

impl FormatSlate {
    /// A slate from encoded packets (Annex B). `None` unless the first packet
    /// is a self-contained IDR of `codec`.
    #[must_use]
    pub fn new(packets: Vec<Vec<u8>>, codec: CodecKind) -> Option<Self> {
        let first = packets.first()?;
        if !idr::is_self_contained_idr(first, codec, NalFraming::AnnexB) {
            return None;
        }
        Some(Self {
            packets: packets.into_iter().map(Arc::from).collect(),
        })
    }

    /// The slate's packets (IDR first).
    #[must_use]
    pub fn packets(&self) -> &[Arc<[u8]>] {
        &self.packets
    }
}

// Bound retained Annex B payload separately from metadata. An active loop
// can outlive eviction: it owns an Arc, not a borrow of the cache.
const SLATE_CACHE_BYTES: usize = 8 * 1024 * 1024;
const SLATE_CACHE_KEYS: usize = 32;

struct CachedSlate {
    settings: usize,
    codec: CodecKind,
    slate: FormatSlate,
    bytes: usize,
}

/// One per serial routing opener. Settings index names the immutable encoder
/// config for this run, including rate, dimensions, colour and device. Never
/// cache a tap, matcher, cursor, source AU or source parameter generation.
#[derive(Default)]
pub(crate) struct SlateCache {
    entries: std::collections::VecDeque<CachedSlate>,
    bytes: usize,
}

impl SlateCache {
    /// The stored slate, moved to the back of the cache. `None` when this
    /// settings index and codec were never baked. A hit opens no encoder.
    pub(crate) fn recall(&mut self, settings: usize, codec: CodecKind) -> Option<FormatSlate> {
        let hit = self
            .entries
            .iter()
            .position(|entry| entry.settings == settings && entry.codec == codec);
        let entry = hit.and_then(|i| self.entries.remove(i))?;
        let slate = entry.slate.clone();
        tracing::debug!(
            settings,
            bytes = entry.bytes,
            packets = slate.packets.len(),
            "reused passthrough slate without opening an encoder"
        );
        self.entries.push_back(entry);
        Some(slate)
    }

    /// Store a slate that was just baked. A slate over the byte or packet
    /// cap is returned unstored, so one oversized bake cannot fill the cache.
    pub(crate) fn store(
        &mut self,
        settings: usize,
        codec: CodecKind,
        slate: FormatSlate,
    ) -> FormatSlate {
        let bytes = slate
            .packets
            .iter()
            .fold(0usize, |sum, packet| sum.saturating_add(packet.len()));
        if bytes > SLATE_CACHE_BYTES || slate.packets.len() > MAX_SLATE_PACKETS {
            return slate;
        }
        while self.entries.len() >= SLATE_CACHE_KEYS || self.bytes + bytes > SLATE_CACHE_BYTES {
            let Some(old) = self.entries.pop_front() else {
                return slate;
            };
            self.bytes -= old.bytes;
        }
        self.bytes += bytes;
        tracing::debug!(
            settings,
            bytes,
            retained = self.bytes,
            "cached passthrough slate"
        );
        self.entries.push_back(CachedSlate {
            settings,
            codec,
            bytes,
            slate: slate.clone(),
        });
        slate
    }

    /// Test seam: recall a slate, or bake and store one. Production uses
    /// [`Self::recall`] and [`Self::store`] so a full GPU is known before
    /// the bake text reaches the cache.
    #[cfg(test)]
    pub(crate) fn get_or_bake(
        &mut self,
        settings: usize,
        codec: CodecKind,
        bake: impl FnOnce() -> Result<FormatSlate, String>,
    ) -> Result<FormatSlate, String> {
        if let Some(slate) = self.recall(settings, codec) {
            return Ok(slate);
        }
        Ok(self.store(settings, codec, bake()?))
    }
}

/// Bake a format slate once with the slot's own encoder settings: encode
/// `gop` black pictures at `cfg`'s format and keep the packets up to (not
/// including) the second keyframe. The encoder is dropped before returning:
/// no session is held after the bake. Runs on the routing-open thread.
///
/// # Errors
/// The encoder cannot open or encode, or the result is not one closed GOP
/// led by a self-contained IDR.
pub fn bake_slate(
    cfg: &multiview_output::sink::EncodeConfig,
    black: &Nv12Image,
    codec: CodecKind,
) -> Result<FormatSlate, String> {
    let mut encoder =
        multiview_output::sink::VideoRenditionEncoder::new(cfg).map_err(|e| e.to_string())?;
    if !encoder.no_reorder_proven() {
        return Err("slate encoder may reorder".to_owned());
    }
    let framing = encoder
        .codec_params()
        .nal_framing()
        .ok_or_else(|| "slate encoder framing unknown".to_owned())?;
    let gop = usize::try_from(cfg.gop.max(1))
        .unwrap_or(1)
        .min(MAX_SLATE_PACKETS);
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(gop);
    let push = |packets: Vec<EncodedPacket>, out: &mut Vec<Vec<u8>>| -> bool {
        for p in packets {
            let Some(bytes) = p.payload() else { continue };
            if p.is_keyframe() && !out.is_empty() {
                return true;
            }
            if let Some(annexb) = idr::to_annex_b(bytes, framing, MAX_AU_BYTES) {
                out.push(annexb.to_vec());
            }
            if out.len() >= gop {
                return true;
            }
        }
        false
    };
    let mut done = false;
    for tick in 0..u64::try_from(gop).unwrap_or(1) {
        let frame = crate::pipeline::nv12_to_decoded(black).map_err(|e| e.to_string())?;
        let packets = encoder
            .encode_frame_at(frame, tick)
            .map_err(|e| e.to_string())?;
        if push(packets, &mut out) {
            done = true;
            break;
        }
    }
    if !done {
        let tail = encoder.finish().map_err(|e| e.to_string())?;
        push(tail, &mut out);
    }
    drop(encoder);
    FormatSlate::new(out, codec).ok_or_else(|| "slate is not IDR-led".to_owned())
}

/// Entries in a key's [`RapRing`]. The dispatcher evaluates a move gate only
/// on windows it still stages (at most 16 ticks back), so 32 gated DTS values
/// always cover them; an overwritten entry is only ever a missed move point
/// (the move waits for the next one), never a false RAP.
const RAP_RING: usize = 32;

/// The DTS values of this key's move points (run-start strict IDRs and slate
/// IDRs), written by the worker thread **before** the packet is emitted
/// (Release) and read by the dispatcher's move gate (Acquire). Lock-free;
/// one writer.
#[derive(Debug)]
struct RapRing {
    dts: [AtomicI64; RAP_RING],
    next: AtomicUsize,
}

impl RapRing {
    fn new() -> Self {
        Self {
            dts: std::array::from_fn(|_| AtomicI64::new(i64::MIN)),
            next: AtomicUsize::new(0),
        }
    }
    fn record(&self, dts: i64) {
        let i = self.next.load(Ordering::Relaxed);
        if let Some(slot) = self.dts.get(i % RAP_RING) {
            slot.store(dts, Ordering::Release);
        }
        self.next.store(i.wrapping_add(1), Ordering::Relaxed);
    }
    fn contains(&self, dts: i64) -> bool {
        dts != i64::MIN && self.dts.iter().any(|d| d.load(Ordering::Acquire) == dts)
    }
}

/// What a passthrough key needs to know about its slot and source.
#[derive(Debug, Clone)]
pub struct PassthroughSpec {
    /// The output cadence (the time base is `1/cadence`).
    pub cadence: Rational,
    /// The source codec (H.264; HEVC passes with no repeat AU).
    pub codec: CodecKind,
    /// The stream parameters a decoder-config change hands the muxer (D2b:
    /// from the source's extradata; `None` keeps the muxer's own seed).
    pub stream_params: Option<multiview_ffmpeg::StreamCodecParameters>,
}

/// The slot gate a key uses until D2b's router supplies the match verdict:
/// parameters match when the key is told so ([`PassthroughLive::set_matching`]),
/// and the matched slate is the format slate, ready from open.
#[derive(Debug)]
struct KeyGate {
    /// `params_gen` values that match the slot (`None` = every generation).
    matching: Option<u64>,
    /// This tick's meter verdict (`true` with no matcher).
    verdict_ok: bool,
    /// Whether a run may start this tick ([`PassthroughStatus::allow_runs_from`]).
    allowed: bool,
}

impl Default for KeyGate {
    fn default() -> Self {
        Self {
            matching: None,
            verdict_ok: true,
            allowed: true,
        }
    }
}

impl SlotGate for KeyGate {
    fn matches(&self, gen: u64) -> bool {
        self.allowed && self.verdict_ok && self.matching.is_none_or(|m| m == gen)
    }
    fn matched_slate_ready(&self, _gen: u64) -> bool {
        true
    }
}

/// One [`RepeatAuBuilder`] per parameter generation, built once.
///
/// Primed from the generation's sets as its AUs pass the key
/// ([`Repeats::observe`], called for every AU the clock drains): the clock
/// asks for a repeat after the last emitted AU, which in a GOP longer than
/// one frame is a P picture without sets. A new generation drops the old
/// builder at once (never a repeat built from another generation's sets).
#[derive(Default)]
struct Repeats {
    codec: Option<CodecKind>,
    /// The generation the cached builder (or its absence) belongs to.
    built: Option<(u64, Option<RepeatAuBuilder>)>,
}

impl Repeats {
    /// Prime from `au`'s in-band SPS/PPS (cheap when it carries none).
    fn observe(&mut self, au: &TapAu) {
        if self.codec != Some(CodecKind::H264) {
            return;
        }
        let have = self
            .built
            .as_ref()
            .is_some_and(|(g, b)| *g == au.params_gen && b.is_some());
        if have || !au.strict_idr {
            if self
                .built
                .as_ref()
                .is_some_and(|(g, _)| *g != au.params_gen)
            {
                self.built = Some((au.params_gen, None));
            }
            return;
        }
        let sps = idr::h264_nal_of_type(&au.data, NalFraming::AnnexB, 7);
        let pps = idr::h264_nal_of_type(&au.data, NalFraming::AnnexB, 8);
        let builder = match (sps, pps) {
            (Some(sps), Some(pps)) => RepeatAuBuilder::new(sps, pps),
            _ => None,
        };
        self.built = Some((au.params_gen, builder));
    }
}

impl RepeatSource for Repeats {
    fn repeat_after(&mut self, prev: &TapAu) -> Option<Arc<[u8]>> {
        if self.codec != Some(CodecKind::H264) {
            return None;
        }
        // Only the builder of `prev`'s own generation.
        let (gen, builder) = self.built.as_ref()?;
        if *gen != prev.params_gen {
            return None;
        }
        builder
            .as_ref()?
            .repeat_after(&prev.data, NalFraming::AnnexB)
            .map(Arc::from)
    }
}

/// The reader's non-blocking drain, priming the repeat builder per AU.
struct PrimedDrain<'a> {
    reader: &'a TapReader,
    repeats: &'a mut Repeats,
}

impl Iterator for PrimedDrain<'_> {
    type Item = TapAu;
    fn next(&mut self) -> Option<TapAu> {
        let au = self.reader.try_recv()?;
        self.repeats.observe(&au);
        Some(au)
    }
}

/// A source of monotonic nanoseconds for the clock (the run's time source).
pub type NowNs = Box<dyn Fn() -> u64 + Send>;

/// The current stream traits of the key's source (wait-free; `None` while
/// the source has no connection).
pub type TraitsFn = Box<dyn Fn() -> Option<SourceTraits> + Send>;

/// The D2b match rules on the key's own worker: every drained AU feeds the
/// meter, and the shared predicate (`evaluate_relaxed`) is re-run at most once per
/// [`VERDICT_EVERY`] ticks (bounded work per tick).
struct Matcher {
    slot: SlotSpec,
    traits: TraitsFn,
    meter: StreamMeter,
    last_eval: Option<u64>,
    /// The parameter generation the meter measures (a new one, a reconnect
    /// included, restarts the measurement from scratch).
    meter_gen: Option<u64>,
    /// The generation whose full verdict passed once. For it, and only for
    /// it, `not-cfr` is not a miss: a stall leaves a DTS gap in the 10 s
    /// window, and the clock's own 30 / 300 on-time ticks decide the return
    /// (§12.5). Every other rule (GOP, strict RAPs, bitrate, B-frames,
    /// traits) is checked on every evaluation (review R1-M-1).
    matched_gen: Option<u64>,
}

/// Ticks between two verdict evaluations.
pub const VERDICT_EVERY: u64 = 5;

/// The passthrough routing key. See the [module docs](self).
pub struct PassthroughLive {
    cadence: Rational,
    codec: CodecKind,
    reader: TapReader,
    clock: PassthroughClock,
    gate: KeyGate,
    repeats: Repeats,
    slate: SlateLoop,
    on_slate: bool,
    status: Arc<PassthroughStatus>,
    raps: Arc<RapRing>,
    now_ns: NowNs,
    stream_params: Option<multiview_ffmpeg::StreamCodecParameters>,
    /// The next tick `encode` must see (strictly increasing).
    next: Option<u64>,
    /// The match rules (D2b; `None` = the gate's `matching` only).
    matcher: Option<Matcher>,
    /// Whether a slate IDR is a move point (D2a default `true`; the router's
    /// keys move only at run starts).
    slate_raps: bool,
    /// The last re-arm request served.
    rearm_seen: u64,
    /// The arrival time of the AUs drained recently (bounded: the clock
    /// holds at most `JITTER_MAX` plus one tick's drain), to find the
    /// emitted AU's source time by identity.
    arrivals: std::collections::VecDeque<(Arc<[u8]>, u64)>,
    /// The delay of the last emitted source AU (a repeat keeps it).
    last_delay: u32,
}

/// Arrival entries kept ([`PassthroughLive::arrivals`]).
const ARRIVALS: usize = multiview_output::passthrough::clock::JITTER_MAX + MAX_DRAIN_PER_TICK;

impl std::fmt::Debug for PassthroughLive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PassthroughLive")
            .field("codec", &self.codec)
            .field("state", &self.status.state())
            .finish_non_exhaustive()
    }
}

/// Owned parameter sets of an Annex-B AU (4-byte BE length + NAL), the
/// encoding `StreamCodecParameters::rap_parameter_sets` uses.
fn sets_of(au: &[u8], codec: CodecKind) -> RapParameterSets {
    match idr::scan_parameter_sets(au, codec, NalFraming::AnnexB) {
        ParameterSetScan::Absent => RapParameterSets::Absent,
        ParameterSetScan::Rejected => RapParameterSets::Rejected,
        ParameterSetScan::Found(sets) => {
            let mut out = Vec::new();
            for set in sets {
                let Ok(len) = u32::try_from(set.len()) else {
                    return RapParameterSets::Rejected;
                };
                out.extend_from_slice(&len.to_be_bytes());
                out.extend_from_slice(set);
            }
            RapParameterSets::Sets(out)
        }
    }
}

impl PassthroughLive {
    /// A key reading `reader` with the baked `slate`, armed: the first strict
    /// IDR that passes the gate starts a run.
    #[must_use]
    pub fn new(
        spec: PassthroughSpec,
        reader: TapReader,
        slate: &FormatSlate,
        now_ns: NowNs,
    ) -> Option<Self> {
        let loop_ = SlateLoop::new(Arc::clone(&slate.packets))?;
        let mut clock = PassthroughClock::new(spec.cadence);
        clock.arm();
        Some(Self {
            cadence: spec.cadence,
            codec: spec.codec,
            reader,
            clock,
            gate: KeyGate::default(),
            repeats: Repeats {
                codec: Some(spec.codec),
                built: None,
            },
            slate: loop_,
            on_slate: false,
            status: Arc::new(PassthroughStatus::default()),
            raps: Arc::new(RapRing::new()),
            now_ns,
            stream_params: spec.stream_params,
            next: None,
            matcher: None,
            slate_raps: true,
            rearm_seen: 0,
            arrivals: std::collections::VecDeque::with_capacity(ARRIVALS + 1),
            last_delay: 0,
        })
    }

    /// Evaluate the §12.5 match rules on this key's own meter against `slot`
    /// (D2b): a run starts only while they pass. The verdict is published
    /// on the status ([`PassthroughStatus::verdict`]).
    #[must_use]
    pub fn with_matcher(mut self, slot: SlotSpec, traits: TraitsFn) -> Self {
        self.matcher = Some(Matcher {
            slot,
            traits,
            meter: StreamMeter::new(),
            last_eval: None,
            meter_gen: None,
            matched_gen: None,
        });
        self
    }

    /// Whether the slate's IDR is a move point (default `true`).
    #[must_use]
    pub fn with_slate_move_points(mut self, on: bool) -> Self {
        self.slate_raps = on;
        self
    }

    /// The key's lock-free status.
    #[must_use]
    pub fn status(&self) -> Arc<PassthroughStatus> {
        Arc::clone(&self.status)
    }

    /// Restrict the matching parameter generation (D2b: the router's match
    /// verdict). `None` = every generation matches.
    pub fn set_matching(&mut self, gen: Option<u64>) {
        self.gate.matching = gen;
    }

    /// The clock's path readback.
    #[must_use]
    pub fn clock_state(&self) -> ClockState {
        self.clock.state()
    }

    fn packet(data: &[u8], dts: i64, pts: i64, key: bool) -> EncodedPacket {
        let mut raw = Packet::copy(data);
        raw.set_dts(Some(dts));
        raw.set_pts(Some(pts));
        if key {
            raw.set_flags(Flags::KEY);
        }
        EncodedPacket::from_packet(raw)
    }

    /// One tick: exactly one packet stamped `dts == tick`.
    #[allow(clippy::too_many_lines)]
    // reason: the one per-tick sequence (re-arm, drain, meter, gate, clock,
    // status, emission); each step is a few lines and order-dependent.
    fn tick(&mut self, tick: u64) -> Result<EncodedPacket, PipelineError> {
        let now = (self.now_ns)();
        let rearm = self.status.rearm.load(Ordering::Acquire);
        if rearm != self.rearm_seen {
            self.rearm_seen = rearm;
            self.clock.disarm();
            self.clock.arm();
        }
        // Every drained AU primes the repeat builder of its generation first
        // (bounded: the clock takes at most MAX_DRAIN_PER_TICK per tick).
        let mut primed = PrimedDrain {
            reader: &self.reader,
            repeats: &mut self.repeats,
        };
        let mut drained: [Option<TapAu>; MAX_DRAIN_PER_TICK] = std::array::from_fn(|_| None);
        let mut n = 0_usize;
        for slot in &mut drained {
            let Some(au) = primed.next() else { break };
            *slot = Some(au);
            n += 1;
        }
        for au in drained.iter().take(n).filter_map(Option::as_ref) {
            self.arrivals
                .push_back((Arc::clone(&au.data), au.arrival_ns));
            if self.arrivals.len() > ARRIVALS {
                self.arrivals.pop_front();
            }
        }
        if let Some(last) = drained.get(n.wrapping_sub(1)).and_then(Option::as_ref) {
            self.status
                .latest_gen
                .store(last.params_gen, Ordering::Release);
        }
        if let Some(m) = self.matcher.as_mut() {
            for au in drained.iter().take(n).filter_map(Option::as_ref) {
                if m.meter_gen != Some(au.params_gen) {
                    m.meter_gen = Some(au.params_gen);
                    m.meter = StreamMeter::new();
                    m.matched_gen = None;
                    // Re-evaluate at once: never act on the old verdict.
                    m.last_eval = None;
                }
                m.meter
                    .push(au.dts, au.pts, au.data.len(), au.strict_idr, au.time_base);
            }
            if m.last_eval
                .is_none_or(|t| tick.saturating_sub(t) >= VERDICT_EVERY)
            {
                m.last_eval = Some(tick);
                let relaxed = m.matched_gen.is_some() && m.matched_gen == m.meter_gen;
                // Only the CFR rule is relaxed (a stall's gap); every other
                // rule runs (review R2-M-1a).
                let verdict = (m.traits)().map_or(Err(MatchMiss::NotEnoughHistory), |traits| {
                    multiview_output::passthrough::evaluate_relaxed(
                        &traits, &m.meter, &m.slot, relaxed,
                    )
                });
                if verdict.is_ok() && m.matched_gen.is_none() {
                    m.matched_gen = m.meter_gen;
                }
                // Review R2-M-1b: a source that stops matching while a run
                // is on air ends the run onto the slate on this tick (the
                // gate keeps it off runs until it matches again).
                if verdict.is_err() && self.clock.state() == ClockState::Passthrough {
                    self.clock.disarm();
                    self.clock.arm();
                }
                self.gate.verdict_ok = verdict.is_ok();
                let code = verdict.map_or_else(miss_code, |()| 1);
                self.status.verdict.store(code, Ordering::Release);
            }
        }
        self.gate.allowed = tick >= self.status.allow_from.load(Ordering::Acquire);
        let emission = self.clock.on_tick(
            tick,
            now,
            drained.iter_mut().take(n).filter_map(Option::take),
            &self.gate,
            &mut self.repeats,
        );
        let c = self.clock.counters();
        let s = &self.status;
        s.runs.store(c.runs, Ordering::Relaxed);
        s.stalls.store(c.stalls, Ordering::Relaxed);
        s.param_changes.store(c.param_changes, Ordering::Relaxed);
        s.drift_drops.store(c.drift_drops, Ordering::Relaxed);
        s.stable.store(self.clock.stable_ticks(), Ordering::Release);
        s.last_tick.store(tick, Ordering::Release);
        let period_ns = period_ns(self.cadence);
        let (packet, state, reason, delay) = match emission {
            Emission::Au {
                data,
                dts,
                pts,
                keyframe,
                run_start,
                params_gen,
            } => {
                self.on_slate = false;
                if run_start
                    && keyframe
                    && idr::is_self_contained_idr(&data, self.codec, NalFraming::AnnexB)
                {
                    self.raps.record(dts);
                }
                if run_start {
                    s.run_gen.store(params_gen, Ordering::Release);
                }
                s.aus.fetch_add(1, Ordering::Relaxed);
                // Exact source-time delay: ticks since this AU arrived.
                if let Some(&(_, arrived)) =
                    self.arrivals.iter().find(|(d, _)| Arc::ptr_eq(d, &data))
                {
                    self.last_delay = delay_ticks(now, arrived, period_ns);
                }
                (
                    Self::packet(&data, dts, pts, keyframe),
                    PassthroughState::Passthrough,
                    0,
                    self.last_delay,
                )
            }
            Emission::Repeat { data, dts, pts } => {
                self.on_slate = false;
                s.repeats.fetch_add(1, Ordering::Relaxed);
                (
                    Self::packet(&data, dts, pts, false),
                    PassthroughState::Repeat,
                    0,
                    self.last_delay,
                )
            }
            Emission::Bridge { dts, pts, reason } => {
                if !self.on_slate {
                    // Entering the slate always starts at its IDR.
                    self.slate.enter();
                    self.on_slate = true;
                }
                let au = self
                    .slate
                    .next_at(dts, pts)
                    .ok_or_else(|| PipelineError::Output {
                        kind: "passthrough",
                        reason: "slate stamp".to_owned(),
                    })?;
                s.slate_ticks.fetch_add(1, Ordering::Relaxed);
                if au.keyframe && self.slate_raps {
                    self.raps.record(au.dts);
                }
                // While the verdict fails, that is why it bridges.
                let reason = if self.gate.verdict_ok {
                    reason
                } else {
                    BridgeReason::ParametersNoLongerMatch
                };
                (
                    Self::packet(&au.data, au.dts, au.pts, au.keyframe),
                    PassthroughState::Slate,
                    reason_code(reason),
                    0,
                )
            }
        };
        s.state.store(state.code(), Ordering::Release);
        s.reason.store(reason, Ordering::Release);
        s.delay_ticks.store(delay, Ordering::Release);
        Ok(packet)
    }
}

/// One output tick in nanoseconds (integer, rounded down; 0 for a degenerate
/// cadence).
fn period_ns(cadence: Rational) -> u64 {
    let (num, den) = (i128::from(cadence.num), i128::from(cadence.den));
    if num <= 0 || den <= 0 {
        return 0;
    }
    u64::try_from(1_000_000_000 * den / num).unwrap_or(0)
}

/// Whole ticks from `arrived` to `now` (rounded to the nearest tick, 0 when
/// it arrived in the future or the period is unknown).
fn delay_ticks(now: u64, arrived: u64, period_ns: u64) -> u32 {
    if period_ns == 0 {
        return 0;
    }
    let age = now.saturating_sub(arrived);
    u32::try_from(age.saturating_add(period_ns / 2) / period_ns).unwrap_or(u32::MAX)
}

impl VideoEncodeWorker for PassthroughLive {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        if self.next.is_some_and(|next| item.tick < next) {
            return Err(PipelineError::Output {
                kind: "passthrough",
                reason: format!("tick {} after {:?}", item.tick, self.next),
            });
        }
        self.next = Some(item.tick.saturating_add(1));
        Ok(vec![self.tick(item.tick)?])
    }

    fn reorder_bound(&self) -> ReorderBound {
        ReorderBound::DtsIsTick
    }

    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        Ok(Vec::new())
    }
}

impl LiveEncoder for PassthroughLive {
    fn start_at(&mut self, t0: u64) {
        self.next = Some(t0);
    }

    fn time_base(&self) -> Rational {
        Rational::new(self.cadence.den, self.cadence.num)
    }

    /// A RAP iff a run-start strict IDR or the slate's IDR (recorded by the
    /// worker in the key's [`RapRing`] before the packet left it). A mid-run
    /// source IDR keeps its keyframe flag (HLS segments start there) but is
    /// not a move point.
    fn move_gate(&self) -> MoveGate {
        let raps = Arc::clone(&self.raps);
        Box::new(move |packet: &EncodedPacket| {
            packet.is_keyframe() && packet.dts().is_some_and(|dts| raps.contains(dts))
        })
    }

    fn parameter_sets(&self) -> Option<ParameterSets> {
        let codec = self.codec;
        Some(Box::new(move |packet: &EncodedPacket| {
            if !packet.is_keyframe() {
                return RapParameterSets::Absent;
            }
            packet
                .payload()
                .map_or(RapParameterSets::Absent, |bytes| sets_of(bytes, codec))
        }))
    }

    fn stream_params(&self) -> Option<multiview_ffmpeg::StreamCodecParameters> {
        self.stream_params.clone()
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]
    use super::*;
    use std::sync::Mutex;

    use multiview_output::passthrough::CompressedTap;

    use crate::rendition_workers::{next_tick_lower_bound_ns, DispatchEvent, RenditionWorker};

    const CADENCE: Rational = Rational::new(25, 1);
    const TICK_NS: u64 = 40_000_000;
    const FRAME: i64 = 3_600; // 90 kHz per 25 fps frame
    /// The source's constant reorder (PTS - DTS), in frames.
    const REORDER: i64 = 2;
    const SPS_A: &[u8] = &[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0xb2, 0x00, 0xa0, 0x0b, 0x76, 0x02, 0x20, 0x00, 0x00, 0x03,
        0x00, 0x20, 0x00, 0x00, 0x07, 0x81, 0xe3, 0x06, 0x49,
    ];
    const SPS_B: &[u8] = &[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0xe4, 0x01, 0x40, 0x16, 0xec, 0x04, 0x40, 0x00, 0x00, 0x03,
        0x00, 0x40, 0x00, 0x00, 0x0f, 0x03, 0xc6, 0x0c, 0x44, 0x80,
    ];
    const SPS_SLATE: &[u8] = &[
        0x67, 0x42, 0xc0, 0x0d, 0xda, 0x05, 0x07, 0xec, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40,
        0x00, 0x00, 0x0f, 0x03, 0xc5, 0x0a, 0xa8,
    ];
    const PPS: &[u8] = &[0x68, 0xeb, 0xc3, 0xcb, 0x22, 0xc0];

    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|n| [0_u8, 0, 0, 1].into_iter().chain(n.iter().copied()))
            .collect()
    }
    fn idr_au(sps: &[u8], tag: u8) -> Vec<u8> {
        annexb(&[sps, PPS, &[0x65, 0x88, tag]])
    }
    fn p_au(tag: u8) -> Vec<u8> {
        annexb(&[&[0x41, 0x9a, tag]])
    }
    fn slate() -> FormatSlate {
        let mut packets = vec![idr_au(SPS_SLATE, 0xEE)];
        packets.extend((0..9).map(|_| p_au(0xEE)));
        FormatSlate::new(packets, CodecKind::H264).unwrap()
    }

    #[test]
    fn repeated_passthrough_opens_share_one_bake_but_not_other_settings() {
        let mut cache = SlateCache::default();
        let mut bakes = 0;
        let mut bake = || {
            bakes += 1;
            Ok(slate())
        };
        let first = cache.get_or_bake(3, CodecKind::H264, &mut bake).unwrap();
        for _ in 0..7 {
            let other = cache.get_or_bake(3, CodecKind::H264, &mut bake).unwrap();
            assert!(Arc::ptr_eq(&first.packets, &other.packets));
        }
        assert!(cache
            .get_or_bake(3, CodecKind::Hevc, || Err("different codec".into()))
            .is_err());
        assert!(cache
            .get_or_bake(4, CodecKind::H264, || Err("no capacity".into()))
            .is_err());
        let next = cache.get_or_bake(4, CodecKind::H264, &mut bake).unwrap();
        assert!(!Arc::ptr_eq(&first.packets, &next.packets));
        assert_eq!(bakes, 2);
    }

    #[test]
    fn slate_cache_evicts_cold_keys_and_bounds_retained_bytes() {
        let mut cache = SlateCache::default();
        let mut get = |key| {
            cache
                .get_or_bake(key, CodecKind::H264, || Ok(slate()))
                .unwrap()
        };
        let hot = get(0);
        let cold = get(1);
        for key in 2..SLATE_CACHE_KEYS {
            get(key);
        }
        get(0);
        get(SLATE_CACHE_KEYS);
        assert!(Arc::ptr_eq(&hot.packets, &get(0).packets));
        assert!(!Arc::ptr_eq(&cold.packets, &get(1).packets));
        assert_eq!(cache.entries.len(), SLATE_CACHE_KEYS);
        // Simulate large packets without a real encoder. The cache counts
        // logical payload even when a synthetic fixture repeats the same Arc.
        let packet: Arc<[u8]> = vec![0; SLATE_CACHE_BYTES / 128].into();
        let large = |n| FormatSlate {
            packets: vec![Arc::clone(&packet); n].into(),
        };
        cache
            .get_or_bake(100, CodecKind::H264, || Ok(large(128)))
            .unwrap();
        assert_eq!(cache.bytes, SLATE_CACHE_BYTES);
        assert_eq!(cache.entries.len(), 1);
        cache
            .get_or_bake(101, CodecKind::H264, || Ok(large(129)))
            .unwrap();
        assert!(cache
            .get_or_bake(101, CodecKind::H264, || Err("uncached".into()))
            .is_err());
        assert_eq!(cache.entries.front().unwrap().settings, 100);
        assert_eq!(cold.packets.len(), 10);
    }

    /// The scripted source: frame `k` arrives on tick `k`, IDR every 30
    /// frames, nothing in `stall`, parameter set B from frame `change`.
    struct Script {
        stall: std::ops::Range<u64>,
        change: u64,
    }

    impl Script {
        fn au(&self, k: u64) -> Option<TapAu> {
            if self.stall.contains(&k) {
                return None;
            }
            let (sps, gen) = if k >= self.change {
                (SPS_B, 2)
            } else {
                (SPS_A, 1)
            };
            let key = k % 30 == 0;
            let tag = u8::try_from(k % 200).unwrap();
            let data = if key { idr_au(sps, tag) } else { p_au(tag) };
            let dts = i64::try_from(k).unwrap() * FRAME;
            Some(TapAu {
                data: Arc::from(data),
                dts,
                pts: dts + REORDER * FRAME,
                time_base: Rational::new(1, 90_000),
                strict_idr: key,
                reference: true,
                params_gen: gen,
                arrival_ns: k * TICK_NS,
            })
        }
    }

    /// One tick's record: the packet stamps, what the key emitted, whether the
    /// move gate passed, and the bytes.
    #[derive(Debug, Clone)]
    struct Rec {
        tick: u64,
        dts: i64,
        pts: i64,
        key: bool,
        gate: bool,
        state: PassthroughState,
        data: Vec<u8>,
        sets: RapParameterSets,
        count: usize,
    }

    /// Feeds the script into the tap, then encodes, recording each tick:
    /// deterministic inside the worker thread.
    struct Feeding {
        tap: CompressedTap,
        script: Script,
        now: Arc<AtomicU64>,
        live: PassthroughLive,
        gate: MoveGate,
        sets: ParameterSets,
        log: Arc<Mutex<Vec<Rec>>>,
    }

    impl VideoEncodeWorker for Feeding {
        fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
            let tick = item.tick;
            self.now.store(tick * TICK_NS, Ordering::Release);
            if let Some(au) = self.script.au(tick) {
                self.tap.offer(au);
            }
            let out = self.live.encode(item)?;
            let p = &out[0];
            self.log.lock().unwrap().push(Rec {
                tick,
                dts: p.dts().unwrap(),
                pts: p.pts().unwrap(),
                key: p.is_keyframe(),
                gate: (self.gate)(p),
                state: self.live.status.state(),
                data: p.payload().unwrap().to_vec(),
                sets: (self.sets)(p),
                count: out.len(),
            });
            Ok(out)
        }
        fn reorder_bound(&self) -> ReorderBound {
            self.live.reorder_bound()
        }
        fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
            self.live.finish()
        }
    }

    /// A run's per-tick records, worker watermarks and the key's status.
    type Outcome = (Vec<Rec>, Vec<(u64, Option<i128>)>, Arc<PassthroughStatus>);

    fn run(ticks: u64, script: Script) -> Outcome {
        let tap = CompressedTap::new();
        let reader = tap.subscribe().unwrap();
        let now = Arc::new(AtomicU64::new(0));
        let clock_now = Arc::clone(&now);
        let slate = slate();
        let live = PassthroughLive::new(
            PassthroughSpec {
                cadence: CADENCE,
                codec: CodecKind::H264,
                stream_params: None,
            },
            reader,
            &slate,
            Box::new(move || clock_now.load(Ordering::Acquire)),
        )
        .unwrap();
        let status = live.status();
        let gate = live.move_gate();
        let sets = live.parameter_sets().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let worker = RenditionWorker::spawn(
            0,
            CADENCE,
            live.time_base(),
            Box::new(Feeding {
                tap,
                script,
                now,
                live,
                gate,
                sets,
                log: Arc::clone(&log),
            }),
            move |e| {
                if let DispatchEvent::Video {
                    tick, watermark, ..
                } = e
                {
                    sink.lock()
                        .unwrap()
                        .push((tick, watermark.map(|w| w.complete_before_ns)));
                }
                Ok(())
            },
        )
        .unwrap();
        let canvas = Arc::new(
            Nv12Image::solid(
                2,
                2,
                16,
                128,
                128,
                multiview_core::color::ColorInfo::default(),
            )
            .unwrap(),
        );
        for tick in 0..ticks {
            // The worker queue is 4 deep: wait for room instead of dropping
            // (GapFill's fill path is not under test here).
            loop {
                match worker.offer(BakedTick {
                    tick,
                    canvas: Arc::clone(&canvas),
                }) {
                    Ok(()) => break,
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(1)),
                }
            }
        }
        worker.join().unwrap();
        let log = log.lock().unwrap().clone();
        let events = events.lock().unwrap().clone();
        (log, events, status)
    }

    fn scenario() -> Outcome {
        run(
            700,
            Script {
                stall: 100..110,
                change: 210,
            },
        )
    }

    /// One AU per tick across start, run, stall, return and a parameter
    /// change: DTS = tick for every packet; PTS - DTS = the source reorder
    /// plus the clock's bounded extra on source AUs, bounded on the slate.
    #[test]
    fn one_correctly_stamped_packet_per_tick_across_run_stall_return_and_param_change() {
        let (log, _, status) = scenario();
        assert_eq!(log.len(), 700);
        for (i, r) in log.iter().enumerate() {
            assert_eq!(r.count, 1, "tick {}: exactly one packet", r.tick);
            assert_eq!(r.tick, u64::try_from(i).unwrap());
            assert_eq!(r.dts, i64::try_from(r.tick).unwrap(), "DTS = tick");
            let d = r.pts - r.dts;
            match r.state {
                PassthroughState::Passthrough => assert!(
                    (REORDER..=REORDER + 8).contains(&d),
                    "tick {}: reorder {d}",
                    r.tick
                ),
                PassthroughState::Slate | PassthroughState::Repeat => {
                    assert!((0..=8).contains(&d), "tick {}: delay {d}", r.tick);
                }
                PassthroughState::Idle => panic!("idle after a tick"),
            }
        }
        // Passthrough bytes equal the source AU's bytes.
        let first_au = log
            .iter()
            .find(|r| r.state == PassthroughState::Passthrough)
            .unwrap();
        assert_eq!(first_au.data, idr_au(SPS_A, 0));
        // Started on the slate, passed through, stalled, returned, changed
        // parameters, returned: three runs.
        assert!(status.runs.load(Ordering::Relaxed) >= 3);
        assert_eq!(status.stalls.load(Ordering::Relaxed), 1);
        assert_eq!(status.param_changes.load(Ordering::Relaxed), 1);
        let pass = |a: u64, b: u64| {
            log[usize::try_from(a).unwrap()..usize::try_from(b).unwrap()]
                .iter()
                .all(|r| r.state == PassthroughState::Passthrough)
        };
        assert!(pass(10, 100), "run before the stall");
        assert!(
            log[104].state == PassthroughState::Slate,
            "stall bridges on its tick"
        );
        assert!(
            log[690].state == PassthroughState::Passthrough,
            "returned after the change"
        );
        // Return after the stall waits >= 30 on-time ticks.
        let back = log
            .iter()
            .skip(104)
            .find(|r| r.state == PassthroughState::Passthrough)
            .unwrap();
        assert!(back.tick >= 110 + 30, "returned at {}", back.tick);
        // Return after the parameter change waits >= 300 ticks.
        let bridged = log
            .iter()
            .skip(200)
            .find(|r| r.state == PassthroughState::Slate)
            .unwrap();
        let back = log
            .iter()
            .skip(usize::try_from(bridged.tick).unwrap())
            .find(|r| r.state == PassthroughState::Passthrough)
            .unwrap();
        assert!(back.tick >= bridged.tick + 300, "returned at {}", back.tick);
        assert_eq!(back.data[..4 + SPS_B.len()][4..], *SPS_B, "new sets");
    }

    /// The move gate passes only a run-start strict IDR or the slate's IDR;
    /// the slate is always entered at its IDR.
    #[test]
    fn the_move_gate_passes_only_run_start_idrs_and_slate_idrs() {
        let (log, _, _) = scenario();
        let slate_idr = idr_au(SPS_SLATE, 0xEE);
        let mut prev = PassthroughState::Idle;
        let mut mid_run_idrs = 0;
        for r in &log {
            let run_start = r.state == PassthroughState::Passthrough && prev != r.state && r.key;
            let is_slate_idr = r.state == PassthroughState::Slate && r.data == slate_idr;
            assert_eq!(r.gate, run_start || is_slate_idr, "tick {}: {r:?}", r.tick);
            if r.state == PassthroughState::Passthrough && prev == r.state && r.key {
                mid_run_idrs += 1;
            }
            if r.state == PassthroughState::Slate && prev != PassthroughState::Slate {
                assert_eq!(
                    r.data, slate_idr,
                    "tick {}: slate entered at its IDR",
                    r.tick
                );
                assert!(r.key);
            }
            if r.state == PassthroughState::Passthrough && prev != r.state {
                assert!(r.key, "tick {}: a run starts at a strict IDR", r.tick);
            }
            prev = r.state;
        }
        assert!(
            mid_run_idrs > 5,
            "mid-run IDRs keep the key flag, gate false"
        );
    }

    /// Parameter sets: the slate's and each source generation's differ, so a
    /// move or an internal switch with different sets is flagged.
    #[test]
    fn parameter_sets_name_the_slate_and_each_source_generation() {
        let (log, _, _) = scenario();
        let sets_where = |f: &dyn Fn(&Rec) -> bool| -> Vec<RapParameterSets> {
            let mut v: Vec<RapParameterSets> = Vec::new();
            for r in log.iter().filter(|r| r.key && f(r)) {
                if !v.contains(&r.sets) {
                    v.push(r.sets.clone());
                }
            }
            v
        };
        let slate = sets_where(&|r| r.state == PassthroughState::Slate);
        let source = sets_where(&|r| r.state == PassthroughState::Passthrough);
        assert_eq!(slate.len(), 1);
        assert_eq!(source.len(), 2, "generations A and B");
        assert!(!source.contains(&slate[0]));
        for r in log.iter().filter(|r| !r.key) {
            assert_eq!(r.sets, RapParameterSets::Absent);
        }
    }

    /// The watermark is exact and never above any later packet's DTS.
    #[test]
    fn the_watermark_is_never_above_a_later_packets_dts() {
        let (log, events, _) = scenario();
        assert_eq!(events.len(), log.len());
        for (i, (tick, mark)) in events.iter().enumerate() {
            let mark = mark.expect("a DtsIsTick key always proves its window");
            let exact = next_tick_lower_bound_ns(*tick, CADENCE)
                .unwrap()
                .complete_before_ns;
            assert_eq!(mark, exact);
            if let Some(next) = log.get(i + 1) {
                let next_ns = i128::from(next.dts) * 1_000_000_000 / 25;
                assert!(mark <= next_ns, "tick {tick}");
            }
        }
    }

    /// A tap that never sends: the key emits the slate on every tick (never
    /// a hole) and never blocks.
    #[test]
    fn a_silent_tap_yields_the_slate_every_tick() {
        let (log, _, status) = run(
            60,
            Script {
                stall: 0..u64::MAX,
                change: u64::MAX,
            },
        );
        assert_eq!(log.len(), 60);
        assert!(log
            .iter()
            .all(|r| r.state == PassthroughState::Slate && r.count == 1));
        assert_eq!(log[0].data, idr_au(SPS_SLATE, 0xEE));
        assert_eq!(status.slate_ticks.load(Ordering::Relaxed), 60);
        assert_eq!(status.reason(), Some(BridgeReason::AwaitingIdr));
    }

    /// The slate bake uses the slot's own encoder once and keeps one closed
    /// GOP led by a self-contained IDR. The default LGPL `FFmpeg` (CI's linked
    /// image) has no libx264: there the bake must fail cleanly with an error
    /// (no slate means no passthrough key opens), never panic.
    #[test]
    fn the_format_slate_bakes_one_closed_gop_with_the_slot_encoder() {
        let encoder = ffmpeg_next::encoder::find_by_name("libx264").map(|_| "libx264");
        let cfg = multiview_output::sink::EncodeConfig {
            codec_name: "libx264".to_owned(),
            width: 64,
            height: 64,
            format: ffmpeg_next::format::Pixel::YUV420P,
            cadence: CADENCE,
            gop: 10,
            bit_rate: 100_000,
            audio: None,
            cuda_ordinal: None,
            color: Some(multiview_core::color::ColorInfo {
                primaries: multiview_core::color::ColorPrimaries::Bt709,
                transfer: multiview_core::color::TransferCharacteristic::Bt709,
                matrix: multiview_core::color::MatrixCoefficients::Bt709,
                range: multiview_core::color::ColorRange::Limited,
            }),
        };
        let black = Nv12Image::solid(
            64,
            64,
            16,
            128,
            128,
            multiview_core::color::ColorInfo::default(),
        )
        .unwrap();
        let baked = bake_slate(&cfg, &black, CodecKind::H264);
        let Some(encoder) = encoder else {
            let Err(err) = baked else {
                panic!("no libx264 linked: the bake must fail");
            };
            assert!(err.contains("not found"), "{err}");
            return;
        };
        let slate = baked.unwrap_or_else(|e| panic!("{encoder}: {e}"));
        assert_eq!(slate.packets().len(), 10);
        assert!(idr::is_self_contained_idr(
            &slate.packets()[0],
            CodecKind::H264,
            NalFraming::AnnexB
        ));
        assert!(slate.packets()[1..].iter().all(|p| !idr::is_idr(
            p,
            CodecKind::H264,
            NalFraming::AnnexB
        )));
    }

    /// x264 Annex B, P-only, GOP 10, AUD on every AU, SPS/PPS only on IDRs.
    fn x264_aus(frames: u32) -> Vec<Vec<u8>> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.h264");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg("testsrc2=size=160x120:rate=25")
            .args(["-frames:v", &frames.to_string(), "-pix_fmt", "yuv420p"])
            .args([
                "-threads",
                "1",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-x264-params",
            ])
            .arg("aud=1:keyint=10:min-keyint=10:scenecut=0:bframes=0:repeat-headers=1")
            .args(["-f", "h264"])
            .arg(&path)
            .status()
            .expect("spawn ffmpeg");
        assert!(status.success());
        let data = std::fs::read(&path).unwrap();
        // Split at each AUD (00 00 00 01 09).
        let starts: Vec<usize> = data
            .windows(5)
            .enumerate()
            .filter(|(_, w)| w[..4] == [0, 0, 0, 1] && w[4] & 0x1F == 9)
            .map(|(i, _)| i)
            .collect();
        starts
            .iter()
            .enumerate()
            .map(|(n, &a)| data[a..starts.get(n + 1).copied().unwrap_or(data.len())].to_vec())
            .collect()
    }

    /// Frames libav decodes from `aus` (any send/receive error panics).
    fn decoded_frames<'a>(aus: impl Iterator<Item = &'a [u8]>) -> usize {
        let mut dec = multiview_ffmpeg::H264PacketDecoder::new(Rational::new(1, 25)).unwrap();
        let mut frames = 0;
        for (i, au) in aus.enumerate() {
            dec.push(au, Some(i64::try_from(i).unwrap())).unwrap();
            while dec.receive_frame().unwrap().is_some() {
                frames += 1;
            }
        }
        dec.send_eof().unwrap();
        while dec.receive_frame().unwrap().is_some() {
            frames += 1;
        }
        frames
    }

    /// #344 D2a review R1-M-2 / R1-I-1: with a GOP longer than one frame the
    /// repeat builder is primed from the generation's IDR sets as they pass
    /// (the clock asks for a repeat after a P, which carries no sets). A
    /// source 2 % slow drives slow-drift corrections: a NONZERO number of
    /// repeat AUs, one packet per tick, DTS = tick throughout, and the whole
    /// emitted sequence (source AUs and repeats) decodes.
    #[test]
    fn slow_drift_repeats_with_sets_only_on_idrs_and_decodes() {
        multiview_ffmpeg::ensure_initialized().unwrap();
        let aus = x264_aus(300);
        assert_eq!(aus.len(), 300);
        assert!(aus.iter().skip(1).take(9).all(|a| idr::h264_nal_of_type(
            a,
            NalFraming::AnnexB,
            7
        )
        .is_none()));
        let tap = CompressedTap::new();
        let reader = tap.subscribe().unwrap();
        let now = Arc::new(AtomicU64::new(0));
        let clock_now = Arc::clone(&now);
        let slate = slate();
        let mut live = PassthroughLive::new(
            PassthroughSpec {
                cadence: CADENCE,
                codec: CodecKind::H264,
                stream_params: None,
            },
            reader,
            &slate,
            Box::new(move || clock_now.load(Ordering::Acquire)),
        )
        .unwrap();
        let status = live.status();
        live.start_at(0);
        // Frame k arrives at k * 1.02 ticks (the source runs 2 % slow).
        let arrival = |k: usize| u64::try_from(k).unwrap() * TICK_NS * 102 / 100;
        let canvas = Arc::new(
            Nv12Image::solid(
                2,
                2,
                16,
                128,
                128,
                multiview_core::color::ColorInfo::default(),
            )
            .unwrap(),
        );
        let mut next = 0_usize;
        let mut emitted: Vec<(PassthroughState, Vec<u8>)> = Vec::new();
        for tick in 0..300_u64 {
            now.store(tick * TICK_NS, Ordering::Release);
            while next < aus.len() && arrival(next) <= tick * TICK_NS {
                let a = &aus[next];
                let dts = i64::try_from(next).unwrap() * FRAME;
                tap.offer(TapAu {
                    data: Arc::from(a.as_slice()),
                    dts,
                    pts: dts,
                    time_base: Rational::new(1, 90_000),
                    strict_idr: idr::is_self_contained_idr(a, CodecKind::H264, NalFraming::AnnexB),
                    reference: true,
                    params_gen: 1,
                    arrival_ns: arrival(next),
                });
                next += 1;
            }
            let out = live
                .encode(BakedTick {
                    tick,
                    canvas: Arc::clone(&canvas),
                })
                .unwrap();
            assert_eq!(out.len(), 1, "tick {tick}: one packet");
            assert_eq!(
                out[0].dts(),
                Some(i64::try_from(tick).unwrap()),
                "DTS = tick"
            );
            emitted.push((status.state(), out[0].payload().unwrap().to_vec()));
        }
        let repeats = status.repeats.load(Ordering::Relaxed);
        assert!(repeats > 0, "slow drift corrected with repeats");
        let first = emitted
            .iter()
            .position(|(s, _)| *s == PassthroughState::Passthrough)
            .unwrap();
        let run: Vec<&(PassthroughState, Vec<u8>)> = emitted[first..]
            .iter()
            .take_while(|(s, _)| *s != PassthroughState::Slate)
            .collect();
        assert!(
            run.len() > 200,
            "one run through the corrections: {}",
            run.len()
        );
        assert!(run.iter().any(|(s, _)| *s == PassthroughState::Repeat));
        let frames = decoded_frames(run.iter().map(|(_, au)| au.as_slice()));
        assert_eq!(frames, run.len(), "every AU and repeat decodes");
    }

    fn matched_key() -> (CompressedTap, PassthroughLive, Arc<AtomicU64>) {
        use multiview_output::passthrough::match_rules::{ColourTags, PassCodec, Scan};
        let tags = ColourTags {
            primaries: Some(1),
            transfer: Some(1),
            matrix: Some(1),
            range: Some(0),
        };
        let slot = SlotSpec {
            codec: PassCodec::H264,
            max_profile: 100,
            max_level: 51,
            width: 16,
            height: 16,
            fps: CADENCE,
            scan: Scan::Progressive,
            colour: tags,
            bit_depth: 8,
            chroma: 1,
            bitrate_ceiling_kbps: 50,
            max_gop_ticks: 60,
            b_frames_allowed: true,
        };
        let traits = SourceTraits {
            codec: PassCodec::H264,
            profile: 100,
            constraint_flags: 0,
            level: 31,
            width: 16,
            height: 16,
            frame_rate: CADENCE,
            scan: Scan::Progressive,
            colour: tags,
            bit_depth: 8,
            chroma: 1,
        };
        let tap = CompressedTap::new();
        let reader = tap.subscribe().unwrap();
        let now = Arc::new(AtomicU64::new(0));
        let clock_now = Arc::clone(&now);
        let live = PassthroughLive::new(
            PassthroughSpec {
                cadence: CADENCE,
                codec: CodecKind::H264,
                stream_params: None,
            },
            reader,
            &slate(),
            Box::new(move || clock_now.load(Ordering::Acquire)),
        )
        .unwrap()
        .with_matcher(slot, Box::new(move || Some(traits.clone())));
        (tap, live, now)
    }

    /// Feed frame `k` (IDR every 30 unless `no_idr`, `pad` extra bytes) and
    /// encode tick `k`.
    fn feed_tick(
        tap: &CompressedTap,
        live: &mut PassthroughLive,
        now: &AtomicU64,
        k: u64,
        (pad, no_idr, gen): (usize, bool, u64),
    ) {
        now.store(k * TICK_NS, Ordering::Release);
        let key = !no_idr && k % 30 == 0;
        let mut data = if key { idr_au(SPS_A, 1) } else { p_au(1) };
        data.extend(std::iter::repeat_n(0x55_u8, pad));
        let dts = i64::try_from(k).unwrap() * FRAME;
        tap.offer(TapAu {
            data: Arc::from(data),
            dts,
            pts: dts,
            time_base: Rational::new(1, 90_000),
            strict_idr: key,
            reference: true,
            params_gen: gen,
            arrival_ns: k * TICK_NS,
        });
        let canvas = Arc::new(
            Nv12Image::solid(
                2,
                2,
                16,
                128,
                128,
                multiview_core::color::ColorInfo::default(),
            )
            .unwrap(),
        );
        live.encode(BakedTick { tick: k, canvas }).unwrap();
    }

    /// Review R1-M-1: after the verdict first passed, the measured rules
    /// still hold: a source whose bitrate rises above the ceiling, or that
    /// stops sending IDRs, stops matching; a DTS gap (a stall) alone does
    /// not; a new parameter generation is measured again from scratch.
    #[test]
    fn the_verdict_keeps_checking_bitrate_gop_and_raps_after_it_passed() {
        let (tap, mut live, now) = matched_key();
        let status = live.status();
        for k in 0..300 {
            feed_tick(&tap, &mut live, &now, k, (0, false, 1));
        }
        assert_eq!(status.verdict(), Some(Ok(())), "matched after 10 s");
        // A stall: 20 frames missing. The gap alone keeps the match.
        for k in 320..400 {
            feed_tick(&tap, &mut live, &now, k, (0, false, 1));
        }
        assert_eq!(status.verdict(), Some(Ok(())), "a DTS gap is not a miss");
        // Bitrate far above 50 kbit/s for 12 s: no longer matches.
        for k in 400..700 {
            feed_tick(&tap, &mut live, &now, k, (4_000, false, 1));
        }
        assert_eq!(
            status.verdict(),
            Some(Err(MatchMiss::BitrateAbove)),
            "the bitrate is still checked"
        );
        // Back to a low rate (12 s) matches again; then no IDR for 3 s.
        for k in 700..1000 {
            feed_tick(&tap, &mut live, &now, k, (0, false, 1));
        }
        assert_eq!(status.verdict(), Some(Ok(())));
        for k in 1000..1100 {
            feed_tick(&tap, &mut live, &now, k, (0, true, 1));
        }
        assert_eq!(status.verdict(), Some(Err(MatchMiss::GopTooLong)));
        // A new parameter generation starts the measurement over.
        for k in 1100..1110 {
            feed_tick(&tap, &mut live, &now, k, (0, false, 2));
        }
        assert_eq!(status.verdict(), Some(Err(MatchMiss::NotEnoughHistory)));
    }

    /// Review R2-M-1b: a verdict that fails while a run is on air ends the
    /// run onto the slate on the same tick (never keeps passing a source
    /// that no longer matches); the run returns only once it matches again.
    #[test]
    fn a_failing_verdict_ends_the_run_onto_the_slate() {
        let (tap, mut live, now) = matched_key();
        let status = live.status();
        for k in 0..300 {
            feed_tick(&tap, &mut live, &now, k, (0, false, 1));
        }
        assert_eq!(status.state(), PassthroughState::Passthrough);
        let mut failed_at = None;
        for k in 300..700 {
            feed_tick(&tap, &mut live, &now, k, (4_000, false, 1));
            if failed_at.is_none() && status.verdict().is_some_and(|v| v.is_err()) {
                failed_at = Some(k);
                assert_eq!(
                    status.state(),
                    PassthroughState::Slate,
                    "tick {k}: the slate on the tick the verdict failed"
                );
                assert_eq!(status.reason(), Some(BridgeReason::ParametersNoLongerMatch));
            } else if failed_at.is_some() {
                assert_eq!(status.state(), PassthroughState::Slate, "tick {k}");
            }
        }
        assert!(failed_at.is_some(), "the bitrate rule failed");
        // Back under the ceiling: it matches again and a new run starts.
        for k in 700..1100 {
            feed_tick(&tap, &mut live, &now, k, (0, false, 1));
        }
        assert_eq!(status.verdict(), Some(Ok(())));
        assert_eq!(status.state(), PassthroughState::Passthrough);
    }

    /// Review R2-M-1a: after a stall gap (the window is not CFR), a source
    /// whose bitrate rises above the ceiling in the SAME window stops
    /// matching: relaxing CFR never skips the rules after it.
    #[test]
    fn a_gap_never_hides_a_later_rule() {
        let (tap, mut live, now) = matched_key();
        let status = live.status();
        for k in 0..300 {
            feed_tick(&tap, &mut live, &now, k, (0, false, 1));
        }
        assert_eq!(status.verdict(), Some(Ok(())));
        // A gap, then heavy frames while the gap is still in the window.
        for k in 320..400 {
            feed_tick(&tap, &mut live, &now, k, (4_000, false, 1));
        }
        assert_eq!(
            status.verdict(),
            Some(Err(MatchMiss::BitrateAbove)),
            "the gap does not hide the bitrate rule"
        );
    }

    /// #344 D2b: the published delay is the emitted AU's exact source-time
    /// age: frame k arrives on tick k and a run starts `TARGET_DEPTH` ticks
    /// later, so a steady run publishes exactly `TARGET_DEPTH`.
    #[test]
    fn the_published_delay_is_the_emitted_aus_source_age() {
        let (log, _, status) = run(
            120,
            Script {
                stall: 0..0,
                change: u64::MAX,
            },
        );
        assert_eq!(log.last().unwrap().state, PassthroughState::Passthrough);
        assert_eq!(
            u64::from(status.delay_ticks()),
            multiview_output::passthrough::clock::TARGET_DEPTH
        );
    }

    /// #344 D2b (f), end to end with real media: a libx264 file (made by the
    /// ffmpeg CLI: 29.97 fps, GOP 30, no B-frames, 160x120) is demuxed by
    /// libav into the real `TapWriter`; a real `PassthroughLive` (its own
    /// matcher on, slate baked by libx264 when linked) emits one packet per
    /// tick at the 30000/1001 cadence, through a source stall; the packets
    /// are muxed to live TS HLS by the real segment sink; `ffprobe` reads
    /// the segments: every video packet's DTS delta is exactly one tick
    /// (3003 at 90 kHz), and the passthrough AUs are the source AUs
    /// byte for byte. Without libx264 (CI's LGPL image) the slate bake must
    /// fail (no key opens: the documented no-slate behaviour, the output
    /// stays on its encoded path); the rest runs on a slate cut from the
    /// fixture's own first GOP so the muxing and cadence are still proven.
    #[test]
    #[allow(clippy::too_many_lines)]
    // reason: one end-to-end scenario (fixture, demux, key, mux, probe).
    fn hls_p0_end_to_end_dts_is_one_tick_and_aus_are_the_source_bytes() {
        struct Feed(std::vec::IntoIter<EncodedPacket>);
        impl multiview_output::sink::PacketSource for Feed {
            fn next_packet(&mut self) -> multiview_output::Result<Option<EncodedPacket>> {
                Ok(self.0.next())
            }
        }
        use multiview_output::passthrough::match_rules::{ColourTags, PassCodec, Scan};
        const FPS: Rational = Rational::new(30_000, 1_001);
        const TICK: u64 = 33_366_667; // ns, rounded
        multiview_ffmpeg::ensure_initialized().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.ts");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg("testsrc2=size=160x120:rate=30000/1001:duration=30")
            .args([
                "-pix_fmt", "yuv420p", "-threads", "1", "-c:v", "libx264", "-preset", "veryfast",
            ])
            .args([
                "-x264-params",
                "keyint=30:min-keyint=30:scenecut=0:bframes=0:repeat-headers=1:colorprim=bt709:transfer=bt709:colormatrix=bt709:range=tv",
            ])
            .args([
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
            ])
            .args(["-color_range", "tv", "-b:v", "300k", "-f", "mpegts"])
            .arg(&src)
            .status()
            .expect("spawn ffmpeg (the CLI has libx264 in CI)");
        assert!(status.success());
        // Demux every video packet into the real tap writer.
        let mut input = ffmpeg_next::format::input(&src).unwrap();
        let stream = input
            .streams()
            .best(ffmpeg_next::media::Type::Video)
            .unwrap();
        let index = stream.index();
        let params = stream.parameters();
        let (codec, framing) = multiview_ffmpeg::stream_framing(&params).unwrap();
        let raw = multiview_ffmpeg::video_stream_facts(&params);
        let mux_params =
            multiview_ffmpeg::StreamCodecParameters::from_parameters(&params, Some((160, 120)));
        let facts = crate::passthrough_tap::OpenFacts {
            codec,
            framing,
            time_base: multiview_ffmpeg::from_ff_rational(stream.time_base()),
            frame_rate: FPS,
            profile: raw.profile,
            level: raw.level,
            width: raw.width,
            height: raw.height,
            color_primaries: raw.color_primaries,
            color_trc: raw.color_trc,
            color_space: raw.color_space,
            color_range: raw.color_range,
            field_order: raw.field_order,
            bits_per_raw_sample: raw.bits_per_raw_sample,
            extradata: raw.extradata,
            extradata_oversize: raw.extradata_oversize,
        };
        drop(params);
        let tap = Arc::new(crate::passthrough_tap::SourceTap::new());
        let reader = tap.tap().subscribe().unwrap();
        let arrival = Arc::new(AtomicU64::new(0));
        let a = Arc::clone(&arrival);
        let mut writer = crate::passthrough_tap::TapWriter::connect(
            Arc::clone(&tap),
            facts,
            Box::new(move || Some(a.load(Ordering::Acquire))),
        );
        let packets: Vec<(Vec<u8>, i64, i64, bool)> = input
            .packets()
            .filter(|(s, _)| s.index() == index)
            .map(|(_, p)| {
                (
                    p.data().unwrap().to_vec(),
                    p.dts().unwrap(),
                    p.pts().unwrap(),
                    p.is_key(),
                )
            })
            .collect();
        assert!(packets.len() >= 890, "{} packets", packets.len());
        // The slate: libx264 when linked; otherwise the documented failure.
        let slot_cfg = multiview_output::sink::EncodeConfig {
            codec_name: "libx264".to_owned(),
            width: 160,
            height: 120,
            format: ffmpeg_next::format::Pixel::YUV420P,
            cadence: FPS,
            gop: 30,
            bit_rate: 300_000,
            audio: None,
            cuda_ordinal: None,
            color: Some(multiview_core::color::ColorInfo {
                primaries: multiview_core::color::ColorPrimaries::Bt709,
                transfer: multiview_core::color::TransferCharacteristic::Bt709,
                matrix: multiview_core::color::MatrixCoefficients::Bt709,
                range: multiview_core::color::ColorRange::Limited,
            }),
        };
        let black = Nv12Image::solid(
            160,
            120,
            16,
            128,
            128,
            multiview_core::color::ColorInfo::default(),
        )
        .unwrap();
        let baked = bake_slate(&slot_cfg, &black, CodecKind::H264);
        let x264 = ffmpeg_next::encoder::find_by_name("libx264").is_some();
        let slate = if x264 {
            baked.expect("libx264 linked: the slate bakes")
        } else {
            assert!(baked.is_err(), "no libx264: the bake fails (no key opens)");
            // A stand-in slate for the mux check: the fixture's first GOP.
            let mut gop = Vec::new();
            for (data, ..) in packets.iter().take(30) {
                gop.push(
                    idr::to_annex_b(data, framing, MAX_AU_BYTES)
                        .unwrap()
                        .to_vec(),
                );
            }
            FormatSlate::new(gop, CodecKind::H264).unwrap()
        };
        let now = Arc::new(AtomicU64::new(0));
        let n2 = Arc::clone(&now);
        let tags = ColourTags {
            primaries: Some(1),
            transfer: Some(1),
            matrix: Some(1),
            range: Some(0),
        };
        let slot = SlotSpec {
            codec: PassCodec::H264,
            max_profile: 100,
            max_level: 51,
            width: 160,
            height: 120,
            fps: FPS,
            scan: Scan::Progressive,
            colour: tags,
            bit_depth: 8,
            chroma: 1,
            bitrate_ceiling_kbps: 2_000,
            max_gop_ticks: 60,
            b_frames_allowed: true,
        };
        let traits_tap = Arc::clone(&tap);
        let mut live = PassthroughLive::new(
            PassthroughSpec {
                cadence: FPS,
                codec: CodecKind::H264,
                stream_params: None,
            },
            reader,
            &slate,
            Box::new(move || n2.load(Ordering::Acquire)),
        )
        .unwrap()
        .with_matcher(
            slot,
            Box::new(move || traits_tap.stream().map(|s| s.traits.clone())),
        )
        .with_slate_move_points(false);
        let status = live.status();
        live.start_at(0);
        // Frame k arrives on tick k, except a 15-frame stall at 370 (after
        // the first match: 10 s of history is 300 frames).
        let canvas = Arc::new(
            Nv12Image::solid(
                2,
                2,
                16,
                128,
                128,
                multiview_core::color::ColorInfo::default(),
            )
            .unwrap(),
        );
        let ticks = u64::try_from(packets.len()).unwrap();
        let mut out = Vec::new();
        let mut emitted: Vec<(PassthroughState, Vec<u8>)> = Vec::new();
        for t in 0..ticks {
            let t_ns = t * TICK;
            now.store(t_ns, Ordering::Release);
            arrival.store(t_ns, Ordering::Release);
            if !(370..385).contains(&t) {
                let (data, dts, pts, key) = &packets[usize::try_from(t).unwrap()];
                writer.on_packet(data, Some(*dts), Some(*pts), *key);
            }
            let p = live
                .encode(BakedTick {
                    tick: t,
                    canvas: Arc::clone(&canvas),
                })
                .unwrap();
            assert_eq!(p.len(), 1, "tick {t}: one packet");
            assert_eq!(p[0].dts(), Some(i64::try_from(t).unwrap()));
            emitted.push((status.state(), p[0].payload().unwrap().to_vec()));
            out.extend(p);
        }
        assert_eq!(
            status.verdict(),
            Some(Ok(())),
            "the real source matches its slot"
        );
        assert!(
            status.runs.load(Ordering::Relaxed) >= 2,
            "a run, a stall and a return"
        );
        assert!(status.stalls.load(Ordering::Relaxed) >= 1);
        // Passthrough AU bytes are the source AU bytes (Annex B, as the
        // tap re-frames; TS input is Annex B already).
        let source: std::collections::HashSet<Vec<u8>> = packets
            .iter()
            .map(|(d, ..)| idr::to_annex_b(d, framing, MAX_AU_BYTES).unwrap().to_vec())
            .collect();
        let passed: Vec<&Vec<u8>> = emitted
            .iter()
            .filter(|(s, _)| *s == PassthroughState::Passthrough)
            .map(|(_, d)| d)
            .collect();
        assert!(passed.len() > 300, "{} AUs passed through", passed.len());
        assert!(
            passed.iter().all(|d| source.contains(*d)),
            "every passthrough AU equals a source AU byte for byte"
        );
        // The whole emitted sequence (slate, source runs, slate across the
        // stall, the return run) is decodable by libav as one stream.
        assert_eq!(
            decoded_frames(emitted.iter().map(|(_, d)| d.as_slice())),
            emitted.len(),
            "every emitted packet (slate and source) decodes"
        );
        // Mux to live TS HLS and probe the segments.
        // Only ever inside the test's own fresh temp dir.
        let hls = dir.path().join("hls");
        std::fs::create_dir_all(&hls).unwrap();
        let sink = multiview_output::sink::PacketMuxSink::segment_live(
            &hls,
            "seg",
            hls.join("index.m3u8"),
            1_000,
            multiview_output::SharedEpoch::new(),
        );
        sink.run(&mut Feed(out.into_iter()), &mux_params, live.time_base())
            .unwrap();
        // The segments the published media playlist lists (complete ones).
        let playlist = std::fs::read_dir(&hls)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.starts_with("video-g")
                        && std::path::Path::new(n)
                            .extension()
                            .is_some_and(|x| x.eq_ignore_ascii_case("m3u8"))
                })
            })
            .unwrap_or_else(|| hls.join("index.m3u8"));
        let text = std::fs::read_to_string(&playlist).unwrap();
        let segs: Vec<std::path::PathBuf> = text
            .lines()
            .filter(|l| {
                !l.starts_with('#')
                    && std::path::Path::new(l)
                        .extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("ts"))
            })
            .map(|l| hls.join(l))
            .collect();
        assert!(segs.len() >= 20, "{segs:?}");
        // Probed as a player reads them, as one stream (a segment cut short
        // at a run start is too small for ffprobe alone to find the stream).
        let joined = dir.path().join("joined.ts");
        let mut bytes = Vec::new();
        for seg in &segs {
            bytes.extend(std::fs::read(seg).unwrap());
        }
        std::fs::write(&joined, bytes).unwrap();
        let o = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
            .args(["packet=dts", "-of", "csv=p=0"])
            .arg(&joined)
            .output()
            .expect("spawn ffprobe");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let dts: Vec<i64> = String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| l.trim().trim_end_matches(',').parse::<i64>().ok())
            .collect();
        // The listed segments cover the run (window 1000 keeps all; the
        // last, still open segment may be unlisted).
        assert!(
            u64::try_from(dts.len()).unwrap() + 2 * 30 >= ticks,
            "{} of {ticks} packets in the listed segments",
            dts.len()
        );
        for w in dts.windows(2) {
            assert_eq!(w[1] - w[0], 3003, "DTS delta = one tick at 90 kHz: {w:?}");
        }
    }
}
