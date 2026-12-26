//! Output routing on the bake consumer (ADR-0108 slice 1, design §4.2-4.5, §7).
//!
//! [`OutputRouter`] runs once per Program tick on the bake consumer, right after
//! the dispatcher event drain and before the bake. It owns the take state
//! machine, the registry of encoders keyed by `(picture bus, settings)`, the
//! live open (one serialised `routing-open` thread), the linger/close (one
//! `routing-reaper` thread) and the feeding of live-opened encoders from the
//! `routing-aux` picture-bus slots.
//!
//! Isolation (invariant #10): every queue is bounded and drops when full.
//! The consumer never blocks on a live-opened worker (`offer`, never
//! `offer_within`), never joins a worker, never waits for an open. Base
//! (Program) encoders are offered exactly as before by the pipeline.
//! Nothing here runs on the output clock.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use multiview_control::cast_streams::identity::UnrequestedReason;

use multiview_compositor::pipeline::Nv12Image;
use multiview_core::time::{MediaTime, Rational};
use multiview_engine::clean_gate::{CleanDskGate, CleanReservation};
use multiview_ffmpeg::EncodedPacket;
use multiview_framestore::{SwapCell, TileStore};

use crate::binding_delivery::WindowDelivery;
use crate::pipeline::PipelineError;
use crate::rendition_dispatch::{
    DispatchError, DtsTimeBase, MoveGate, MoveOutcome, MoveRefusal, ParameterSets,
    RenditionDispatcher,
};
use crate::rendition_workers::{
    BakedTick, ClosingWorker, DispatchEvent, OfferRejection, RenditionWorker, ReorderBound,
    VideoEncodeWorker,
};
pub use crate::routing_audio::AudioChoice;
use crate::routing_audio::{AudioTakeProgress, AudioTakeStart};
use crate::routing_aux::{AuxFeed, AuxFeeds, AuxFormat, LayoutRef, PictureBus, PictureBusSlot};
pub use passthrough::{
    static_verdict, PassEligibility, PassHooks, PassOpenFn, PassRequest, PassthroughCounters,
    PassthroughView, TraitsLookup, MAX_PASSTHROUGH_KEYS, MAX_PASSTHROUGH_KEYS_PER_PRINCIPAL,
    NOT_SUPPORTED_ON_MEDIUM, NO_BRIDGE_SESSION, PASS_METER_LIMIT_TICKS, PASS_OPEN_DEADLINE_TICKS,
    PASS_RETRY_TICKS,
};
pub use sets::{TakeSet, MAX_SET_MEMBERS};

/// Longest accepted `principal` / `operation_id`, in bytes.
pub const MAX_TAKE_ID_BYTES: usize = 128;
/// Take mailbox capacity (the `COMMAND_CAPACITY` pattern, §4.4).
pub const TAKE_MAILBOX: usize = 64;
/// Outcome stream capacity; full = drop + count.
pub const OUTCOME_CAPACITY: usize = 64;
/// A take whose feed is not fresh is refused after this many ticks (§4.5).
pub const TAKE_PRIME_DEADLINE_TICKS: u64 = 50;
/// The oldest routed picture a take accepts (500 ms at 30 fps, like a source's
/// live hold). An aux thread that needs more than one tick per pass publishes
/// pictures that are a few ticks old: late, not absent (#745).
const TAKE_FRESH_LAG_TICKS: u64 = 15;
/// A live open must deliver within this many ticks of admission (§4.3).
pub const OPEN_DEADLINE_TICKS: u64 = 90;
/// At most one forced IDR per this many ticks per encoder (§4.2).
pub const FORCE_FLOOR_TICKS: u64 = 60;
/// Held ticks before a bus is reported degraded (§4.2 step 6).
pub const DEGRADED_AFTER_TICKS: u64 = 60;
/// Held ticks before every output on the bus falls back to Program.
pub const FALLBACK_AFTER_TICKS: u64 = 150;
/// A 0-subscriber encoder closes this many ticks later (10 s).
pub const LINGER_TICKS: u64 = 300;
/// Default `routing.max_aux_canvases`: routed layouts composing at once
/// (design §7 admission rule 1). One-cell feeds are not counted: they are
/// the identity or a single blit.
pub const DEFAULT_MAX_AUX_CANVASES: usize = 2;
/// Open request queue capacity (§4.3).
pub const OPEN_QUEUE: usize = 4;
/// Reaper queue capacity; full = the handle is dropped unjoined (counted).
pub const REAPER_QUEUE: usize = 8;
/// Largest gap a live-opened worker fills with its last canvas.
/// Sized to cover a full consumer substitution gap (`FRAME_SUBSTITUTION_LIMIT`
/// = 8 in the pipeline) on top of a full worker queue (`WORKER_QUEUE_TICKS` = 4)
/// and the offers dropped meanwhile, so a transient stall never fails a key.
pub const MAX_GAP_FILL_TICKS: u64 = 24;
/// A live format reset (#342 B3) that has not landed within this many ticks
/// is refused; the output keeps its format.
pub const REFORMAT_DEADLINE_TICKS: u64 = 150;
/// The reformat mailbox (control plane → router); full = `engine-busy`.
pub const REFORMAT_MAILBOX: usize = 8;
/// Operation-id prefixes of a start-up (boot) take — `boot:<output index>`
/// and the audio-only `boot:audio:<output index>` — defined once in the
/// control plane, whose outcome relay never persists a boot outcome
/// ([`multiview_control::output_routing::is_boot_take`]). Every boot id is
/// keyed on the OUTPUT INDEX, never parsed from the config id (PR #352 round
/// 2): a config id (an HLS one is a path) can be arbitrarily long.
pub use multiview_control::output_routing::{BOOT_AUDIO_TAKE_PREFIX, BOOT_TAKE_PREFIX};

/// Whether `operation_id` is a video (or combined) boot take — the kind that
/// enters the bounded retry window. An audio-only boot take
/// (`boot:audio:<id>`) is a boot take too (never persisted) but has no fresh
/// gate, so it is never retried.
fn is_boot_video_take(operation_id: &str) -> bool {
    multiview_control::output_routing::is_boot_take(operation_id)
        && !operation_id.starts_with(BOOT_AUDIO_TAKE_PREFIX)
}
/// The principal a boot take is charged to.
pub const BOOT_PRINCIPAL: &str = "system:boot";
/// A refused boot take is re-issued at most once per this many seconds …
pub const BOOT_RETRY_SECS: i64 = 2;
/// … for at most this long after the run's first tick; then the output stays
/// on Program (logged).
pub const BOOT_WINDOW_SECS: i64 = 30;
/// Live-opened workers' event queue to the consumer.
const DYNAMIC_EVENT_QUEUE: usize = 64;
const NO_FORCE: u64 = u64::MAX;

/// One take request (already authorized by the control plane).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputTake {
    /// Caller's id, echoed in the outcome.
    pub operation_id: String,
    /// Output index in the run's output list.
    pub output_index: usize,
    /// Destination picture bus (`None`: an audio-only take, the video is
    /// untouched).
    pub bus: Option<PictureBus>,
    /// The output's new audio choice (`None`: keep the current one).
    pub audio: Option<AudioChoice>,
    /// The principal the encoder is attributed to.
    pub principal: String,
}

/// A live format reset of one output (#342 B3, Class-2 for that output
/// only): a new encoder at `settings` (the SAME codec, a new size / fit /
/// bit rate) is opened off the clock, warmed, and the output is force-moved
/// onto it at an IDR (make-before-break, flagged a decoder-config change);
/// it then becomes the output's base key. Program and every other output
/// are untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reformat {
    /// Caller's id, echoed in the outcome.
    pub operation_id: String,
    /// Output index in the run's output list.
    pub output_index: usize,
    /// The new encoder settings (opened by the router's opener).
    pub settings: ReformatSettings,
    /// The new format a routed source/PVW is composed at for this output
    /// (`None` = the canvas with the default fit).
    pub feed_format: Option<AuxFormat>,
    /// The principal the encoder is attributed to.
    pub principal: String,
}

/// The encoder settings of a [`Reformat`]: what the opener needs to open an
/// encoder that is not one of the run's rendition settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReformatSettings {
    /// The concrete encoder name (must equal the output's current one).
    pub codec_name: String,
    /// Encoded width.
    pub width: u32,
    /// Encoded height.
    pub height: u32,
    /// Bit rate in bit/s.
    pub bit_rate: usize,
    /// The format Program/Clean are converted to (`None` = canvas-sized).
    pub base_format: Option<AuxFormat>,
}

/// Why a [`Reformat`] was refused before or while it ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReformatRefusal {
    /// The output cannot reset live (out-of-band parameter sets, a codec
    /// change, an unroutable kind): the change applies on the next restart.
    RestartRequired,
    /// No encoder capacity, or the open queue is full.
    Capacity,
    /// The encoder did not open, warm or move within
    /// [`REFORMAT_DEADLINE_TICKS`].
    EncoderNotReady,
    /// A newer reformat of the same output replaced it.
    Superseded,
}

impl ReformatRefusal {
    /// The wire suffix (`reset:refused:<this>`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RestartRequired => "restart-required",
            Self::Capacity => "capacity",
            Self::EncoderNotReady => "encoder-not-ready",
            Self::Superseded => "superseded",
        }
    }
}

/// A stored layout changed in the accepted library (ADR-0108 §10.1, PR 2):
/// every output on that layout follows it live.
#[derive(Debug, Clone)]
pub enum LayoutChange {
    /// The layout was edited: its newly resolved body (same id). Outputs on
    /// it compose the new body from the next tick, at an IDR.
    Edited(LayoutRef),
    /// Same edit with the control-authorized output targets for cell refresh.
    WithCells(
        LayoutRef,
        Arc<[(usize, multiview_control::output_routing::CellBinding)]>,
    ),
    /// The wall no longer routes, but named inputs can still be tapped.
    CellsOnly {
        /// Instance id shared by all bindings.
        id: String,
        /// Same edit fence as the wall removal.
        revision: u64,
        /// Authorized outputs and pre-placement owners.
        targets: Arc<[(usize, multiview_control::output_routing::CellBinding)]>,
    },
    /// The layout was deleted or no longer routes (another canvas, a
    /// translucent cell), at `revision` ([`next_layout_revision`] order):
    /// outputs on it fall back to Program, and a take carrying an older body
    /// is refused.
    Removed {
        /// The layout id.
        id: String,
        /// The revision of the removal.
        revision: u64,
    },
}

impl LayoutChange {
    fn id(&self) -> &str {
        match self {
            Self::Edited(layout) | Self::WithCells(layout, _) => &layout.id,
            Self::Removed { id, .. } | Self::CellsOnly { id, .. } => id,
        }
    }

    fn revision(&self) -> u64 {
        match self {
            Self::Edited(layout) | Self::WithCells(layout, _) => layout.body.revision,
            Self::Removed { revision, .. } | Self::CellsOnly { revision, .. } => *revision,
        }
    }
}

pub use multiview_control::output_routing::next_layout_revision;

/// Layout ids whose latest state the router remembers; removals are
/// forgotten first, then the oldest revision. A take whose body is not newer
/// than any forgotten state, and whose layout has no remembered state, is
/// refused (fail closed).
pub const LAYOUT_STATES: usize = 64;

/// Layout changes the inbox holds at most (distinct ids).
pub const LAYOUT_INBOX: usize = 64;
/// Layout changes the router applies per tick at most (the rest wait).
pub const LAYOUT_CHANGES_PER_TICK: usize = 8;

/// Latest layout changes not yet applied, coalesced per id (the newest
/// revision wins). Bounded at [`LAYOUT_INBOX`] ids: a change for a layout
/// that composes now is never evicted (at most `max_aux_canvases` plus
/// lingering ones, far below the bound); another evicted change raises
/// `forgotten`, so a take older than it fails closed at the router.
/// Written by the control plane, drained by the router with `try_lock` (never
/// blocks the consumer; on contention it retries next tick).
#[derive(Default)]
struct InboxState {
    drained: u64,
    changes: HashMap<String, LayoutChange>,
    forgotten: u64,
}

type LayoutInbox = Arc<Mutex<InboxState>>;

// The review HMAC salt rotates at process start, so run IDs only need to
// distinguish successive router instances within this process.
static NEXT_RUN: AtomicU64 = AtomicU64::new(1);

use multiview_compositor::pipeline::history::PictureBudget;

fn history_within_budget(costs: impl Iterator<Item = usize>, formatted: &PictureBudget) -> bool {
    std::iter::once(formatted.used())
        .chain(costs)
        .try_fold(crate::routing_aux::MAX_HISTORY_BYTES, usize::checked_sub)
        .is_some()
}

/// Insert `change` into a revision-ordered map (an older revision for the
/// same id is ignored). At `bound` entries the oldest is evicted (removals
/// first); returns the evicted revision, which the caller records as a
/// watermark so a take older than a forgotten state fails closed.
fn remember(
    map: &mut HashMap<String, LayoutChange>,
    change: LayoutChange,
    bound: usize,
    keep: &[String],
) -> Option<u64> {
    if map
        .get(change.id())
        .is_some_and(|known| known.revision() > change.revision())
    {
        return None;
    }
    let mut evicted = None;
    if !map.contains_key(change.id()) && map.len() >= bound {
        if let Some((oldest, revision)) = map
            .iter()
            .filter(|(id, _)| !keep.iter().any(|k| k == *id))
            .min_by_key(|(_, c)| (!matches!(c, LayoutChange::Removed { .. }), c.revision()))
            .map(|(id, c)| (id.clone(), c.revision()))
        {
            map.remove(&oldest);
            evicted = Some(revision);
        }
    }
    map.insert(change.id().to_owned(), change);
    evicted
}

/// The take was not enqueued: the mailbox is full or the run ended (HTTP 503
/// `engine-busy` in the later API PR), or the take's `principal` /
/// `operation_id` exceeds [`MAX_TAKE_ID_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TakeBusy;

/// Why a take was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefuseReason {
    /// The feed was not fresh within [`TAKE_PRIME_DEADLINE_TICKS`].
    FeedNotFresh,
    /// No encoder capacity (global or per principal), or the open queue is full.
    Capacity,
    /// The destination encoder did not start, or no keyframe arrived in time.
    EncoderNotReady,
    /// The output or feed cannot be routed.
    Unroutable,
    /// The feed's encoder configuration differs from the output's and the
    /// output's container cannot take it in band (output-routing.md §4.2).
    FormatMismatch,
    /// An atomic set's mixer half re-patches the input on Program under
    /// `protect` (or the Program/Preview input during an AUTO), §12.8: every
    /// member of the set reports it.
    OnAirProtected,
}

impl RefuseReason {
    /// Operator-facing explanation (never names a group or shared encoder).
    #[must_use]
    pub const fn operator_message(self) -> &'static str {
        match self {
            Self::FeedNotFresh => "This feed has no current picture; the take was refused",
            Self::Capacity => "No encoder capacity is available; the take was refused",
            Self::EncoderNotReady => {
                "This feed's encoder did not become ready; the take was refused"
            }
            Self::Unroutable => "This feed cannot be routed to the output; the take was refused",
            Self::FormatMismatch => {
                "This feed's encoder settings differ from the output's; the take was refused \
                 to avoid a corrupt stream"
            }
            Self::OnAirProtected => {
                "The set would re-patch the mixer input on Program; the take was refused"
            }
        }
    }
}

/// Why an output fell back to Program on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackReason {
    /// The aux picture thread failed or stopped publishing.
    AuxFailed,
    /// The output's live-opened encoder failed, ended or wedged.
    EncoderFailed,
}

impl FallbackReason {
    /// Operator-facing explanation (never names a group or shared encoder).
    #[must_use]
    pub const fn operator_message(self) -> &'static str {
        match self {
            Self::AuxFailed => {
                "This feed stopped delivering pictures; the output is back on Program"
            }
            Self::EncoderFailed => {
                "The encoder for this feed stopped; the output is back on Program"
            }
        }
    }
}

/// A live key whose worker produced no event for this many consecutive
/// offered ticks is wedged (design §9 chaos 5) and is closed: its outputs
/// fall back to Program at a RAP.
pub const WEDGED_ENCODER_TICKS: u32 = 90;

/// The result of one take (or an unrequested fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeResult {
    /// The output now carries the requested feed from `tick`.
    Applied,
    /// A newer take for the same output replaced this one.
    Superseded,
    /// Refused; the output kept its feed.
    Refused(RefuseReason),
    /// Moved back to Program without a take.
    Fallback(FallbackReason),
    /// A live format reset landed: the output carries its new format from
    /// `tick` (#342 B3).
    ResetApplied,
    /// A live format reset was refused; the output kept its format.
    ResetRefused(ReformatRefusal),
}

/// One outcome on the outcome stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeOutcome {
    /// The take's id (empty for a fallback).
    pub operation_id: String,
    /// The output.
    pub output_index: usize,
    /// The tick the outcome was decided (Applied: the first tick of the feed).
    pub tick: u64,
    /// What happened.
    pub outcome: TakeResult,
    /// The output's bus after this outcome (for `Applied`, the taken bus):
    /// lets the control plane persist an applied take from the outcome alone.
    pub bus: PictureBus,
    /// The output's audio choice after this outcome (`None` for a run
    /// without program audio), for persistence.
    pub audio: Option<AudioChoice>,
}

/// A pending take, as seen in the snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingView {
    /// Destination bus name (the current bus for an audio-only take).
    pub bus: String,
    /// The take's audio choice label, when it carries one.
    pub audio: Option<String>,
    /// Ticks it has waited.
    pub held_ticks: u64,
}

/// Identity of the exact landed feed, without pinning a retired surface or
/// looking up a replacement with the same name after a reset.
#[derive(Debug, Clone, Default)]
pub(crate) struct WorkSlot(std::sync::Weak<PictureBusSlot>);

impl PartialEq for WorkSlot {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for WorkSlot {}

impl WorkSlot {
    pub(crate) fn review_generation(&self) -> Option<u64> {
        Some(self.0.upgrade()?.review_generation())
    }

    pub(crate) fn sample(&self) -> Option<multiview_control::output_routing::PictureWork> {
        self.0.upgrade()?.work()
    }
}

pub use multiview_control::output_routing::FormattedVideo;
#[path = "formatted_delay.rs"]
mod formatted_delay;
pub use formatted_delay::{FormattedDelay, SourceGrant};
#[path = "formatted_return.rs"]
mod formatted_return;
pub use formatted_return::{FormattedReturn, ReturnLease};

#[derive(Debug, Default)]
pub(crate) struct FormattedMeter {
    pub(crate) headroom: EncodeHeadroom,
    sequence: AtomicU64,
    tick: AtomicU64,
    dimensions: AtomicU64,
    requested: AtomicBool,
    delay: formatted_delay::Publisher,
    reader: std::sync::Mutex<std::sync::Weak<std::sync::OnceLock<BakedTick>>>,
}

/// Single writer. A measured service-time screen, not a prediction of
/// downstream latency or a reservation of future hardware throughput.
#[derive(Debug, Default)]
pub(crate) struct EncodeHeadroom {
    origin: std::sync::OnceLock<std::time::Instant>,
    sequence: AtomicU64,
    tick: AtomicU64,
    period: AtomicU64,
    streak: AtomicU64,
    stamp: AtomicU64,
}

impl EncodeHeadroom {
    const REQUIRED: u64 = 120;

    pub(crate) fn finish(
        &self,
        tick: u64,
        num: i64,
        den: i64,
        elapsed: std::time::Duration,
        now: std::time::Instant,
    ) {
        let period = if num > 0 && den > 0 {
            u64::try_from(i128::from(num) * 1_000_000_000 / i128::from(den)).unwrap_or(0)
        } else {
            0
        };
        let origin = self.origin.get_or_init(|| now);
        let stamp =
            u64::try_from(now.saturating_duration_since(*origin).as_nanos()).unwrap_or(u64::MAX);
        self.sequence.fetch_add(1, Ordering::SeqCst);
        let contiguous = self.tick.load(Ordering::SeqCst).checked_add(1) == Some(tick)
            && self.period.load(Ordering::SeqCst) == period
            && stamp.saturating_sub(self.stamp.load(Ordering::SeqCst)) <= period.saturating_mul(3);
        let streak = if period == 0 || elapsed.as_nanos() > u128::from(period / 2) {
            0
        } else if contiguous {
            self.streak.load(Ordering::SeqCst).saturating_add(1)
        } else {
            1
        };
        self.tick.store(tick, Ordering::SeqCst);
        self.stamp.store(stamp, Ordering::SeqCst);
        self.period.store(period, Ordering::SeqCst);
        self.streak.store(streak, Ordering::SeqCst);
        self.sequence.fetch_add(1, Ordering::SeqCst);
    }

    fn ready(&self, since: u64, now: std::time::Instant) -> bool {
        let Some(origin) = self.origin.get() else {
            return false;
        };
        let seq = self.sequence.load(Ordering::SeqCst);
        let stamp = self.stamp.load(Ordering::SeqCst);
        let period = self.period.load(Ordering::SeqCst);
        let elapsed = now.saturating_duration_since(*origin).as_nanos();
        seq % 2 == 0
            && self.streak.load(Ordering::SeqCst) >= Self::REQUIRED
            && self.tick.load(Ordering::SeqCst).saturating_sub(since) >= Self::REQUIRED - 1
            && elapsed >= u128::from(stamp)
            && elapsed - u128::from(stamp) <= 3 * u128::from(period)
            && self.sequence.load(Ordering::SeqCst) == seq
    }
}

impl FormattedMeter {
    /// Single encoder worker writer. Metering alone never pins a picture.
    pub(crate) fn record(&self, item: &BakedTick) {
        self.sequence.fetch_add(1, Ordering::SeqCst);
        self.tick.store(item.tick, Ordering::SeqCst);
        self.dimensions.store(
            (u64::from(item.canvas.width()) << 32) | u64::from(item.canvas.height()),
            Ordering::SeqCst,
        );
        self.sequence.fetch_add(1, Ordering::SeqCst);
        self.delay.offer(item);
        if self.requested.load(Ordering::Acquire) {
            // Contention simply defers the optional sample. Never execute
            // consumer code, wait for a reader, or allocate a picture here.
            if let Ok(reader) = self.reader.try_lock() {
                self.requested.store(false, Ordering::Release);
                if let Some(reply) = reader.upgrade() {
                    let _ = reply.set(BakedTick {
                        tick: item.tick,
                        canvas: Arc::clone(&item.canvas),
                    });
                }
            }
        }
    }
}

/// One optional sample of an encoder worker's successful submission. All
/// consumers of this request borrow the same picture; dropping the last
/// handle cancels an unanswered request or releases its one ring reference.
#[derive(Clone)]
pub struct FormattedPictureRequest(Arc<std::sync::OnceLock<BakedTick>>, FormattedTap);

impl FormattedPictureRequest {
    /// Absolute submission tick and exact immutable input, never a decode
    /// of the output packets. Returns immediately, including on worker exit.
    #[must_use]
    pub fn picture(&self) -> Option<(u64, &Nv12Image)> {
        let item = self.0.get()?;
        let FormattedTap(worker, landing) = &self.1;
        let _live = worker.upgrade()?;
        if let Some(landing) = landing {
            landing.accepts(worker, item.tick)?;
        }
        Some((item.tick, item.canvas.as_ref()))
    }
}

/// Weak worker identity. Reusing a dispatcher key never revives a stale tap.
#[derive(Debug, Clone, Default)]
pub struct FormattedTap(
    std::sync::Weak<FormattedMeter>,
    Option<formatted_delay::Landing>,
);

impl PartialEq for FormattedTap {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0) && self.layout_body().ptr_eq(&other.layout_body())
    }
}
impl Eq for FormattedTap {}

impl FormattedTap {
    pub(crate) fn has_headroom(&self, since: u64, now: std::time::Instant) -> bool {
        self.0
            .upgrade()
            .is_some_and(|m| m.headroom.ready(since, now))
    }

    /// Request the next available submitted picture off clock. At most one
    /// outstanding sample per worker, including across identical outputs.
    /// A busy or retired tap refuses instead of queueing. The caller must
    /// check the landed tap identity again before using a delayed answer.
    #[must_use]
    pub fn request_picture(&self) -> Option<FormattedPictureRequest> {
        let meter = self.0.upgrade()?;
        if let Some(landing) = &self.1 {
            landing.current(&self.0)?;
        }
        let mut reader = meter.reader.try_lock().ok()?;
        if reader.strong_count() != 0 {
            return None;
        }
        let reply = Arc::new(std::sync::OnceLock::new());
        *reader = Arc::downgrade(&reply);
        meter.requested.store(true, Ordering::Release);
        Some(FormattedPictureRequest(reply, self.clone()))
    }

    pub(crate) fn new(meter: &Arc<FormattedMeter>) -> Self {
        Self(Arc::downgrade(meter), None)
    }

    /// Omit a racing, retired or not-yet-submitted sample rather than wait.
    #[must_use]
    pub fn sample(&self) -> Option<FormattedVideo> {
        let meter = self.0.upgrade()?;
        let seq = meter.sequence.load(Ordering::SeqCst);
        if seq == 0 || seq % 2 != 0 {
            return None;
        }
        let tick = meter.tick.load(Ordering::SeqCst);
        let dimensions = meter.dimensions.load(Ordering::SeqCst);
        let width = u32::try_from(dimensions >> 32).ok()?;
        let height = u32::try_from(dimensions & u64::from(u32::MAX)).ok()?;
        (seq == meter.sequence.load(Ordering::SeqCst)).then_some(FormattedVideo {
            tick,
            width,
            height,
            submitted: seq / 2,
        })
    }
}

/// One output's routing state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputRouteView {
    pub(crate) cells: multiview_control::output_routing::CellOwners,
    /// The landed key's pre-encode input; never inferred from desired format.
    pub formatted: FormattedTap,
    pub(crate) work_slot: WorkSlot,
    pub(crate) audio_settled: bool,
    /// Sources still heard besides `audio` while a crossfade lands (labels).
    pub(crate) audio_outgoing: Vec<String>,
    pub(crate) settled_track_input: Option<String>,
    /// Current bus name (`program`, `preview`, `clean`, `src:<id>`,
    /// `aux:<layout>`).
    pub bus: String,
    /// Internal encoding label.
    pub key: String,
    /// Tick the current feed started.
    pub since_tick: u64,
    /// A take in progress.
    pub pending: Option<PendingView>,
    /// The current bus is holding its last picture beyond the degraded bound.
    pub degraded: bool,
    /// The audio the output carries (once scheduled changes landed):
    /// `program`, `none`, `src:<id>`, `track:<name>`, `preview`.
    pub audio: String,
    /// The output's audio choice: `follow`, `program`, `none`, `src:<id>`,
    /// `track:<name>`.
    pub audio_choice: String,
    /// Whether the output runs a private encoded audio bus now (a take that
    /// changes its audio then costs no new audio encode).
    pub private_audio: bool,
    /// Why a mix-minus return output carries silence (`excluded:<id>`,
    /// `no_return`), when it does.
    pub audio_silenced: Option<String>,
    /// The §12.4 path the engine knows by itself: `Some("P0")` while the
    /// output is on a passthrough key (#344 D2b); `None` = an encoded path
    /// (the control plane tells P1/P2/P3).
    pub path: Option<String>,
    /// The output's passthrough state (`None`: no candidate, not eligible).
    pub passthrough: Option<PassthroughView>,
    /// The encoder settings of the output's landed live reset (#342 B3):
    /// part of the encoder-sharing identity a later take opens at (#308
    /// §12.8 rule 1). `None` (no reset) costs nothing to publish.
    pub reset: Option<ReformatSettings>,
}

impl OutputRouteView {
    /// Fabric needs an upstream only after the audio transition settles.
    pub(crate) fn fabric_audio(&self) -> &str {
        if self.audio_settled {
            &self.audio
        } else {
            "transition"
        }
    }
}

/// Wait-free routing state, written by the consumer only on change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutingSnapshot {
    /// Per output, by index.
    pub outputs: Vec<OutputRouteView>,
    /// Clock ticks the aux thread could not take.
    pub dropped_aux_ticks: u64,
    /// Live-opened encoders running (including lingering ones).
    pub dynamic_encoders_live: usize,
    /// Opens admitted and not yet arrived.
    pub opens_in_flight: usize,
    /// Outcomes dropped because nobody read them.
    pub dropped_outcomes: u64,
    /// Workers dropped unjoined because the reaper queue was full.
    pub reaper_overflow: u64,
    /// Live-opened encoders closed because their worker ended (panic, error)
    /// or produced nothing for [`WEDGED_ENCODER_TICKS`] offered ticks.
    pub dead_encoders: u64,
    /// Live-opened workers' events dropped because the consumer queue was
    /// full (the key then fails alone) or the key was already closed.
    pub dropped_live_events: u64,
    /// Applied moves whose cut RAP carried different parameter sets than the
    /// output's previous feed (each reported a discontinuity to that output).
    pub parameter_set_changes: u64,
    /// Video encoder keys the dispatcher has ever registered (base + live).
    pub video_keys: usize,
    /// Clock ticks handed to the aux thread (0 while nothing is routed).
    pub aux_ticks_sent: u64,
    /// Per-output private encoded audio buses running (+1 audio encode
    /// each, CPU).
    pub audio_buses_live: usize,
    /// Routed-audio counters (opened, failed, refused, faded back).
    pub audio: crate::routing_audio::AudioRoutingCounters,
    /// Live-opened encoder keys as `(feed name, settings index)`, sorted,
    /// lingering ones included and failed ones excluded: a take onto one of
    /// these reuses it (+0 encoders). The feed name is the bus name for the
    /// canvas format and `bus@WxH/mode/anchor` for an output format (#342):
    /// a different format is a different key (+1).
    pub live_keys: Vec<(String, usize)>,
    /// Start-up (boot) takes still inside their retry window (#329).
    pub boot_takes_pending: usize,
    /// Start-up takes given up: the output stayed on Program.
    pub boot_takes_given_up: u64,
    /// Pending dispatcher moves the router could not cancel by re-asserting
    /// the output's key (it was already failed/retired); the move was
    /// cancelled directly instead (#330 item 4).
    pub move_cancel_failures: u64,
    /// Routed layouts composing now (`aux:<id>` buses in use).
    pub aux_canvases: Vec<String>,
    // Includes zero-cost writers: an edit can add a first tap to a live bus.
    history_writers: Vec<(String, usize)>,
    drained_edits: u64,
    /// The aux thread composes every second tick because Program is late
    /// (ADR-0108 §7 back-off).
    pub aux_halved: bool,
    /// Atomic multi-crosspoint sets in flight (#308).
    pub sets_pending: usize,
    /// Sets whose mixer half committed but whose output members were then
    /// refused (an encoder died after the commit, §12.8 residual fault).
    pub set_partial: u64,
    /// Passthrough (P0) keys and their counters (#344 D2b): keys live, AUs,
    /// repeats, drift drops, stalls, slate ticks, bridges. A passthrough key
    /// is never an encoder session (not in `dynamic_encoders_live`).
    pub passthrough: PassthroughCounters,
    /// Encoder sessions charged per principal (live keys, opens in flight
    /// and set reservations), sorted by principal; principals holding none
    /// are absent. Attribution for the readback, not an admit gate
    /// (ADR-0122): a caller is not refused because of this count.
    /// Shared with the router's cache: republished without a copy while
    /// holdings are unchanged.
    pub principals_held: Arc<Vec<(String, usize)>>,
}

/// The control-plane handle (clone freely).
///
/// Trust boundary: `OutputTake::principal` is trusted exactly as given — it
/// is the identity encoder capacity is charged to and attributed to. The
/// control plane must pass the authenticated key id only (never a
/// client-supplied string) and must have authorized the take (§10) before
/// calling [`Self::try_take`]. Both strings are length-bounded here.
#[derive(Clone)]
pub struct OutputRoutingHandle {
    pub(crate) run_id: u64,
    /// Run-local physical slots held through codec destruction. Absent for
    /// embedders supplying their own encoder factory without a slot meter.
    physical_encoders: Option<Arc<std::sync::atomic::AtomicUsize>>,
    #[cfg(test)]
    pub(crate) audio_tap: crate::routing_audio::AudioTapCell,
    /// The active aux feeds (tests read their slots' counters).
    #[cfg(test)]
    // reason: only the overlay-gated layout-bake pipeline tests read it.
    #[cfg_attr(not(feature = "overlay"), allow(dead_code))]
    pub(crate) aux_feeds: AuxFeeds,
    /// One past the last tick the router ran (test observation, #461: the
    /// pipeline tests pace their synthetic clock on it).
    #[cfg(test)]
    pub(crate) ticked: Arc<AtomicU64>,
    /// The largest backlog (items accepted, not yet encoded) of any live
    /// worker at the router's last tick (test observation, #461).
    #[cfg(test)]
    pub(crate) worker_lag: Arc<AtomicU64>,
    takes: SyncSender<RouterMsg>,
    reformats: SyncSender<Reformat>,
    returns: SyncSender<formatted_return::Command>,
    layout_changes: LayoutInbox,
    formatted_history: Arc<PictureBudget>,
    snapshot: Arc<SwapCell<Arc<RoutingSnapshot>>>,
    outcomes: Arc<Mutex<Option<Receiver<TakeOutcome>>>>,
    outputs: Arc<[RunOutput]>,
    has_preview: bool,
    /// The Clean / DSK admission point (ADR-0113, K2a; K4 review H3): while
    /// a DSK is defined or being defined Program carries DSK pixels, so
    /// Clean is refused until pre-DSK Clean lands (K2b). Shared with the
    /// switcher (a K4 `keyer_set` defines a DSK at run time).
    clean_gate: Arc<CleanDskGate>,
    /// What the plan needs to tell an identity picture (P2) from a convert
    /// (P3), #342 B2: the run's store lookup and its canvas. `None` until
    /// [`OutputRoutingHandle::with_pictures`].
    pictures: Option<PlanPictures>,
    max_aux_canvases: usize,
    /// Per output: its passthrough eligibility (#344 D2b), the plan's half
    /// of the one shared predicate.
    passthrough: Arc<[PassEligibility]>,
    /// The source traits lookup the plan's static match reads (#344 D2b).
    pass_traits: Option<TraitsLookup>,
    /// Per output: a live format reset landed, so P0 is off for it (review
    /// R1-M-3; shared with the router).
    pass_reset: Arc<[AtomicBool]>,
    /// The run's subtitle slots and their admission (slice F #345 F2).
    sub: HandleSubtitles,
}

/// A run handle's subtitle state (slice F #345 part F2).
#[derive(Clone)]
struct HandleSubtitles {
    /// The run's subtitle slots (slice F #345 part F2): per output config id,
    /// its route table, which the patch API re-points live. `None` once the
    /// run ended ([`OutputRoutingHandle::end_subtitles`], review INV-1): a
    /// re-point and the run's end are linearized by this control-plane
    /// mutex (the sampler never takes it; it holds its own tables).
    tables: Arc<Mutex<Option<SubtitleTables>>>,
    /// The run's subtitle admission state ([`SUBTITLES_LIVE`],
    /// [`SUBTITLES_WRITING`], [`SUBTITLES_ENDED`]): the bake consumer ends it
    /// wait-free (one atomic swap, never the mutex) when it exits for any
    /// reason (review INV2-1); a re-point is admitted by ONE compare-exchange
    /// from live (review INV3-1), never rolled back.
    state: Arc<std::sync::atomic::AtomicU8>,
    /// The last output tick the subtitle sampler completed (0 before any).
    tick: Arc<std::sync::atomic::AtomicU64>,
    /// Every table the run had, kept for tests after the gate is cleared.
    #[cfg(test)]
    test_tables: Arc<Mutex<SubtitleTables>>,
    /// Test seam: called at each [`RepointStage`] of a re-point.
    #[cfg(test)]
    hook: Arc<Mutex<Option<RepointHook>>>,
}

/// A test hook on a re-point's stages.
#[cfg(test)]
type RepointHook = Box<dyn Fn(RepointStage) + Send + Sync>;

/// Where a re-point is (test seam, review INV3-1).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepointStage {
    /// Past the admission point, nothing published yet.
    Admitted,
    /// The table is published (or the lookup refused it).
    Published,
}

#[cfg(test)]
impl HandleSubtitles {
    fn hook(&self, stage: RepointStage) {
        if let Some(hook) = self
            .hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            hook(stage);
        }
    }
}

impl Default for HandleSubtitles {
    fn default() -> Self {
        Self {
            tables: Arc::new(Mutex::new(Some(Arc::from(Vec::new())))),
            state: Arc::new(std::sync::atomic::AtomicU8::new(SUBTITLES_LIVE)),
            #[cfg(test)]
            test_tables: Arc::new(Mutex::new(Arc::from(Vec::new()))),
            #[cfg(test)]
            hook: Arc::default(),
            tick: Arc::default(),
        }
    }
}

/// Subtitle admission open: no re-point in progress.
const SUBTITLES_LIVE: u8 = 0;
/// A control-plane re-point was admitted and is publishing.
const SUBTITLES_WRITING: u8 = 1;
/// The run's subtitle routing ended (consumer exit or teardown).
const SUBTITLES_ENDED: u8 = 2;

/// What the plan reads to tell an identity picture (P2) from a convert
/// (P3), #342 B2: the run's store lookup, its canvas and the M/E's PVW
/// source id (all wait-free).
#[derive(Clone)]
pub struct PlanPictures {
    /// Source id → its tile store.
    pub stores: StoreLookup,
    /// The canvas the aux pictures match.
    pub canvas: crate::routing_aux::AuxCanvas,
    /// The PVW source id, when the run has an M/E.
    pub preview_selection: Option<Arc<SwapCell<Option<Arc<str>>>>>,
}

/// One routable position of the run (the router's output index).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    /// The output's config id (`None` for an internal sink, e.g. the
    /// `program.ts` anchor).
    pub id: Option<String>,
    /// The base (Program) encoder settings index (names its codec settings
    /// AND its base format, #342).
    pub settings: usize,
    /// The format a routed source/PVW is composed at for this output (#342;
    /// `None` = the canvas with the default fit).
    pub feed_format: Option<AuxFormat>,
    /// The format of the output's base key, which Program and Clean are
    /// converted to (#342; `None` = canvas-sized: the zero-copy picture).
    pub base_format: Option<AuxFormat>,
    /// Whether slice 1 can cut this output cleanly (its encoder family has
    /// the parameter-set RAP check; VAAPI/VideoToolbox do not, §4.2).
    pub routable: bool,
    /// Whether the output's binding has a program-audio slot, the slot a
    /// routed audio feed rides (§5.5). `false`: audio takes are refused.
    pub program_audio: bool,
    /// The declared transport's discrete-audio delivery and capacity.
    pub audio_capability: multiview_config::OutputAudioCapability,
    /// The concrete video encoder name of the output's base key (#342 B3: a
    /// live format reset keeps it; a codec change is restart-required).
    pub codec_name: String,
}

impl std::fmt::Debug for OutputRoutingHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutputRoutingHandle")
            .finish_non_exhaustive()
    }
}

impl OutputRoutingHandle {
    pub(crate) fn with_physical_encoders(
        mut self,
        physical: Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        self.physical_encoders = Some(physical);
        self
    }

    /// The logical and physical limits both apply. A live worker normally
    /// occupies both, so remaining capacity is the lesser of the two free
    /// counts, not the limit minus their sum. Sample at read time: teardown
    /// can complete without another tick. The opener still decides races.
    pub(crate) fn sessions_in_use(&self, snapshot: &RoutingSnapshot) -> usize {
        let logical = snapshot
            .dynamic_encoders_live
            .saturating_add(snapshot.opens_in_flight);
        let physical = self.physical_encoders.as_ref().map_or(0, |slots| {
            // A failed open drops its slot on the open thread. The count is
            // the live physical workers, not a compiled encoder cap (ADR-0122).
            slots.load(std::sync::atomic::Ordering::Acquire)
        });
        logical.max(physical)
    }

    /// Enqueue a take without waiting.
    ///
    /// # Errors
    /// [`TakeBusy`] when the mailbox is full or the run ended, or an id is
    /// longer than [`MAX_TAKE_ID_BYTES`].
    pub fn try_take(&self, take: OutputTake) -> Result<(), TakeBusy> {
        if take.principal.len() > MAX_TAKE_ID_BYTES
            || take.operation_id.len() > MAX_TAKE_ID_BYTES
            || take.operation_id.starts_with(CELL_REFRESH)
        {
            return Err(TakeBusy);
        }
        self.takes
            .try_send(RouterMsg::Take(take))
            .map_err(|_| TakeBusy)
    }

    /// Enqueue an atomic multi-crosspoint set without waiting (§12.8, #308):
    /// the same bounded mailbox as [`Self::try_take`] (one slot per set).
    /// Every member carries the set's `operation_id` and `principal`: the
    /// members' own (unchecked) id strings are dropped here, before the
    /// enqueue, so the mailbox never retains them (review B-3).
    ///
    /// # Errors
    /// [`TakeBusy`] when the mailbox is full or the run ended, an id is too
    /// long, or the set has no or more than [`MAX_SET_MEMBERS`] members.
    pub fn try_take_set(&self, mut set: TakeSet) -> Result<(), TakeBusy> {
        if set.principal.len() > MAX_TAKE_ID_BYTES
            || set.operation_id.starts_with(CELL_REFRESH)
            || set.operation_id.len() > MAX_TAKE_ID_BYTES
            || set.members.is_empty()
            || set.members.len() > MAX_SET_MEMBERS
        {
            return Err(TakeBusy);
        }
        for m in &mut set.members {
            // Replaced (old storage freed); the router stamps the set's ids.
            m.operation_id = String::new();
            m.principal = String::new();
        }
        self.takes
            .try_send(RouterMsg::Set(set))
            .map_err(|_| TakeBusy)
    }

    /// Enqueue a live format reset without waiting (#342 B3).
    ///
    /// # Errors
    /// [`TakeBusy`] when the mailbox is full or the run ended, or an id is
    /// longer than [`MAX_TAKE_ID_BYTES`].
    pub fn try_reformat(&self, reformat: Reformat) -> Result<(), TakeBusy> {
        if reformat.principal.len() > MAX_TAKE_ID_BYTES
            || reformat.operation_id.len() > MAX_TAKE_ID_BYTES
        {
            return Err(TakeBusy);
        }
        self.reformats.try_send(reformat).map_err(|_| TakeBusy)
    }

    /// Tell the router a stored layout changed. Coalesced per id (the
    /// newest revision wins) and bounded; never waits on the router.
    ///
    /// # Errors
    /// [`TakeBusy`] when the id is longer than [`MAX_TAKE_ID_BYTES`].
    pub fn try_layout_change(&self, change: LayoutChange) -> Result<(), TakeBusy> {
        if change.id().len() > MAX_TAKE_ID_BYTES {
            return Err(TakeBusy);
        }
        // Changes for layouts composing now are never evicted.
        let keep: Vec<String> = self
            .snapshot
            .load()
            .aux_canvases
            .iter()
            .filter_map(|bus| bus.strip_prefix("aux:").map(str::to_owned))
            .collect();
        let mut inbox = self
            .layout_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(evicted) = remember(&mut inbox.changes, change, LAYOUT_INBOX, &keep) {
            inbox.forgotten = inbox.forgotten.max(evicted);
        }
        Ok(())
    }

    /// Compare against the same peak writers as clock admission, including
    /// submitted edits not yet drained. Do not count on reductions until the
    /// clock publishes them. A competing take can still win after preflight.
    pub(crate) fn history_edit_fits(&self, id: &str, bytes: usize) -> bool {
        self.history_preflight(&[(id, bytes)], false)
    }

    pub(crate) fn history_take_fits(&self, requests: &[(&str, usize)]) -> bool {
        self.history_preflight(requests, true)
    }

    fn history_preflight(&self, requests: &[(&str, usize)], taking: bool) -> bool {
        let inbox = self
            .layout_changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = self.snapshot.load();
        Self::history_peak_fits(
            &inbox,
            &snapshot,
            requests,
            taking,
            &self.formatted_history,
            0,
        )
    }

    fn history_peak_fits(
        inbox: &InboxState,
        snapshot: &RoutingSnapshot,
        requests: &[(&str, usize)],
        taking: bool,
        formatted: &PictureBudget,
        additional: usize,
    ) -> bool {
        if snapshot.drained_edits != inbox.drained {
            return false;
        }
        let mut writers = std::collections::BTreeMap::new();
        for (name, cost) in &snapshot.history_writers {
            let entry = writers.entry(name.as_str()).or_insert(0usize);
            *entry = (*entry).max(*cost);
        }
        for &(id, bytes) in requests {
            if !taking && !writers.contains_key(id) {
                return true;
            }
            let current = writers.entry(id).or_insert(0);
            *current = (*current).max(bytes);
        }
        for (name, cost) in &mut writers {
            if let Some(LayoutChange::Edited(layout) | LayoutChange::WithCells(layout, _)) =
                inbox.changes.get(*name)
            {
                *cost = (*cost).max(layout.history_bytes());
            }
        }
        history_within_budget(writers.values().copied().chain([additional]), formatted)
    }

    /// The layouts on air or pending on any output (`aux:<id>` ids), from the
    /// latest snapshot.
    #[must_use]
    pub fn routed_layouts(&self) -> Vec<String> {
        self.snapshot.load().aux_canvases.clone()
    }

    /// The latest routing snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Arc<RoutingSnapshot> {
        self.snapshot.load()
    }

    /// The outcome stream; `Some` exactly once (one consumer).
    #[must_use]
    pub fn outcomes(&self) -> Option<Receiver<TakeOutcome>> {
        self.outcomes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Attach the run's output map (router index → config id, settings).
    #[must_use]
    pub fn with_outputs(mut self, outputs: Vec<RunOutput>) -> Self {
        self.outputs = outputs.into();
        self
    }

    /// Attach the run's store lookup and canvas (#342 B2: the plan's P2/P3
    /// identity check reads a source's newest tile, wait-free).
    #[must_use]
    pub fn with_pictures(mut self, pictures: PlanPictures) -> Self {
        self.pictures = Some(pictures);
        self
    }

    /// Mark the run as defining a downstream keyer (ADR-0113, K2a): a take
    /// to Clean is then refused (`clean-unavailable-with-dsk`). Never clears
    /// the mark (a `false` is a no-op).
    #[must_use]
    pub fn with_dsk_defined(self, defined: bool) -> Self {
        if defined {
            self.clean_gate.set_defined();
        }
        self
    }

    /// Share the switcher's Clean / DSK gate (K4 review H3), keeping a DSK
    /// already marked defined on this handle.
    #[must_use]
    pub fn with_clean_gate(mut self, gate: Arc<CleanDskGate>) -> Self {
        if self.clean_gate.defined() {
            gate.set_defined();
        }
        self.clean_gate = gate;
        self
    }

    /// Whether a new Clean take is refused now: a downstream keyer is
    /// defined or being defined (advisory; the router admits through the
    /// gate itself).
    #[must_use]
    pub fn dsk_defined(&self) -> bool {
        self.clean_gate.clean_refused()
    }

    /// Attach the run's subtitle route tables (per output config id) and the
    /// sampler's tick cell (slice F #345 part F2).
    #[must_use]
    pub fn with_subtitles(
        mut self,
        tables: Vec<(String, crate::subtitle_slots::SubtitleRoutes)>,
        tick: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        let tables: SubtitleTables = tables.into();
        #[cfg(test)]
        {
            self.sub.test_tables = Arc::new(Mutex::new(Arc::clone(&tables)));
        }
        self.sub.tables = Arc::new(Mutex::new(Some(tables)));
        self.sub.tick = tick;
        self
    }

    fn subtitle_gate(&self) -> std::sync::MutexGuard<'_, Option<SubtitleTables>> {
        self.sub
            .tables
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Re-point subtitle slots of the output whose config id is `output`
    /// (part F2), under the run's subtitle gate.
    ///
    /// ONE linearization point decides admission (review INV3-1): the
    /// compare-exchange of the admission state from live to writing. A run
    /// already ended (consumer exited, teardown started, or replaced) fails
    /// it and is refused [`SubtitleRepoint::Ended`] BEFORE any output lookup
    /// (review COR3-1), and nothing is published. Once it succeeds the take
    /// is admitted and its table is published; there is no rollback. A
    /// consumer that exits after the admission may or may not have sampled
    /// it, which the contract allows (an applied take may never be sampled
    /// when the run ends first); it is applied and persisted either way. The
    /// consumer never waits: its exit is one atomic swap.
    ///
    /// `Ok(tick)` is a completed-tick LOWER BOUND observed before the swap:
    /// the sampler had completed tick `tick` (or, when `0`, possibly no tick
    /// yet) before the table was replaced. `Ok` means the table was swapped,
    /// nothing more: a sample already in flight finishes on the old table,
    /// and the first table read that STARTS after the swap sees the new
    /// route unless a later re-point supersedes it first (then this one is
    /// never sampled) or the run ends first (review COR2-1/INV2-2).
    ///
    /// # Errors
    /// [`SubtitleRepoint`] when nothing was changed.
    pub fn repoint_subtitles(
        &self,
        output: &str,
        slots: &[(usize, Option<String>)],
    ) -> Result<u64, SubtitleRepoint> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let gate = self.subtitle_gate();
        let tables = gate.as_ref().ok_or(SubtitleRepoint::Ended)?;
        // The linearization point: admitted, or ended (nothing published).
        self.sub
            .state
            .compare_exchange(SUBTITLES_LIVE, SUBTITLES_WRITING, AcqRel, Acquire)
            .map_err(|_| SubtitleRepoint::Ended)?;
        #[cfg(test)]
        self.sub.hook(RepointStage::Admitted);
        let published = tables
            .iter()
            .find(|(id, _)| id == output)
            .map(|(_, routes)| routes)
            .ok_or(SubtitleRepoint::NotInRun)
            .and_then(|routes| {
                let tick = self.sub.tick.load(Acquire);
                crate::subtitle_slots::repoint(routes, slots)
                    .map(|()| tick)
                    .map_err(|_| SubtitleRepoint::NotInRun)
            });
        #[cfg(test)]
        self.sub.hook(RepointStage::Published);
        // Back to live, unless the consumer ended the run meanwhile (then it
        // stays ended; the admitted take keeps its answer).
        let _ = self
            .sub
            .state
            .compare_exchange(SUBTITLES_WRITING, SUBTITLES_LIVE, AcqRel, Acquire);
        published
    }

    /// Test seam: run `hook` at each stage of a re-point (review INV3-1).
    #[cfg(test)]
    pub(crate) fn set_repoint_hook(&self, hook: Box<dyn Fn(RepointStage) + Send + Sync>) {
        *self
            .sub
            .hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    /// The live subtitle route table of `output`, `None` when the run does
    /// not sample it or has ended.
    #[must_use]
    pub fn subtitle_table(&self, output: &str) -> Option<Vec<Option<String>>> {
        let gate = self.subtitle_gate();
        if !self.subtitles_live() {
            return None;
        }
        gate.as_ref()?
            .iter()
            .find(|(id, _)| id == output)
            .map(|(_, routes)| routes.load().to_vec())
    }

    /// End the run's subtitle routing (its teardown): later re-points are
    /// refused and the live readback is gone. Idempotent.
    pub fn end_subtitles(&self) {
        let mut gate = self.subtitle_gate();
        self.sub
            .state
            .store(SUBTITLES_ENDED, std::sync::atomic::Ordering::Release);
        *gate = None;
    }

    /// Whether the run's subtitle routing is still live (not ended).
    #[must_use]
    pub fn subtitles_live(&self) -> bool {
        self.sub.state.load(std::sync::atomic::Ordering::Acquire) != SUBTITLES_ENDED
    }

    /// The route table of `output` itself, even after the run ended (tests
    /// check an ended run's table is left unchanged).
    #[cfg(test)]
    pub(crate) fn subtitle_routes_for_test(
        &self,
        output: &str,
    ) -> Option<crate::subtitle_slots::SubtitleRoutes> {
        self.sub
            .test_tables
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(id, _)| id == output)
            .map(|(_, routes)| Arc::clone(routes))
    }

    /// The wait-free end the bake consumer holds (review INV2-1).
    #[must_use]
    pub fn subtitle_consumer_exit(&self) -> SubtitleConsumerExit {
        SubtitleConsumerExit(Arc::clone(&self.sub.state))
    }

    /// The run's store lookup and canvas, when attached.
    #[must_use]
    pub fn pictures(&self) -> Option<&PlanPictures> {
        self.pictures.as_ref()
    }

    /// The run's output map, by router index.
    #[must_use]
    pub fn outputs(&self) -> &[RunOutput] {
        &self.outputs
    }

    /// Output `index`'s passthrough eligibility (#344 D2b).
    #[must_use]
    pub fn passthrough(&self, index: usize) -> &PassEligibility {
        if self
            .pass_reset
            .get(index)
            .is_some_and(|r| r.load(Ordering::Acquire))
        {
            return &PassEligibility::NotSupported;
        }
        self.passthrough
            .get(index)
            .unwrap_or(&PassEligibility::NotSupported)
    }

    /// The static half of the passthrough predicate for `source` onto
    /// output `index` (#344 D2b; wait-free): the router runs the same
    /// [`static_verdict`] before it opens a candidate.
    ///
    /// # Errors
    /// The first miss as its readback string.
    pub fn passthrough_static(&self, index: usize, source: &str) -> Result<(), &'static str> {
        static_verdict(
            self.passthrough(index),
            self.pass_traits.as_ref().and_then(|t| t(source)),
        )
    }

    /// Whether the run has an M/E (Preview is routable).
    #[must_use]
    pub const fn has_preview(&self) -> bool {
        self.has_preview
    }

    /// The run's `routing.max_aux_canvases` (the plan's admission bound).
    #[must_use]
    pub const fn max_aux_canvases(&self) -> usize {
        self.max_aux_canvases
    }

    /// The router index of the output whose config id is `id`.
    #[must_use]
    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.outputs
            .iter()
            .position(|o| o.id.as_deref() == Some(id))
    }
}

/// A run's subtitle route tables, per output config id (part F2).
pub type SubtitleTables = Arc<[(String, crate::subtitle_slots::SubtitleRoutes)]>;

/// Why [`OutputRoutingHandle::repoint_subtitles`] changed nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleRepoint {
    /// The run ended (or was replaced).
    Ended,
    /// The run does not sample this output, or the slot is beyond its table.
    NotInRun,
}

/// Held by the bake consumer for its whole life: dropped when it exits, for
/// any reason, it ends subtitle admission with one atomic swap (no lock, no
/// wait: the consumer never blocks on the control plane; review INV2-1).
pub struct SubtitleConsumerExit(Arc<std::sync::atomic::AtomicU8>);

impl Drop for SubtitleConsumerExit {
    fn drop(&mut self) {
        self.0
            .swap(SUBTITLES_ENDED, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Ends a run's subtitle routing when dropped (the run's teardown, on every
/// exit path; review INV-1). Teardown also ends it explicitly as soon as
/// the clock returns (review INV2-1).
pub struct SubtitleRunEnd(pub Arc<OutputRoutingHandle>);

impl Drop for SubtitleRunEnd {
    fn drop(&mut self) {
        self.0.end_subtitles();
    }
}

/// Where a run publishes its [`OutputRoutingHandle`] for the control plane.
pub type OutputRoutingSlot = Arc<SwapCell<Option<Arc<OutputRoutingHandle>>>>;

/// An empty [`OutputRoutingSlot`].
#[must_use]
pub fn output_routing_slot() -> OutputRoutingSlot {
    Arc::new(SwapCell::empty())
}

/// A live-openable encoder: the worker contract plus the live-open seams.
pub trait LiveEncoder: VideoEncodeWorker {
    /// Optional post-conversion input observation. Packet passthrough has none.
    fn formatted_tap(&self) -> FormattedTap {
        FormattedTap::default()
    }
    /// Accept `t0` as the first tick, as a keyframe (`starting_at`).
    fn start_at(&mut self, t0: u64);
    /// The opened encoder's time base (must be 1/cadence).
    fn time_base(&self) -> Rational;
    /// The self-contained-RAP predicate for this encoder's packets.
    fn move_gate(&self) -> MoveGate;
    /// The in-band parameter-set extractor for this encoder's RAPs (compared
    /// at a move; `None` = not compared, a plain splice).
    fn parameter_sets(&self) -> Option<ParameterSets> {
        None
    }
    /// The opened encoder's video stream parameters (#342 B3 review V2): a
    /// live format reset hands them to the reset output's muxer.
    fn stream_params(&self) -> Option<multiview_ffmpeg::StreamCodecParameters> {
        None
    }
}

/// Why an encoder open on the `routing-open` thread failed.
///
/// [`OpenError::GpuFull`] is the only failure the clock maps to a capacity
/// refusal (ADR-0122). A missing codec, a lost device, or a panicking open
/// stays [`OpenError::Failed`] and the take is `encoder-not-ready`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    /// The GPU encoder check refused: no free encoder on the sampled card.
    GpuFull,
    /// The open failed for a reason that is not a full GPU encoder.
    Failed(String),
}

impl OpenError {
    /// The operator sentence for a GPU encoder that has no free session.
    /// The same words as [`multiview_control::output_routing::GPU_ENCODER_FULL`].
    pub const GPU_FULL: &'static str = multiview_control::output_routing::GPU_ENCODER_FULL;

    /// An NVENC open that the driver refused for lack of a session.
    ///
    /// `FFmpeg` maps `NV_ENC_ERR_OUT_OF_MEMORY` to `Cannot allocate memory` and
    /// `NV_ENC_ERR_NO_ENCODE_DEVICE` to `Generic error in an external library`.
    /// `OpenError::classify` matches those two strings.
    /// Those two strings are the driver's own refusal. A missing codec, a lost
    /// device, or a bad setting does not contain them, so it stays a failed
    /// open. The NVML session ceiling is not used: current drivers report none.
    #[must_use]
    pub fn classify(reason: &str) -> Self {
        if reason.contains("Cannot allocate memory")
            || reason.contains("Generic error in an external library")
        {
            Self::GpuFull
        } else {
            Self::Failed(reason.to_owned())
        }
    }
}

impl From<String> for OpenError {
    fn from(reason: String) -> Self {
        Self::classify(&reason)
    }
}

impl From<&str> for OpenError {
    fn from(reason: &str) -> Self {
        Self::classify(reason)
    }
}

/// Opens one encoder for a rendition settings index, on the opener thread.
pub type OpenFn = Box<dyn FnMut(usize) -> Result<Box<dyn LiveEncoder>, OpenError> + Send>;

/// An opener that also learns the bus (#342): a Program/Clean key at a
/// non-canvas format converts on its own worker.
pub type BusOpenFn =
    Box<dyn FnMut(usize, &PictureBus) -> Result<Box<dyn LiveEncoder>, OpenError> + Send>;

/// An opener for a live format reset's ad-hoc settings (#342 B3), run on
/// the same `routing-open` thread. Absent: every reformat is refused
/// `restart-required`.
pub type ReformatOpenFn = Box<
    dyn FnMut(&ReformatSettings, &PictureBus) -> Result<Box<dyn LiveEncoder>, OpenError> + Send,
>;

/// Resolve a source id to its store (wait-free, sees runtime-added sources).
pub type StoreLookup = crate::routing_aux::StoreLookup;

/// A worker wrapper that forces a keyframe at the first item at or after the
/// requested tick. Base workers use it unchanged when never requested.
pub struct ForceAt {
    inner: Box<dyn VideoEncodeWorker>,
    force_at: Arc<AtomicU64>,
}

impl ForceAt {
    /// Wrap `inner`, returning the request cell.
    #[must_use]
    pub fn new(inner: Box<dyn VideoEncodeWorker>) -> (Self, Arc<AtomicU64>) {
        let force_at = force_cell();
        (Self::with_cell(inner, Arc::clone(&force_at)), force_at)
    }

    /// Wrap `inner` around an existing request cell (from [`force_cell`]).
    #[must_use]
    pub fn with_cell(inner: Box<dyn VideoEncodeWorker>, force_at: Arc<AtomicU64>) -> Self {
        Self { inner, force_at }
    }
}

/// A fresh, unset forced-IDR request cell.
#[must_use]
pub fn force_cell() -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(NO_FORCE))
}

fn take_force(cell: &AtomicU64, tick: u64) -> bool {
    let at = cell.load(Ordering::Acquire);
    at != NO_FORCE
        && tick >= at
        && cell
            .compare_exchange(at, NO_FORCE, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

impl VideoEncodeWorker for ForceAt {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        if take_force(&self.force_at, item.tick) {
            self.inner.force_keyframe();
        }
        self.inner.encode(item)
    }
    fn reorder_bound(&self) -> ReorderBound {
        self.inner.reorder_bound()
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.inner.finish()
    }
    fn force_keyframe(&mut self) {
        self.inner.force_keyframe();
    }
}

/// Live-opened worker: forced-IDR requests plus gap filling. A dropped offer
/// shows up as tick T+k after T; the missing ticks (at most
/// [`MAX_GAP_FILL_TICKS`]) are encoded from the last canvas so the encoder sees
/// consecutive ticks. A larger gap fails this key alone.
struct GapFill {
    inner: Box<dyn LiveEncoder>,
    force_at: Arc<AtomicU64>,
    next: Option<u64>,
    last: Option<Arc<Nv12Image>>,
}

impl VideoEncodeWorker for GapFill {
    fn encode(&mut self, item: BakedTick) -> Result<Vec<EncodedPacket>, PipelineError> {
        let mut out = Vec::new();
        if let Some(next) = self.next {
            if item.tick < next || item.tick - next > MAX_GAP_FILL_TICKS {
                return Err(PipelineError::Output {
                    kind: "routing-encode",
                    reason: format!("tick gap {next}..{}", item.tick),
                });
            }
            if let Some(last) = self.last.clone() {
                for tick in next..item.tick {
                    // The forced IDR belongs to the first ENCODED tick >= its
                    // tick, fill ticks included: a dropped offer for the
                    // forced tick must not push the keyframe past the rebind.
                    if take_force(&self.force_at, tick) {
                        self.inner.force_keyframe();
                    }
                    out.append(&mut self.inner.encode(BakedTick {
                        tick,
                        canvas: Arc::clone(&last),
                    })?);
                }
            }
        }
        if take_force(&self.force_at, item.tick) {
            self.inner.force_keyframe();
        }
        self.next = Some(item.tick.saturating_add(1));
        self.last = Some(Arc::clone(&item.canvas));
        out.append(&mut self.inner.encode(item)?);
        Ok(out)
    }
    fn reorder_bound(&self) -> ReorderBound {
        self.inner.reorder_bound()
    }
    fn finish(&mut self) -> Result<Vec<EncodedPacket>, PipelineError> {
        self.inner.finish()
    }
}

/// Static router configuration.
pub struct RouterConfig {
    /// Program cadence.
    pub cadence: Rational,
    /// Natural GOP in ticks (the base encoders' keyframe interval).
    pub gop: u32,
    /// Per output: its base (Program) key = its rendition settings index.
    pub base_keys: Vec<usize>,
    /// Per base key: the forced-IDR request cell of its worker.
    pub base_force: Vec<Arc<AtomicU64>>,
    /// Whether an M/E exists (Preview is routable).
    pub has_preview: bool,
    /// `routing.max_aux_canvases` (routed layouts composing at once).
    pub max_aux_canvases: usize,
    /// Per output: the format a routed source/PVW is composed at for it
    /// (#342; `None` or a missing entry = the canvas with the default fit).
    /// Program/Clean ignore it: their key's format is the output's base key
    /// (its settings index), converted on the key's worker by the opener.
    pub formats: Vec<Option<AuxFormat>>,
    /// The start-up take retry policy (#329).
    pub boot_retry: BootRetryPolicy,
    /// Per output: whether a live format reset may reach it (#342 B3, review
    /// M-1): HLS with TS segments only — its segment muxer is rebuilt with
    /// the new parameters and a bumped TS `tables_version` at the
    /// discontinuity. SRT/RIST (one session muxer) and every other kind are
    /// restart-pending (follow-up #380). Missing = `false`.
    pub live_reset: Vec<bool>,
    /// Per output: its passthrough (P0) eligibility (#344 D2b). Missing =
    /// not supported on its medium.
    pub passthrough: Vec<PassEligibility>,
    /// Per output: the output it follows (cast HEVC follower, design note
    /// `cast-hevc-rendition-design.md` F1/F3), `None` for a configured
    /// output. A follower is internal: never addressed by a take, it tracks
    /// its parent's bus at its own settings. Missing = `None`.
    pub follows: Vec<Option<usize>>,
}

/// The principal a follower's encoders are charged to (budgeted and capped
/// like any principal's).
pub const FOLLOWER_PRINCIPAL: &str = "cast-hevc";
/// Ticks between two alignment attempts of an unaligned follower.
pub const ALIGN_RETRY_TICKS: u64 = 300;
/// Operation ids of follower takes (never reported to a caller).
const FOLLOWER_OP: &str = "follower:";
const CELL_REFRESH: &str = "cell-refresh:";

/// How a refused start-up (boot) take is retried: re-issued at most once per
/// `retry_secs`, for at most `window_secs` after the run's first tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootRetryPolicy {
    /// Minimum seconds between two issues of one output's boot take.
    pub retry_secs: i64,
    /// The window after the first tick; then the output stays on Program.
    pub window_secs: i64,
}

impl Default for BootRetryPolicy {
    fn default() -> Self {
        Self {
            retry_secs: BOOT_RETRY_SECS,
            window_secs: BOOT_WINDOW_SECS,
        }
    }
}

/// One picture feed: a bus at an output format (`None` = the canvas).
pub type FeedKey = (PictureBus, Option<AuxFormat>);

/// Aux-side wiring the router drives.
pub struct AuxWiring {
    /// Active feeds the aux thread composes.
    pub feeds: AuxFeeds,
    /// The clock's aux-send gate.
    pub active: Arc<AtomicBool>,
    /// Raised when the aux thread failed or ended.
    pub failed: Arc<AtomicBool>,
    /// Clock ticks dropped toward the aux thread.
    pub dropped: Arc<AtomicU64>,
    /// Clock ticks handed to the aux thread.
    pub sent: Arc<AtomicU64>,
    /// Source stores.
    pub stores: StoreLookup,
    /// The PVW source id.
    pub preview_selection: Option<Arc<SwapCell<Option<Arc<str>>>>>,
    /// Raised while the aux cadence is halved (§7 back-off).
    pub halved: Arc<AtomicBool>,
    /// Aux sizing (§2.4): the cells of every composing layout, for the
    /// decoders (`None`: no decode follows them, e.g. tests).
    pub sizing: Option<crate::display_size::AuxSizingSlot>,
    /// Direct source routes (#469): each routed `src:<id>` feed's source at
    /// the size it is composed at, for the decoders (`None`: none follow).
    pub source_sizing: Option<crate::display_size::SourceSizingSlot>,
}

/// What the opener receives: the rendition settings index (which already
/// names (format, codec settings)) plus the picture bus, so a Program/Clean
/// key at a non-canvas format wraps its encoder in a `FormatConvert`.
pub struct OpenRequest {
    id: u64,
    /// The rendition settings index (= the output's base key).
    pub settings: usize,
    /// The bus the encoder is fed.
    pub bus: PictureBus,
    /// Ad-hoc settings of a live format reset (#342 B3): opened instead of
    /// the rendition at `settings`.
    pub reformat: Option<ReformatSettings>,
    /// A passthrough key's open (#344 D2b): opened by the passthrough
    /// opener instead of an encoder.
    pub passthrough: Option<PassRequest>,
}

struct OpenResult {
    id: u64,
    encoder: Result<Box<dyn LiveEncoder>, OpenError>,
    /// A passthrough key's status (its open only).
    status: Option<Arc<crate::passthrough_live::PassthroughStatus>>,
}

enum Reap {
    /// A worker whose input is already closed: it finishes on its own.
    Worker(ClosingWorker),
    Encoder(Box<dyn LiveEncoder>),
}

#[allow(clippy::struct_excessive_bools)]
// reason: each flag is an independent per-key health/ownership fact read on
// the consumer tick (seen, refused, degraded, reformat); a state enum would
// conflate orthogonal facts.
struct DynamicKey {
    formatted: FormattedTap,
    /// First accepted worker offer from the replacement layout slot. Holds
    /// and fills before this tick may still show the previous layout.
    layout_start: Option<Arc<AtomicU64>>,
    bus: PictureBus,
    format: Option<AuxFormat>,
    settings: usize,
    /// The ad-hoc settings this key was opened at (an output's landed
    /// reset, review M-2); `None` = the rendition at `settings`.
    reset: Option<ReformatSettings>,
    /// A live format reset's key (#342 B3): never shared with another
    /// output's take (its settings are the reset output's own); while
    /// pinned (that output's base key) it never lingers.
    reformat: bool,
    /// The output whose base key this is, once a reformat landed.
    pinned_for: Option<usize>,
    key: usize,
    worker: Option<RenditionWorker>,
    force_at: Arc<AtomicU64>,
    principal: String,
    linger_deadline: Option<u64>,
    lingering_since: u64,
    last_fed: Option<Arc<Nv12Image>>,
    last_aux_tick: Option<u64>,
    seen_event: bool,
    /// Set by the worker's event sink when it had to drop an event (the
    /// consumer's queue was full): the key's window stream has a hole, so
    /// the key fails alone at the next drain.
    lost: Arc<AtomicBool>,
    /// Router-unique id of this key's worker. Every event the worker sends is
    /// tagged with it, so a late event of a closed worker whose dispatcher
    /// slot was reused is dropped and counted, never applied to the new key.
    generation: u64,
    /// Consecutive ticks this key was offered a frame with no event from its
    /// worker since; reset by every event. `WEDGED_ENCODER_TICKS` = wedged.
    silent: u32,
    /// Consecutive offers to this key's worker refused (`Overloaded`); reset
    /// by an accepted offer. Counted per key, never per bus: a healthy
    /// sibling key on the same bus must not hide a starved one.
    /// `DEGRADED_AFTER_TICKS` marks its outputs degraded;
    /// `FALLBACK_AFTER_TICKS` closes the key (its outputs fall back).
    starved: u64,
    /// A substitution offer was refused this tick: the surviving tick's
    /// accepted offer must not reset `starved` (a key that refuses every
    /// substitution and accepts every survivor is still starved).
    refused_this_tick: bool,
    /// Whether the last published snapshot showed this key degraded.
    reported_degraded: bool,
}

struct PendingOpen {
    bus: PictureBus,
    format: Option<AuxFormat>,
    settings: usize,
    /// The ad-hoc settings opened (review M-2); `None` = the rendition.
    reset: Option<ReformatSettings>,
    /// Set for a live format reset's open (its key is that output's own).
    reformat: bool,
    principal: String,
    deadline: u64,
    waiter: Option<usize>,
    /// An on-demand picture bridge for this output's passthrough key
    /// (#344 D2b): registered with no take waiting.
    bridge_for: Option<usize>,
}

/// One message on the take mailbox.
enum RouterMsg {
    Take(OutputTake),
    Set(TakeSet),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for the feed to be fresh.
    Priming,
    /// Waiting for the live open `id`.
    Opening(u64),
    /// The live encoder `key` runs; waiting for its first dispatched window
    /// before requesting the move (the dispatcher refuses a move whose
    /// destination window is not complete when the base window closes).
    Warming { key: usize, deadline: u64 },
    /// A dispatcher move to `key` was requested.
    Moving(usize),
    /// An audio-only take's crossfade is scheduled; refused at `deadline`.
    AudioMoving { deadline: u64 },
    /// A member of an atomic set (#308) whose destination `key` is warm (or
    /// already on air): it waits for the set's adoption tick, never moving
    /// on its own.
    Ready { key: usize },
}

struct Pending {
    /// A post-commit cell edit belongs to this exact move. Discard it on
    /// cancellation; transfer it only when the dispatcher confirms adoption.
    refresh: Option<multiview_control::output_routing::CellBinding>,
    take: OutputTake,
    started: u64,
    phase: Phase,
    /// The atomic set this take is a member of (#308).
    group: Option<u64>,
}

struct OutputState {
    refresh: Option<multiview_control::output_routing::CellBinding>,
    bus: PictureBus,
    key: usize,
    /// The output's rendition settings index (review M-2): fixed for the
    /// run, never the base video key (a live reset moves the base key to a
    /// dynamic key while the settings index stays).
    settings: usize,
    /// The ad-hoc encoder settings of this output's landed live reset
    /// (#342 B3, review M-2): a later take opens (or reuses) a key at THESE
    /// settings, not the rendition's.
    reset: Option<ReformatSettings>,
    since: u64,
    pending: Option<Pending>,
    /// A live format reset in flight (at most one per output, #342 B3).
    reformat: Option<ReformatState>,
    /// The principal whose take patched the output's current feed (#344
    /// D2b: an on-demand picture bridge is charged to it).
    principal: Option<String>,
}

impl OutputState {
    fn land(&mut self, key: usize, at: u64, pending: Pending) -> (String, Option<PictureBus>) {
        let scheduled = pending.take.bus;
        // Grouped stays receive Applied for the audio fence too. That is
        // not a new on-air picture interval or a new video owner.
        if key != self.key || scheduled.as_ref().is_some_and(|bus| *bus != self.bus) {
            self.since = at;
        }
        if let Some(bus) = &scheduled {
            self.bus.clone_from(bus);
            self.refresh = pending.refresh;
            self.principal = Some(pending.take.principal);
        }
        self.key = key;
        (pending.take.operation_id, scheduled)
    }

    fn stage_cell_edit(&mut self, binding: &multiview_control::output_routing::CellBinding) {
        let eligible = |bus: &PictureBus| matches!(bus,PictureBus::Cell(old) if old.address==binding.address && old.revision<binding.revision);
        // The current and the moving cell may be different addresses in
        // the same layout. Keep both until we know which one survived.
        if eligible(&self.bus) {
            self.refresh = Some(binding.clone());
        }
        if let Some(pending) = &mut self.pending {
            if pending.take.bus.as_ref().is_some_and(eligible) {
                pending.refresh = Some(binding.clone());
            }
        }
    }

    fn cell_owners(&self) -> multiview_control::output_routing::CellOwners {
        let cell = |bus: &PictureBus| match bus {
            PictureBus::Cell(binding) => Some(binding.clone()),
            _ => None,
        };
        let layout = |bus: &PictureBus| match bus {
            PictureBus::Layout(l) if l.formatted_cell().is_none() => Some(
                multiview_control::output_routing::LayoutBody(Arc::clone(&l.body)),
            ),
            _ => None,
        };
        let pending = self
            .pending
            .as_ref()
            .map(|p| p.take.bus.as_ref().unwrap_or(&self.bus));
        multiview_control::output_routing::CellOwners {
            layout: layout(&self.bus),
            pending_layout: pending.and_then(layout),
            current: cell(&self.bus),
            pending: pending.and_then(cell),
        }
    }
}

/// One live format reset's progress.
struct ReformatState {
    req: Reformat,
    started: u64,
    phase: ReformatPhase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReformatPhase {
    /// Waiting for the open `id`.
    Opening(u64),
    /// The new key runs; waiting for its first window.
    Warming(usize),
    /// A forced dispatcher move to the new key was requested.
    Moving(usize),
}

/// A boot take being carried through its retry window (#329): one per output
/// at most, so the state is O(outputs).
struct BootRetry {
    take: OutputTake,
    /// The tick it was last issued (entered the take state machine).
    issued: u64,
    /// When refused: the tick it may be re-issued.
    due: Option<u64>,
}

#[derive(Default)]
struct BusHealth {
    /// Cleared after fanout. Cache misses as well as successful reads.
    sample: std::cell::OnceCell<Option<Arc<crate::routing_aux::AuxFrame>>>,
    /// Publication consumed by the bus, independent of joining encoder keys.
    last_publication: Option<u64>,
    held: u64,
    fallen: bool,
    /// Nobody shows or takes this feed (only lingering encoders read it), so
    /// the aux thread does not compose it: its holds are no fault (#745).
    idle: bool,
}

/// The per-run router (lives on the bake consumer).
#[allow(clippy::struct_excessive_bools)]
// reason: independent cached gates (dirty, clean/program feeds active,
// reformat opener present), each checked on its own hot path.
pub struct OutputRouter {
    cfg: RouterConfig,
    aux: AuxWiring,
    video_demand: Option<RouteVideoDemand>,
    audio_demand: Option<crate::routing_audio::RouteAudioDemand>,
    takes: Receiver<RouterMsg>,
    reformats: Receiver<Reformat>,
    returns: Receiver<formatted_return::Command>,
    active_returns: Vec<formatted_return::Command>,
    /// Whether this run has a reformat opener (else `restart-required`).
    can_reformat: bool,
    layout_changes: LayoutInbox,
    formatted_history: Arc<PictureBudget>,
    /// The latest known state of each layout seen (bounded): a take carrying
    /// an older body than a later edit or removal is refused.
    layout_states: HashMap<String, LayoutChange>,
    /// The newest revision `layout_states` forgot (0: none).
    layout_states_forgotten: u64,
    drained_edits: u64,
    /// Changes left in the inbox after this tick's budget, by id (at most
    /// [`LAYOUT_INBOX`]): a take older than one is refused too.
    layout_pending: HashMap<String, u64>,
    outcomes: SyncSender<TakeOutcome>,
    snapshot: Arc<SwapCell<Arc<RoutingSnapshot>>>,
    outputs: Vec<OutputState>,
    dynamic: Vec<DynamicKey>,
    opens: HashMap<u64, PendingOpen>,
    next_open: u64,
    open_tx: SyncSender<OpenRequest>,
    open_rx: Receiver<OpenResult>,
    reap_tx: SyncSender<Reap>,
    dyn_tx: SyncSender<(u64, DispatchEvent)>,
    dyn_rx: Receiver<(u64, DispatchEvent)>,
    next_generation: u64,
    feeds: HashMap<FeedKey, AuxFeed>,
    base_formatted: Vec<FormattedTap>,
    /// Whether a Clean feed is active (cached so `publish_clean` costs one
    /// bool load when nothing selects Clean).
    clean_active: bool,
    /// The shared Clean / DSK gate (the handle's; K4 review H3): a take to
    /// Clean is admitted only by taking a Clean reservation here, so it and
    /// a `keyer_set` defining a DSK can never both win.
    clean_gate: Arc<CleanDskGate>,
    /// Per output: the Clean reservation it holds while its bus is Clean or
    /// its pending take targets Clean (released by [`Self::reconcile_clean`]).
    clean_holds: Vec<Option<CleanReservation>>,
    /// Whether a Program picture feed is active (a dynamic key on Program:
    /// a reformatted output, #342 B3).
    program_active: bool,
    /// The last published `live_keys` (recomputed only while keys exist).
    live_keys: Vec<(String, usize)>,
    health: HashMap<FeedKey, BusHealth>,
    last_forced: HashMap<usize, u64>,
    dropped_outcomes: u64,
    reaper_overflow: u64,
    /// Live keys closed because their worker ended or wedged.
    dead_encoders: u64,
    /// Events dropped by live-opened workers' sinks (shared with them).
    dyn_dropped: Arc<AtomicU64>,
    parameter_set_changes: u64,
    move_cancel_failures: u64,
    video_keys: usize,
    /// Items handed to the reaper this run (0 = nothing to wait for at the end).
    reaped: u64,
    dirty: bool,
    /// The per-principal encoder holdings (live keys, opens in flight, set
    /// reservations) changed since [`Self::principals_held`] was last
    /// rebuilt: set wherever a key is created, adopted or retired, an open
    /// starts or ends, or a set's reservation changes. Snapshot publication
    /// (on the bake consumer) rebuilds only then (invariant #1: an
    /// unchanged tick allocates nothing for it).
    holdings_dirty: bool,
    /// The last rebuilt holdings, shared with the published snapshot.
    principals_held: Arc<Vec<(String, usize)>>,
    /// Holdings rebuilds (test observation).
    #[cfg(test)]
    holdings_rebuilds: u64,
    reaper: Option<std::thread::JoinHandle<()>>,
    /// Routed outputs' audio (`audio = follow`); `None` for a run without
    /// program audio.
    audio: Option<crate::routing_audio::RoutedAudio>,
    /// Per output: changes the engine made by itself (a video fallback, a
    /// stale move landing, an audio stage falling back). ADR-0114 decision
    /// 5.4: the cast labeller mints those in the engine's range.
    unrequested: Vec<u64>,
    /// Per output: why the latest of those happened (diagnostics only).
    unrequested_reason: Vec<UnrequestedReason>,
    /// Per output: takes the engine applied (an `Applied` outcome that is
    /// neither a follower's own nor a boot take) and the operation id of the
    /// latest. The cast labeller re-labels an engine-minted component when
    /// this moves, and only with what the control plane registered for
    /// exactly that operation, so a re-take of the feed on air restores
    /// clearance and nothing else can.
    requested: Vec<(u64, Arc<str>)>,
    #[cfg(test)]
    audio_tap: crate::routing_audio::AudioTapCell,
    /// Start-up (boot) takes (#329).
    boot: BootTakes,
    /// The run's first tick (the boot retry window's origin).
    first_tick: Option<u64>,
    /// Atomic multi-crosspoint sets (#308).
    sets: sets::SetState,
    /// Per follower output: the tick its next alignment attempt is due.
    follower_retry: HashMap<usize, u64>,
    /// Follower takes to process at this tick's drain (at most one per
    /// follower).
    follower_takes: Vec<OutputTake>,
    /// Mailbox messages drained (takes and sets), monotonic (test
    /// observation of the per-tick budget).
    #[cfg(test)]
    takes_drained: u64,
    /// Test seam: called after each drained mailbox message (a lockstep
    /// concurrent producer refills the mailbox from here).
    #[cfg(test)]
    drain_hook: Option<Box<dyn FnMut() + Send>>,
    /// Passthrough (P0) candidates and keys (#344 D2b).
    pass: passthrough::PassState,
    /// Shared with [`OutputRoutingHandle::ticked`].
    #[cfg(test)]
    ticked: Arc<AtomicU64>,
    /// Shared with [`OutputRoutingHandle::worker_lag`].
    #[cfg(test)]
    worker_lag: Arc<AtomicU64>,
}

/// The router's start-up (boot) take state, O(outputs).
#[derive(Default)]
struct BootTakes {
    /// Per output: its boot take while inside the retry window.
    slots: Vec<Option<BootRetry>>,
    /// Boot takes given up (refused for good, or the window ended).
    given_up: u64,
    /// The audio of given-up combined boot takes, re-issued alone on the
    /// next tick (at most one per output).
    audio_after: Vec<OutputTake>,
}

impl OutputRouter {
    /// Build the router, its handle, the opener and the reaper threads.
    ///
    /// # Errors
    /// The OS error if a helper thread cannot be spawned.
    pub fn new(
        cfg: RouterConfig,
        aux: AuxWiring,
        mut open: OpenFn,
    ) -> std::io::Result<(Self, OutputRoutingHandle)> {
        Self::new_with_bus(cfg, aux, Box::new(move |settings, _bus| open(settings)))
    }

    /// [`Self::new`] with an opener that also learns the fed bus (#342).
    ///
    /// # Errors
    /// The OS error if a helper thread cannot be spawned.
    #[allow(clippy::too_many_lines)]
    // reason: one constructor wiring three helper threads and every channel
    // of the router; splitting it would only scatter the wiring.
    pub fn new_with_bus(
        cfg: RouterConfig,
        aux: AuxWiring,
        open: BusOpenFn,
    ) -> std::io::Result<(Self, OutputRoutingHandle)> {
        Self::new_with_openers(cfg, aux, open, None)
    }

    /// [`Self::new_with_bus`] plus the opener of live format resets' ad-hoc
    /// settings (#342 B3; `None`: every reformat is `restart-required`).
    ///
    /// # Errors
    /// The OS error if a helper thread cannot be spawned.
    #[allow(clippy::too_many_lines)]
    pub fn new_with_openers(
        cfg: RouterConfig,
        aux: AuxWiring,
        open: BusOpenFn,
        reformat_open: Option<ReformatOpenFn>,
    ) -> std::io::Result<(Self, OutputRoutingHandle)> {
        Self::new_with_passthrough(cfg, aux, open, reformat_open, None)
    }

    /// [`Self::new_with_openers`] plus the passthrough key opener (#344 D2b;
    /// `None`: no output is ever put on P0). It runs on the same
    /// `routing-open` thread (the format slate is baked there).
    ///
    /// # Errors
    /// The OS error if a helper thread cannot be spawned.
    #[allow(clippy::too_many_lines)]
    pub fn new_with_passthrough(
        cfg: RouterConfig,
        aux: AuxWiring,
        open: BusOpenFn,
        reformat_open: Option<ReformatOpenFn>,
        pass: Option<PassHooks>,
    ) -> std::io::Result<(Self, OutputRoutingHandle)> {
        let (take_tx, takes) = mpsc::sync_channel(TAKE_MAILBOX);
        let (reformat_tx, reformats) = mpsc::sync_channel(REFORMAT_MAILBOX);
        let (return_tx, returns) = mpsc::sync_channel(1);
        let layout_changes: LayoutInbox = Arc::new(Mutex::new(InboxState::default()));
        let layout_tx = Arc::clone(&layout_changes);
        let (outcomes, outcome_rx) = mpsc::sync_channel(OUTCOME_CAPACITY);
        let can_reformat = reformat_open.is_some();
        let pass_reset: Arc<[AtomicBool]> = cfg
            .base_keys
            .iter()
            .map(|_| AtomicBool::new(false))
            .collect();
        let (pass_open, pass_traits) =
            pass.map_or((None, None), |h| (Some(h.open), Some(h.traits)));
        let can_pass = pass_open.is_some();
        let (open_tx, open_rx) = spawn_opener(open, reformat_open, pass_open)?;
        let (reap_tx, reap_rx) = mpsc::sync_channel::<Reap>(REAPER_QUEUE);
        let reaper = std::thread::Builder::new()
            .name("routing-reaper".to_owned())
            .spawn(move || {
                while let Ok(item) = reap_rx.recv() {
                    match item {
                        Reap::Worker(worker) => {
                            if let Err(error) = worker.join() {
                                tracing::debug!(%error, "routing: closed encoder ended with an error");
                            }
                        }
                        Reap::Encoder(encoder) => drop(encoder),
                    }
                }
            })?;
        let (dyn_tx, dyn_rx) = mpsc::sync_channel(DYNAMIC_EVENT_QUEUE);
        let outputs = cfg
            .base_keys
            .iter()
            .map(|&key| OutputState {
                bus: PictureBus::Program,
                key,
                settings: key,
                reset: None,
                since: 0,
                pending: None,
                reformat: None,
                principal: None,
                refresh: None,
            })
            .collect();
        let snapshot = Arc::new(SwapCell::from_pointee(RoutingSnapshot::default()));
        #[cfg(test)]
        let audio_tap = crate::routing_audio::AudioTapCell::default();
        #[cfg(test)]
        let ticked = Arc::new(AtomicU64::new(0));
        #[cfg(test)]
        let worker_lag = Arc::new(AtomicU64::new(0));
        let handle = OutputRoutingHandle {
            run_id: NEXT_RUN.fetch_add(1, Ordering::Relaxed),
            physical_encoders: None,
            #[cfg(test)]
            ticked: Arc::clone(&ticked),
            #[cfg(test)]
            worker_lag: Arc::clone(&worker_lag),
            #[cfg(test)]
            audio_tap: Arc::clone(&audio_tap),
            #[cfg(test)]
            aux_feeds: Arc::clone(&aux.feeds),
            takes: take_tx,
            reformats: reformat_tx,
            returns: return_tx,
            layout_changes: layout_tx,
            formatted_history: Arc::new(crate::routing_aux::HISTORY_PAYLOAD.subset()),
            snapshot: Arc::clone(&snapshot),
            outcomes: Arc::new(Mutex::new(Some(outcome_rx))),
            outputs: Arc::from(Vec::new()),
            has_preview: cfg.has_preview,
            clean_gate: CleanDskGate::new(),
            pictures: None,
            max_aux_canvases: cfg.max_aux_canvases,
            passthrough: Arc::from(if can_pass {
                cfg.passthrough.clone()
            } else {
                Vec::new()
            }),
            pass_traits: pass_traits.clone(),
            pass_reset: Arc::clone(&pass_reset),
            sub: HandleSubtitles::default(),
        };
        let pass = passthrough::PassState::new(pass_traits, pass_reset);
        let mut router = Self {
            active_returns: Vec::with_capacity(cfg.base_keys.len()),
            cfg,
            aux,
            video_demand: None,
            audio_demand: None,
            takes,
            reformats,
            returns,
            can_reformat,
            layout_changes,
            formatted_history: Arc::clone(&handle.formatted_history),
            layout_states: HashMap::new(),
            layout_states_forgotten: 0,
            drained_edits: 0,
            layout_pending: HashMap::new(),
            outcomes,
            snapshot,
            outputs,
            dynamic: Vec::new(),
            opens: HashMap::new(),
            next_open: 0,
            open_tx,
            open_rx,
            reap_tx,
            dyn_tx,
            dyn_rx,
            next_generation: 0,
            feeds: HashMap::new(),
            base_formatted: Vec::new(),
            clean_active: false,
            clean_gate: CleanDskGate::new(),
            clean_holds: Vec::new(),
            program_active: false,
            live_keys: Vec::new(),
            health: HashMap::new(),
            last_forced: HashMap::new(),
            dropped_outcomes: 0,
            reaper_overflow: 0,
            dead_encoders: 0,
            dyn_dropped: Arc::new(AtomicU64::new(0)),
            parameter_set_changes: 0,
            move_cancel_failures: 0,
            video_keys: 0,
            reaped: 0,
            dirty: true,
            holdings_dirty: true,
            principals_held: Arc::new(Vec::new()),
            #[cfg(test)]
            holdings_rebuilds: 0,
            reaper: Some(reaper),
            audio: None,
            unrequested: Vec::new(),
            unrequested_reason: Vec::new(),
            requested: Vec::new(),
            #[cfg(test)]
            audio_tap,
            boot: BootTakes::default(),
            first_tick: None,
            sets: sets::SetState::default(),
            follower_retry: HashMap::new(),
            follower_takes: Vec::new(),
            #[cfg(test)]
            takes_drained: 0,
            #[cfg(test)]
            drain_hook: None,
            pass,
            #[cfg(test)]
            ticked,
            #[cfg(test)]
            worker_lag,
        };
        // One Clean slot per output, sized once (never on a tick).
        router
            .clean_holds
            .resize_with(router.outputs.len(), || None);
        router.publish_snapshot();
        Ok((router, handle))
    }

    /// Install the routed-audio side (a run with program audio): private
    /// buses open with `config` (the program encoder's settings) and must
    /// produce `program_config` (its `AudioSpecificConfig`) byte for byte.
    pub(crate) fn enable_audio(
        &mut self,
        config: multiview_output::AudioEncodeConfig,
        program_config: Option<Vec<u8>>,
        route_gain: crate::routing_audio::RouteGain,
    ) {
        self.audio = Some(crate::routing_audio::RoutedAudio::new(
            self.outputs.len(),
            config,
            self.cfg.cadence,
            program_config,
            route_gain,
            self.aux.preview_selection.clone(),
        ));
        if let Some(audio) = self.audio.as_mut() {
            for (index, parent) in self.cfg.follows.iter().enumerate() {
                if parent.is_some() {
                    audio.set_inert(index);
                }
            }
            for (index, eligibility) in self.cfg.passthrough.iter().enumerate() {
                if matches!(eligibility, PassEligibility::Eligible { .. }) {
                    audio.set_source_time_capable(index);
                }
            }
        }
        #[cfg(test)]
        if let Some(audio) = self.audio.as_mut() {
            audio.tap = Some(Arc::clone(&self.audio_tap));
        }
    }

    /// The program bit rate each output selected, by output index (#151):
    /// its private buses open at the same rate.
    pub(crate) fn set_audio_bit_rates(&mut self, bit_rates: &[usize]) {
        if let Some(audio) = self.audio.as_mut() {
            for (output, &bit_rate) in bit_rates.iter().enumerate() {
                audio.set_bit_rate(output, bit_rate);
            }
        }
    }

    /// #1070: output `output` carries mix-minus return `index`, which leaves
    /// out the bus strips `excluded`. Its routed audio then reads that return
    /// as its Program and never carries an excluded strip by any route.
    pub(crate) fn set_audio_mix_minus(
        &mut self,
        output: usize,
        index: usize,
        excluded: Vec<String>,
    ) {
        if let Some(audio) = self.audio.as_mut() {
            audio.set_mix_minus(output, index, excluded);
        }
    }

    /// Resolve `media_player` source aliases on routed feeds (ADR-M012).
    pub(crate) fn set_audio_aliases(&mut self, aliases: crate::routing_audio::ChannelAliases) {
        if let Some(audio) = self.audio.as_mut() {
            audio.set_aliases(aliases);
        }
    }

    /// Test seam: the program encoder's codec configuration a private bus
    /// must match to bind (a mismatch refuses its audio move).
    #[cfg(test)]
    pub(crate) fn set_audio_program_config(&mut self, config: Option<Vec<u8>>) {
        if let Some(audio) = self.audio.as_mut() {
            audio.program_config = config;
        }
    }

    /// Test observation (#461): the progress of every encode thread this
    /// router owns (live video workers and private audio buses).
    #[cfg(test)]
    pub(crate) fn worker_progress(&self) -> Vec<Arc<crate::rendition_workers::WorkerProgress>> {
        let video = self
            .dynamic
            .iter()
            .filter_map(|d| d.worker.as_ref().map(|w| Arc::clone(w.progress())));
        let audio = self
            .audio
            .iter()
            .flat_map(crate::routing_audio::RoutedAudio::worker_progress);
        video.chain(audio).collect()
    }

    /// Test seam: inject the private-bus encode thread's per-job hook.
    #[cfg(test)]
    pub(crate) fn set_audio_worker_hook(&mut self, hook: crate::routing_audio::WorkerHook) {
        if let Some(audio) = self.audio.as_mut() {
            audio.worker_hook = Some(hook);
        }
    }

    /// Test observation: the block handed to the shared program encoder.
    #[cfg(test)]
    pub(crate) fn tap_program_audio(
        &self,
        tick: u64,
        program: &multiview_audio::format::AudioBlock,
    ) {
        if let Some(audio) = self.audio.as_ref() {
            audio.tap_program(tick, program);
        }
    }

    /// Whether routed audio has a live stage or a pending recovery.
    pub(crate) fn has_private_audio(&self) -> bool {
        self.audio
            .as_ref()
            .is_some_and(crate::routing_audio::RoutedAudio::has_audio_work)
    }

    /// Feed this tick's program block and per-source clean blocks to every
    /// private audio bus (bake consumer, right after the program bus ticked).
    /// Never blocks. A run without a take does nothing here.
    pub(crate) fn feed_audio(
        &mut self,
        tick: u64,
        program: &multiview_audio::format::AudioBlock,
        inputs: &[(&str, &multiview_audio::format::AudioBlock)],
        returns: &[&[f32]],
        dispatcher: &mut RenditionDispatcher,
    ) {
        // #344 D2b: an output on a passthrough key with `follow` audio reads
        // its source's PCM at the emitted AU's source time.
        let delays: Vec<Option<u32>> = (0..self.outputs.len())
            .map(|i| self.passthrough_audio_delay(i))
            .collect();
        if let Some(audio) = self.audio.as_mut() {
            for (i, d) in delays.into_iter().enumerate() {
                let follow = audio.choice(i) == AudioChoice::Follow;
                audio.set_source_delay(i, d.filter(|_| follow));
            }
            let before = (audio.private_buses(), audio.counters());
            audio.feed(tick, program, inputs, returns, dispatcher);
            if audio.take_silenced_changed() || (audio.private_buses(), audio.counters()) != before
            {
                self.dirty = true;
            }
        }
    }

    /// Publish this tick's Clean picture: the Program canvas BEFORE the
    /// overlay bake. Call on the bake consumer before [`Self::on_tick`] for
    /// the same tick, so a Clean encoder is fed frame `tick` that tick. Does
    /// nothing (one bool load) unless some take or encoder uses Clean; never
    /// copies the picture (one `Arc` clone into a wait-free slot).
    pub(crate) fn publish_clean(&mut self, tick: u64, canvas: &Arc<Nv12Image>) {
        if !self.clean_active {
            return;
        }
        for (key, feed) in &self.feeds {
            if key.0 != PictureBus::Clean {
                continue;
            }
            feed.slot
                .latest
                .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                    tick,
                    generation: 0,
                    frame: Arc::clone(canvas),
                })));
            feed.slot.composed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Publish this tick's BAKED Program canvas to the Program picture feed
    /// (#342 B3): read only by a dynamic key on Program — a reformatted
    /// output's base key. Does nothing (one bool load) unless such a key
    /// exists; never copies the picture.
    pub(crate) fn publish_program(&mut self, tick: u64, canvas: &Arc<Nv12Image>) {
        if !self.program_active {
            return;
        }
        if let Some(feed) = self.feeds.get(&(PictureBus::Program, None)) {
            feed.slot
                .latest
                .store(Some(Arc::new(crate::routing_aux::AuxFrame {
                    tick,
                    generation: 0,
                    frame: Arc::clone(canvas),
                })));
            feed.slot.composed.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// The output's picture format (`None` = the canvas).
    /// The output follower `index` follows (`None`: a configured output).
    pub(crate) fn parent_of(&self, index: usize) -> Option<usize> {
        self.cfg.follows.get(index).copied().flatten()
    }

    /// The followers of `parent`.
    fn followers_of(&self, parent: usize) -> Vec<usize> {
        self.cfg
            .follows
            .iter()
            .enumerate()
            .filter(|(_, p)| **p == Some(parent))
            .map(|(i, _)| i)
            .collect()
    }

    /// F3: a take on a parent starts the same take on each follower (its
    /// own settings, the internal principal). It never delays the parent:
    /// the follower is a separate output whose windows are withheld until
    /// its picture is the parent's.
    fn follow_take(&mut self, parent: usize, bus: &PictureBus, tick: u64) {
        for follower in self.followers_of(parent) {
            self.follower_retry.remove(&follower);
            self.start_follower_take(follower, bus.clone(), tick);
        }
    }

    fn start_follower_take(&mut self, follower: usize, bus: PictureBus, tick: u64) {
        let take = OutputTake {
            operation_id: format!("{FOLLOWER_OP}{follower}:{tick}"),
            output_index: follower,
            bus: Some(bus),
            audio: None,
            principal: FOLLOWER_PRINCIPAL.to_owned(),
        };
        // Deferred to this tick's take drain (after the parent's own take
        // has been processed): bounded, one per follower.
        self.follower_takes.retain(|t| t.output_index != follower);
        self.follower_takes.push(take);
    }

    /// Re-align followers whose last attempt ended, and any follower whose
    /// bus is not its parent's while no take is pending for it (a parent
    /// fallback, or a follower that fell back alone).
    fn retry_followers(&mut self, tick: u64) {
        for follower in 0..self.cfg.follows.len() {
            let Some(parent) = self.parent_of(follower) else {
                continue;
            };
            let (Some(p), Some(f)) = (self.outputs.get(parent), self.outputs.get(follower)) else {
                continue;
            };
            if f.pending.is_some() || f.bus == p.bus {
                continue;
            }
            // The parent mid-take: its own take started ours.
            if p.pending.is_some() {
                continue;
            }
            if self
                .follower_retry
                .get(&follower)
                .is_some_and(|due| tick < *due)
            {
                continue;
            }
            if self
                .follower_takes
                .iter()
                .any(|t| t.output_index == follower)
            {
                continue;
            }
            let bus = p.bus.clone();
            self.follower_retry
                .insert(follower, tick.saturating_add(ALIGN_RETRY_TICKS));
            self.start_follower_take(follower, bus, tick);
        }
    }

    /// The content tag of the picture `bus` is (equal tags: the same
    /// picture). Never 0.
    fn content_tag(bus: &PictureBus) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        match bus {
            PictureBus::Layout(layout) => {
                (1_u8, &layout.id, layout.body.revision).hash(&mut h);
            }
            other => (2_u8, other).hash(&mut h),
        }
        h.finish().max(1)
    }

    /// Tag every key with the picture it carries (followers are offered
    /// windows only while their key's tag equals their parent's). Run only
    /// when followers exist; O(keys).
    fn tag_keys(&self, dispatcher: &mut RenditionDispatcher) {
        if self.cfg.follows.iter().all(Option::is_none) {
            return;
        }
        // A base key carries Program unless an output keyed on it has moved
        // (base keys are Program's encoders).
        for &key in &self.cfg.base_keys {
            dispatcher.set_key_content(key, Self::content_tag(&PictureBus::Program));
        }
        for d in &self.dynamic {
            dispatcher.set_key_content(d.key, Self::content_tag(&d.bus));
        }
        // A passthrough key carries its source's own picture: the same bus
        // (and identity content) as an encoded key on that source.
        for (index, o) in self.outputs.iter().enumerate() {
            if self.pass.on_key(index, o.key) {
                if let Some(bus) = self.pass.bus_of_key(o.key) {
                    dispatcher.set_key_content(o.key, Self::content_tag(&bus));
                }
            }
        }
    }

    fn format_of(&self, index: usize) -> Option<AuxFormat> {
        self.cfg.formats.get(index).copied().flatten()
    }

    /// The feed an output at `index` reads for `bus`: Program and Clean are
    /// the canvas picture (a non-canvas format is converted on the key's
    /// worker), a source/PVW is composed at the output's format.
    fn feed_key(&self, index: usize, bus: &PictureBus) -> FeedKey {
        // A layout is composed at the canvas like Program (its key's worker
        // converts to a non-canvas output format), never per output format.
        let format = if aux_composed(bus) && !matches!(bus, PictureBus::Layout(_)) {
            self.format_of(index)
        } else {
            None
        };
        (bus.clone(), format)
    }

    /// Substitute every tick in `ticks` on the Clean bus with its own last
    /// pre-bake frame, exactly like Program's base-worker substitution:
    /// call on the bake consumer BEFORE [`Self::publish_clean`]/[`Self::on_tick`]
    /// for the surviving tick, with the SAME range the base-worker
    /// substitution loop computes, when a consumer stall sheds ticks from
    /// the hot queue. Without this, a Clean live encoder would see only
    /// surviving ticks and rely on its own `GapFill` (bounded by
    /// [`MAX_GAP_FILL_TICKS`]) to absorb a consumer gap — which, combined
    /// with any dropped offers, can exceed that bound and fail the key.
    ///
    /// For each Clean dynamic key with a last-fed canvas, offers
    /// `BakedTick { tick, canvas: last_fed }` (non-blocking, like
    /// [`Self::feed`]) for every tick in `ticks`, in increasing order, and
    /// stops at the first refused offer (counted as starvation; the rest of
    /// the gap is filled by the key's own `GapFill`, whose bound covers a
    /// full substitution gap plus a full queue). `feed()` then offers only
    /// the surviving tick. Does nothing (one bool check) unless Clean is
    /// active. Never blocks.
    pub(crate) fn substitute_clean(&mut self, ticks: std::ops::Range<u64>) {
        if !self.clean_active {
            return;
        }
        for d in &mut self.dynamic {
            if d.bus != PictureBus::Clean {
                continue;
            }
            let Some(worker) = d.worker.as_ref() else {
                continue;
            };
            let Some(canvas) = d.last_fed.clone() else {
                continue;
            };
            // Stop at the first refused offer: the ticks after it stay
            // visible as a gap the key's own `GapFill` fills (bounded) once
            // its queue drains, and the refusal counts toward starvation.
            for tick in ticks.clone() {
                match worker.offer(BakedTick {
                    tick,
                    canvas: Arc::clone(&canvas),
                }) {
                    Ok(()) => {}
                    Err(OfferRejection::Overloaded) => {
                        d.starved = d.starved.saturating_add(1);
                        d.refused_this_tick = true;
                        break;
                    }
                    // `feed` closes an ended worker on this same tick.
                    Err(OfferRejection::Ended) => break,
                }
            }
        }
    }

    fn count_unrequested(&mut self, index: usize, reason: UnrequestedReason) {
        if self.unrequested.len() <= index {
            let len = index.saturating_add(1);
            self.unrequested.resize(len, 0);
            self.unrequested_reason.resize(len, reason);
        }
        if let Some(n) = self.unrequested.get_mut(index) {
            *n = n.wrapping_add(1);
        }
        if let Some(latest) = self.unrequested_reason.get_mut(index) {
            *latest = reason;
        }
    }

    /// Changes the engine made by itself on output `index` (see the field).
    pub(crate) fn cast_unrequested(&self, index: usize) -> u64 {
        self.unrequested.get(index).copied().unwrap_or(0)
    }

    /// Why the latest of [`Self::cast_unrequested`] happened.
    pub(crate) fn cast_unrequested_reason(&self, index: usize) -> Option<UnrequestedReason> {
        self.unrequested_reason.get(index).copied()
    }

    /// Takes applied on output `index` and the latest one's operation id
    /// (see the field).
    pub(crate) fn cast_requested(&self, index: usize) -> (u64, &str) {
        self.requested
            .get(index)
            .map_or((0, ""), |(n, op)| (*n, op.as_ref()))
    }

    /// A fingerprint of the picture output `index` carries (equal
    /// fingerprints carry the same picture closure; ADR-0114 decision 5.4).
    /// No allocation.
    pub(crate) fn cast_video_fingerprint(&self, index: usize) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        match self.outputs.get(index).map(|o| &o.bus) {
            None => 0_u8.hash(&mut h),
            Some(PictureBus::Layout(layout)) => {
                (
                    1_u8,
                    &layout.id,
                    layout.body.revision,
                    Arc::as_ptr(&layout.body),
                )
                    .hash(&mut h);
            }
            Some(bus) => (2_u8, bus).hash(&mut h),
        }
        h.finish()
    }

    /// The content of the picture output `index` carries
    /// (`identity::video_content`).
    pub(crate) fn cast_video_content(&self, index: usize) -> Option<String> {
        let bus = &self.outputs.get(index)?.bus;
        if let PictureBus::Cell(binding) = bus {
            return Some(multiview_control::cast_streams::identity::video_content(
                &binding.content_name(),
                None,
            ));
        }
        let body = match bus {
            PictureBus::Layout(layout) => Some(layout.body.as_ref()),
            _ => None,
        };
        Some(multiview_control::cast_streams::identity::video_content(
            &bus.as_str(),
            body,
        ))
    }

    /// A fingerprint and the content of the audio output `index`'s
    /// program-audio slot carries (`program` without routed audio).
    pub(crate) fn cast_audio_fingerprint(&self, index: usize) -> u64 {
        self.audio
            .as_ref()
            .map_or(0, |audio| audio.carried_fingerprint(index))
    }

    /// See [`Self::cast_audio_fingerprint`].
    pub(crate) fn cast_audio_content(&self, index: usize) -> String {
        self.audio.as_ref().map_or_else(
            || "program".to_owned(),
            |audio| audio.carried_content(index),
        )
    }

    /// One Program tick: drain dynamic events, takes, opens and dispatcher
    /// outcomes; advance every take; feed live-opened encoders. Never waits.
    ///
    /// # Errors
    /// A genuine (non-admission) dispatcher fault, exactly as the pipeline's
    /// own drain treats it.
    pub(crate) fn on_tick<D: WindowDelivery>(
        &mut self,
        tick: u64,
        pts: MediaTime,
        dispatcher: &mut RenditionDispatcher,
        delivery: &mut D,
    ) -> Result<(), DispatchError> {
        self.drain_live_events(dispatcher, delivery)?;
        let keys = dispatcher.video_key_count();
        if keys != self.video_keys {
            self.video_keys = keys;
            self.dirty = true;
        }
        self.first_tick.get_or_insert(tick);
        self.drain_layout_changes(tick, dispatcher);
        self.drain_takes(tick, dispatcher);
        self.drain_reformats(tick, dispatcher);
        self.retry_boot_takes(tick);
        self.issue_boot_audio_after(tick, dispatcher);
        self.drain_opens(tick, dispatcher);
        self.expire_orphan_opens(tick);
        self.drain_moves(tick, dispatcher);
        self.cancel_stale_cells(tick, dispatcher);
        self.refresh_cells(tick, dispatcher);
        self.advance_takes(tick, pts, dispatcher);
        self.advance_sets(tick, dispatcher);
        self.advance_reformats(tick, dispatcher);
        self.advance_passthrough(tick, dispatcher);
        self.retire_returns(tick);
        self.feed(tick, dispatcher);
        self.feed_passthrough(tick, dispatcher);
        self.check_aux(tick, dispatcher);
        self.linger(tick, dispatcher);
        self.sync_feeds();
        self.drain_return(tick);
        if let (Some(audio), Some(demand)) = (&self.audio, &mut self.audio_demand) {
            audio.publish_demand(
                demand,
                self.outputs.iter().enumerate().filter_map(|(i, output)| {
                    let take = &output.pending.as_ref()?.take;
                    Some((
                        i,
                        take.bus.as_ref().unwrap_or(&output.bus),
                        take.audio.as_ref(),
                    ))
                }),
            );
        }
        self.reconcile_clean();
        self.sync_live_keys(dispatcher);
        self.tag_keys(dispatcher);
        // A fade can settle after the take has already applied. Compare
        // borrowed inputs during the existing scan; publish only on change.
        let changed = self.dirty || {
            let last = self.snapshot.load();
            self.aux.halved.load(Ordering::Relaxed) != last.aux_halved
                || self.outputs.iter().enumerate().any(|(i, o)| {
                    o.pending.is_some()
                        || o.reformat.is_some()
                        || last.outputs.get(i).is_none_or(|v| {
                            (v.audio_settled, v.settled_track_input.as_deref())
                                != self.audio_binding(i)
                        })
                })
        };
        if changed {
            self.publish_snapshot_at(tick);
        }
        #[cfg(test)]
        {
            let lag = self
                .worker_progress()
                .iter()
                .map(|p| {
                    p.offered
                        .load(Ordering::Acquire)
                        .saturating_sub(p.done.load(Ordering::Acquire))
                })
                .max()
                .unwrap_or(0);
            self.worker_lag.store(lag, Ordering::Release);
            self.ticked
                .fetch_max(tick.saturating_add(1), Ordering::Release);
        }
        Ok(())
    }

    /// Dispatch the live-opened workers' events. Called BEFORE the pipeline
    /// drains the base workers' events each tick, so a live window for tick T
    /// is staged before base window T can close (a move needs it complete).
    ///
    /// # Errors
    /// A genuine (non-admission) dispatcher fault.
    pub(crate) fn drain_live_events<D: WindowDelivery>(
        &mut self,
        dispatcher: &mut RenditionDispatcher,
        delivery: &mut D,
    ) -> Result<(), DispatchError> {
        // A key whose sink dropped an event has a hole: it fails alone (its
        // subscribers fall back to Program through the dispatcher).
        let lost: Vec<usize> = self
            .dynamic
            .iter()
            .filter(|d| d.lost.load(Ordering::Acquire))
            .map(|d| d.key)
            .collect();
        for key in lost {
            self.close(key, dispatcher);
        }
        self.close_lost_passthrough(dispatcher);
        if let Some(audio) = self.audio.as_mut() {
            let before = (audio.private_buses(), audio.counters());
            audio.drain(dispatcher, delivery)?;
            // A bus the dispatcher failed (stall, watchdog) closed here: the
            // readback must say so.
            if (audio.private_buses(), audio.counters()) != before {
                self.dirty = true;
            }
        }
        while let Ok((generation, event)) = self.dyn_rx.try_recv() {
            // Accept only an event whose generation AND key index both name
            // the same live key: a generation alone could match another live
            // key while the event's key index names a reused slot.
            let key_index = match &event {
                DispatchEvent::Video { key_index, .. }
                | DispatchEvent::FinishVideo { key_index, .. } => Some(*key_index),
                DispatchEvent::Audio { .. } | DispatchEvent::FinishAudio { .. } => None,
            };
            let video = matches!(event, DispatchEvent::Video { .. });
            if let Some(d) = self
                .dynamic
                .iter_mut()
                .find(|d| d.generation == generation && Some(d.key) == key_index)
            {
                if video {
                    d.seen_event = true;
                }
                d.silent = 0;
            } else if !self.pass.saw_event(generation, key_index, video) {
                // A closed worker's late event (its slot may be reused), or an
                // event whose key index does not match its worker's key.
                self.dyn_dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if let Err(e) = dispatcher.dispatch(event, Instant::now(), delivery) {
                if !e.is_contained() {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    fn emit(&mut self, operation_id: String, output_index: usize, tick: u64, outcome: TakeResult) {
        self.dirty = true;
        if operation_id.starts_with(CELL_REFRESH) {
            return;
        }
        if self.parent_of(output_index).is_some() {
            // A follower's own outcomes are internal: a refused or ended
            // alignment retries later; nobody waits on them.
            if !matches!(outcome, TakeResult::Applied) {
                self.follower_retry
                    .insert(output_index, tick.saturating_add(ALIGN_RETRY_TICKS));
            }
            return;
        }
        if is_boot_video_take(&operation_id) {
            self.on_boot_outcome(&operation_id, output_index, tick, outcome);
        }
        // A boot take is the engine re-applying the persisted choice at
        // startup, not a control-plane request: never a re-label trigger.
        if outcome == TakeResult::Applied
            && !multiview_control::output_routing::is_boot_take(&operation_id)
        {
            if self.requested.len() <= output_index {
                self.requested
                    .resize(output_index.saturating_add(1), (0, Arc::from("")));
            }
            if let Some((n, op)) = self.requested.get_mut(output_index) {
                *n = n.wrapping_add(1);
                *op = Arc::from(operation_id.as_str());
            }
        }
        // Outcomes are rare control events (not per tick); the clone is the
        // output's current bus name at most.
        let bus = self
            .outputs
            .get(output_index)
            .map_or(PictureBus::Program, |o| o.bus.clone());
        let audio = self.audio.as_ref().map(|a| a.choice(output_index));
        if self
            .outcomes
            .try_send(TakeOutcome {
                operation_id,
                output_index,
                tick,
                outcome,
                bus,
                audio,
            })
            .is_err()
        {
            self.dropped_outcomes = self.dropped_outcomes.saturating_add(1);
        }
    }

    /// Ticks in `secs` seconds at the Program cadence (rounded up, at least 1).
    fn ticks_for(&self, secs: i64) -> u64 {
        let (num, den) = (self.cfg.cadence.num, self.cfg.cadence.den);
        if num <= 0 || den <= 0 {
            return 1;
        }
        let ticks = secs.saturating_mul(num).saturating_add(den - 1) / den;
        u64::try_from(ticks).unwrap_or(1).max(1)
    }

    /// A boot take's outcome: applied or superseded ends it; a refusal the
    /// gate may lift later (not fresh, capacity, encoder not ready) schedules
    /// a re-issue, no sooner than [`BOOT_RETRY_SECS`] after the last one; any
    /// other refusal gives up. The persisted feed is never touched here: the
    /// operator's intent stays, the readback shows the live bus.
    fn on_boot_outcome(
        &mut self,
        operation_id: &str,
        index: usize,
        tick: u64,
        outcome: TakeResult,
    ) {
        let retry_ticks = self.ticks_for(self.cfg.boot_retry.retry_secs);
        let Some(slot) = self.boot.slots.get_mut(index).filter(|slot| {
            slot.as_ref()
                .is_some_and(|b| b.take.operation_id == operation_id)
        }) else {
            return;
        };
        match outcome {
            TakeResult::Refused(
                RefuseReason::FeedNotFresh | RefuseReason::Capacity | RefuseReason::EncoderNotReady,
            ) => {
                if let Some(boot) = slot.as_mut() {
                    boot.due = Some(tick.max(boot.issued.saturating_add(retry_ticks)));
                }
            }
            TakeResult::Refused(reason) => {
                if let Some(boot) = slot.take() {
                    self.boot.given_up = self.boot.given_up.saturating_add(1);
                    self.boot_audio_alone(&boot.take);
                    tracing::warn!(
                        output = index,
                        feed = %boot.take.bus.as_ref().map_or_else(|| "-".into(), PictureBus::as_str),
                        reason = reason.operator_message(),
                        "routing: the start-up take cannot be carried; the output stays on Program"
                    );
                }
            }
            TakeResult::Applied
            | TakeResult::Superseded
            | TakeResult::Fallback(_)
            | TakeResult::ResetApplied
            | TakeResult::ResetRefused(_) => {
                *slot = None;
            }
        }
    }

    /// A given-up boot take that also carried a persisted audio feed (a
    /// combined take): its audio is still applied, alone (audio-only takes
    /// have no fresh gate), so the video's refusal never drops it. Keyed on
    /// the OUTPUT INDEX (PR #352 round 2), never by re-parsing the give-up
    /// take's `operation_id`: a config id can be arbitrarily long (an HLS
    /// config id is its path), so the audio id is minted fresh from the
    /// index, always well under `MAX_TAKE_ID_BYTES`.
    fn boot_audio_alone(&mut self, take: &OutputTake) {
        let Some(audio) = take.audio.clone() else {
            return;
        };
        if self.boot.audio_after.len() >= self.outputs.len().max(1) {
            return;
        }
        self.boot.audio_after.push(OutputTake {
            operation_id: format!("{BOOT_AUDIO_TAKE_PREFIX}{}", take.output_index),
            output_index: take.output_index,
            bus: None,
            audio: Some(audio),
            principal: take.principal.clone(),
        });
    }

    /// Start the audio-only takes [`Self::boot_audio_alone`] queued, on an
    /// output with no take in flight (an operator take wins).
    fn issue_boot_audio_after(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        for take in std::mem::take(&mut self.boot.audio_after) {
            let index = take.output_index;
            let Some(out) = self.outputs.get_mut(index) else {
                continue;
            };
            if out.pending.is_some() {
                continue;
            }
            out.pending = Some(Pending {
                refresh: None,
                take,
                started: tick,
                phase: Phase::Priming,
                group: None,
            });
            self.dirty = true;
            self.start_audio_take(index, tick, dispatcher);
        }
    }

    /// Re-issue due boot takes inside the window; give up after it. Bounded:
    /// one check per output, only while a boot take is still unresolved.
    fn retry_boot_takes(&mut self, tick: u64) {
        let window = self.ticks_for(self.cfg.boot_retry.window_secs);
        let first = self.first_tick.unwrap_or(tick);
        for index in 0..self.boot.slots.len() {
            let Some(due) = self
                .boot
                .slots
                .get(index)
                .and_then(|b| b.as_ref())
                .and_then(|b| b.due)
            else {
                continue;
            };
            if tick < due || self.outputs.get(index).is_none_or(|o| o.pending.is_some()) {
                continue;
            }
            if tick.saturating_sub(first) > window {
                if let Some(boot) = self.boot.slots.get_mut(index).and_then(Option::take) {
                    self.boot.given_up = self.boot.given_up.saturating_add(1);
                    self.boot_audio_alone(&boot.take);
                    self.dirty = true;
                    tracing::warn!(
                        output = index,
                        feed = %boot.take.bus.as_ref().map_or_else(|| "-".into(), PictureBus::as_str),
                        window_secs = self.cfg.boot_retry.window_secs,
                        "routing: the start-up feed never became takeable; the output stays on \
                         Program (the configured feed is kept)"
                    );
                }
                continue;
            }
            // A re-issued Clean boot take needs its Clean reservation again.
            let clean = self
                .boot
                .slots
                .get(index)
                .and_then(Option::as_ref)
                .is_some_and(|b| b.take.bus == Some(PictureBus::Clean));
            if clean && !self.hold_clean(index) {
                continue;
            }
            let Some(boot) = self.boot.slots.get_mut(index).and_then(Option::as_mut) else {
                continue;
            };
            boot.issued = tick;
            boot.due = None;
            let take = boot.take.clone();
            if let Some(out) = self.outputs.get_mut(index) {
                out.pending = Some(Pending {
                    refresh: None,
                    take,
                    started: tick,
                    phase: Phase::Priming,
                    group: None,
                });
                self.dirty = true;
            }
        }
    }

    /// Apply stored-layout changes (at most [`LAYOUT_STATES`]; O(outputs)
    /// each). Never blocks: a contended inbox is retried next tick.
    fn drain_layout_changes(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let changes: Vec<LayoutChange> = match self.layout_changes.try_lock() {
            Ok(mut inbox) => {
                self.layout_states_forgotten = self
                    .layout_states_forgotten
                    .max(std::mem::take(&mut inbox.forgotten));
                if inbox.changes.is_empty() {
                    self.layout_pending.clear();
                    return;
                }
                // Changes for composing layouts first (they are on air), then
                // the oldest revisions.
                inbox.drained = inbox.drained.wrapping_add(1);
                self.drained_edits = inbox.drained;
                self.dirty = true;
                let mut ids: Vec<(bool, u64, String)> = inbox
                    .changes
                    .iter()
                    .map(|(id, c)| (!self.composes_layout(id), c.revision(), id.clone()))
                    .collect();
                ids.sort_unstable();
                ids.truncate(LAYOUT_CHANGES_PER_TICK);
                let taken: Vec<LayoutChange> = ids
                    .iter()
                    .filter_map(|(_, _, id)| inbox.changes.remove(id))
                    .collect();
                // What is left waits; the stale-take check sees it now.
                self.layout_pending = inbox
                    .changes
                    .iter()
                    .map(|(id, c)| (id.clone(), c.revision()))
                    .collect();
                taken
            }
            Err(_) => return,
        };
        for change in changes {
            if self
                .layout_states
                .get(change.id())
                .is_some_and(|known| known.revision() >= change.revision())
            {
                continue;
            }
            if let LayoutChange::WithCells(_, targets) | LayoutChange::CellsOnly { targets, .. } =
                &change
            {
                for (index, binding) in targets.iter() {
                    if let Some(o) = self.outputs.get_mut(*index) {
                        o.stage_cell_edit(binding);
                    }
                }
            }
            match change {
                LayoutChange::Edited(layout) | LayoutChange::WithCells(layout, _) => {
                    // The revision cache never retains per-output refresh lists.
                    self.remember_state(LayoutChange::Edited(layout.clone()));
                    if self.composes_layout(&layout.id)
                        && !self.history_fits(std::iter::once(&layout))
                    {
                        // Never keep serving the obsolete content of a replaced
                        // document, or evict a different on-air writer for it.
                        tracing::warn!(layout=%layout.id,"edited layout exceeds frame-store capacity");
                        self.drop_layout(&layout.id, tick, dispatcher);
                        continue;
                    }
                    if self.refresh_layout_body(&layout, tick) {
                        self.refollow_layout_audio(&layout, tick, dispatcher);
                    }
                }
                LayoutChange::Removed { id, revision }
                | LayoutChange::CellsOnly { id, revision, .. } => {
                    self.remember_state(LayoutChange::Removed {
                        id: id.clone(),
                        revision,
                    });
                    self.drop_layout(&id, tick, dispatcher);
                }
            }
        }
    }

    /// Whether a take onto `layout` carries a body older than a later edit
    /// or removal of that layout (it was authorized for content that is no
    /// longer the layout's): such a take is refused.
    fn layout_take_is_stale(&self, layout: &LayoutRef) -> bool {
        self.stale_revision(&layout.id, layout.body.revision)
    }

    fn stale_resolution(&self, bus: &PictureBus) -> bool {
        match bus {
            PictureBus::Layout(layout) => self.layout_take_is_stale(layout),
            PictureBus::Cell(cell) => self.stale_revision(&cell.address.layout, cell.revision),
            _ => false,
        }
    }

    fn stale_revision(&self, id: &str, resolved: u64) -> bool {
        // A change still waiting in the inbox (beyond this tick's budget)
        // counts as known.
        if self
            .layout_pending
            .get(id)
            .is_some_and(|revision| *revision > resolved)
        {
            return true;
        }
        // Fail closed: any forgotten (evicted, never applied) change could be
        // a newer state of this layout, so no take at or below it passes.
        if resolved <= self.layout_states_forgotten {
            return true;
        }
        self.layout_states
            .get(id)
            .is_some_and(|known| known.revision() > resolved)
    }

    // Drain already-landed moves first. An undecided move must not survive
    // its take and land later, nor can we cancel half a clock-owned set.
    fn cancel_stale_cells(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let refused = TakeResult::Refused(RefuseReason::Unroutable);
        for index in 0..self.outputs.len() {
            let Some(pending) = self.outputs.get(index).and_then(|o| o.pending.as_ref()) else {
                continue;
            };
            let Some(PictureBus::Cell(cell)) = &pending.take.bus else {
                continue;
            };
            if !self.stale_revision(&cell.address.layout, cell.revision) {
                continue;
            }
            if let Some(group) = pending.group {
                if self.try_cancel_set(group, dispatcher, refused) {
                    self.end_set(group, refused, tick, dispatcher);
                }
            } else {
                self.cancel_single(index, tick, dispatcher, refused);
            }
        }
    }

    // An edit is not a new operator patch. Never displace a take or format
    // reset, and never redirect an output which has since left the cell.
    fn refresh_cells(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        for index in 0..self.outputs.len() {
            let Some(out) = self.outputs.get(index) else {
                continue;
            };
            if out.refresh.is_none()
                || out.pending.is_some()
                || out.reformat.is_some()
                || self.deferred_on(index)
            {
                continue;
            }
            let Some(out) = self.outputs.get_mut(index) else {
                continue;
            };
            let Some(next) = out.refresh.take() else {
                continue;
            };
            let PictureBus::Cell(old) = &out.bus else {
                continue;
            };
            if old.address != next.address
                || old.revision >= next.revision
                || old.input == next.input
            {
                continue;
            }
            let Some(principal) = out.principal.clone() else {
                continue;
            };
            if self.parent_of(index).is_some()
                || self.stale_revision(&next.address.layout, next.revision)
            {
                continue;
            }
            self.process_take(
                OutputTake {
                    operation_id: format!("{CELL_REFRESH}{index}:{}", next.revision),
                    output_index: index,
                    principal,
                    bus: Some(PictureBus::Cell(next)),
                    audio: None,
                },
                tick,
                dispatcher,
            );
        }
    }

    /// Whether layout `id` composes now (an output on it, or a feed for it).
    fn composes_layout(&self, id: &str) -> bool {
        self.feeds
            .keys()
            .any(|(bus, _)| matches!(bus, PictureBus::Layout(l) if l.id == id))
    }

    /// Record a layout's latest state (bounded; an eviction raises the
    /// fail-closed watermark).
    fn remember_state(&mut self, change: LayoutChange) {
        if let Some(evicted) = remember(&mut self.layout_states, change, LAYOUT_STATES, &[]) {
            self.layout_states_forgotten = self.layout_states_forgotten.max(evicted);
        }
    }

    /// Outputs whose audio follows a layout re-resolve it after its body
    /// changed (its `audio` attribute may have).
    fn refollow_layout_audio(
        &mut self,
        layout: &LayoutRef,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        let bus = PictureBus::Layout(layout.clone());
        let Some(audio) = self.audio.as_mut() else {
            return;
        };
        for (index, o) in self.outputs.iter().enumerate() {
            // An output mid-move settles its audio with the move (a refused
            // move restores the choice, which then resolves on this body).
            let moving = o
                .pending
                .as_ref()
                .is_some_and(|p| matches!(p.phase, Phase::Moving(_) | Phase::AudioMoving { .. }));
            if o.bus == bus && !moving {
                audio.fallback(index, &bus, tick, None, dispatcher);
            }
        }
    }

    /// A layout left the library (or no longer routes): a pending take onto
    /// it is refused, and every output on it falls back to Program at an IDR,
    /// exactly like a failed aux feed.
    fn drop_layout(&mut self, id: &str, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let is_it = |bus: &PictureBus| matches!(bus, PictureBus::Layout(l) if l.id == id);
        for index in 0..self.outputs.len() {
            let pending_onto = self
                .outputs
                .get(index)
                .and_then(|o| o.pending.as_ref())
                .and_then(|p| p.take.bus.as_ref())
                .is_some_and(is_it);
            if pending_onto {
                self.refuse_pending(index, tick, RefuseReason::Unroutable, dispatcher);
            }
        }
        let mut on_air: Vec<FeedKey> = self
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, o)| is_it(&o.bus))
            .map(|(i, o)| self.feed_key(i, &o.bus))
            .collect();
        on_air.dedup();
        for key in on_air {
            self.fall_back_feed(&key, tick, dispatcher);
        }
        // Its encoders now carry no output: they linger and close like any
        // unused key (never retired under a move still landing).
    }

    /// Hold a Clean reservation for output `index` (kept if it already holds
    /// one): `false` when a downstream keyer is defined or being defined
    /// (review H3), or when concurrent reservations contended the gate for
    /// its bounded attempts (review J2: the clock refuses, never spins; the
    /// take is refused like an excluded one and counted on the gate). An
    /// `Arc` refcount, never an allocation.
    pub(super) fn hold_clean(&mut self, index: usize) -> bool {
        if index >= self.outputs.len() {
            return false;
        }
        let Some(slot) = self.clean_holds.get_mut(index) else {
            return false;
        };
        if slot.is_none() {
            *slot = self.clean_gate.tick_reserve_clean().ok();
        }
        slot.is_some()
    }

    /// Release the Clean reservation of every output that neither carries
    /// Clean nor has a take to it pending (once per tick; O(outputs)).
    fn reconcile_clean(&mut self) {
        for (out, hold) in self.outputs.iter().zip(self.clean_holds.iter_mut()) {
            let needs = out.bus == PictureBus::Clean
                || out
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.take.bus == Some(PictureBus::Clean));
            if !needs {
                *hold = None;
            }
        }
    }

    /// Drain the take mailbox: at most [`TAKE_MAILBOX`] messages (takes and
    /// sets combined) per tick, so a producer refilling it concurrently can
    /// never starve the rest of the tick (review C-1). Ops deferred behind a
    /// set the clock owns run first, once that set resolved.
    fn drain_takes(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        self.run_deferred(tick, dispatcher);
        self.drain_mailbox(tick, dispatcher);
        self.retry_followers(tick);
        for take in std::mem::take(&mut self.follower_takes) {
            self.process_take(take, tick, dispatcher);
        }
    }

    fn drain_mailbox(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        for _ in 0..TAKE_MAILBOX {
            match self.takes.try_recv() {
                Ok(RouterMsg::Take(take)) => self.process_take(take, tick, dispatcher),
                Ok(RouterMsg::Set(set)) => self.admit_set(set, tick, dispatcher),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return,
            }
            #[cfg(test)]
            {
                self.takes_drained = self.takes_drained.saturating_add(1);
                if let Some(hook) = self.drain_hook.as_mut() {
                    hook();
                }
            }
        }
    }

    /// One single take from the mailbox (or deferred).
    pub(super) fn process_take(
        &mut self,
        take: OutputTake,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        let index = take.output_index;
        let internal = take.operation_id.starts_with(FOLLOWER_OP);
        if self.parent_of(index).is_some() && !internal {
            // A follower is never addressed from outside.
            let _ = self.outcomes.try_send(TakeOutcome {
                operation_id: take.operation_id,
                output_index: index,
                tick,
                outcome: TakeResult::Refused(RefuseReason::Unroutable),
                bus: PictureBus::Program,
                audio: None,
            });
            return;
        }
        if let Some(bus) = &take.bus {
            if self.stale_resolution(bus) {
                let refused = TakeResult::Refused(RefuseReason::Unroutable);
                self.emit(take.operation_id, index, tick, refused);
                return;
            }
            if !internal {
                self.follow_take(index, bus, tick);
            }
        }
        // Newest wins over an older deferred op on this output; while a set
        // the clock owns holds the output, this take is deferred too.
        self.supersede_deferred(&[index], tick);
        if self.output_owned(index, dispatcher) {
            self.defer(sets::DeferredOp::Take(take));
            return;
        }
        // A boot take enters its retry window; an operator take on the
        // same output replaces the boot intent for good. One slot per
        // output, allocated on the first take (bounded by the outputs).
        if self.boot.slots.len() < self.outputs.len() {
            self.boot.slots.resize_with(self.outputs.len(), || None);
        }
        // Any later take on the output replaces a queued boot audio too.
        self.boot.audio_after.retain(|b| b.output_index != index);
        if let Some(slot) = self.boot.slots.get_mut(index) {
            *slot = is_boot_video_take(&take.operation_id).then(|| BootRetry {
                take: take.clone(),
                issued: tick,
                due: None,
            });
        }
        let needs_switcher = matches!(take.bus, Some(PictureBus::Preview | PictureBus::Clean));
        // §7 rule 1, checked again here (the plan's answer can be stale):
        // a layout not composing yet needs a free aux canvas.
        if let Some(PictureBus::Layout(layout)) = &take.bus {
            if !self.history_fits(std::iter::once(layout))
                || !self.admit_aux_canvas(layout, take.output_index, dispatcher)
            {
                self.emit(
                    take.operation_id,
                    take.output_index,
                    tick,
                    TakeResult::Refused(RefuseReason::Capacity),
                );
                return;
            }
            self.remember_state(LayoutChange::Edited(layout.clone()));
            // Follow an edited body only after both capacity checks pass.
            let _ = self.refresh_layout_body(layout, tick);
        }
        // Audio rides the output's program-audio slot (§5.5): a run
        // without program audio, or an output without that slot (NDI,
        // AES67, display), cannot take an audio choice.
        let audio_ok =
            take.audio.is_none() || (self.audio.is_some() && dispatcher.has_program_audio(index));
        // The one admission point (review H3): the take holds a Clean
        // reservation from here on, or it is refused.
        let clean_refused = take.bus == Some(PictureBus::Clean) && !self.hold_clean(index);
        let routable = index < self.outputs.len()
            && !clean_refused
            && (!needs_switcher || self.cfg.has_preview)
            && (take.bus.is_some() || take.audio.is_some())
            && audio_ok;
        if !routable {
            self.emit(
                take.operation_id,
                index,
                tick,
                TakeResult::Refused(RefuseReason::Unroutable),
            );
            return;
        }
        // A member of a set the clock already owns (applying or committed
        // at its tick) is never split: the take waits until the set
        // resolves (review A-1).
        if let Some(group) = self.group_of(index) {
            if !self.try_supersede_set(group, dispatcher) {
                self.defer(sets::DeferredOp::Take(take));
                return;
            }
        }
        self.supersede(index, tick, dispatcher);
        if let Some(bus) = take.bus.as_ref() {
            self.pass_take_started(index, bus);
        }
        let audio_only = take.bus.is_none();
        let Some(out) = self.outputs.get_mut(index) else {
            return;
        };
        out.pending = Some(Pending {
            refresh: None,
            take,
            started: tick,
            phase: Phase::Priming,
            group: None,
        });
        self.dirty = true;
        if audio_only {
            // Adopted at this drain tick: no fresh gate for audio (a
            // source without audio is silence, §5.1).
            self.start_audio_take(index, tick, dispatcher);
        }
    }

    /// Start the pending take's audio change on the output's current video
    /// bus (an audio-only take, or a combined take whose video is already
    /// on air).
    fn start_audio_take(&mut self, index: usize, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let Some((choice, bus)) = self.outputs.get(index).and_then(|o| {
            o.pending
                .as_ref()
                .and_then(|p| p.take.audio.clone())
                .map(|c| (c, o.bus.clone()))
        }) else {
            return;
        };
        let started = self.audio.as_mut().map_or(AudioTakeStart::Refused, |a| {
            a.take_audio(index, choice, &bus, tick, dispatcher)
        });
        match started {
            AudioTakeStart::Unchanged => {
                if let Some(p) = self.outputs.get_mut(index).and_then(|o| o.pending.take()) {
                    self.emit(p.take.operation_id, index, tick, TakeResult::Applied);
                }
            }
            AudioTakeStart::Refused => {
                self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
            }
            AudioTakeStart::Started => {
                if let Some(p) = self.outputs.get_mut(index).and_then(|o| o.pending.as_mut()) {
                    p.phase = Phase::AudioMoving {
                        deadline: tick.saturating_add(TAKE_PRIME_DEADLINE_TICKS),
                    };
                }
            }
        }
    }

    /// The pending take ended without applying: undo its audio (restore the
    /// choice; audio already scheduled fades back).
    fn abandon_audio(
        &mut self,
        index: usize,
        phase: Phase,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        let bus = self
            .outputs
            .get(index)
            .map_or(PictureBus::Program, |o| o.bus.clone());
        if let Some(audio) = self.audio.as_mut() {
            if matches!(phase, Phase::AudioMoving { .. }) {
                audio.finish_take(index, false, &bus, tick, dispatcher);
            } else {
                audio.video_refused(index, tick, dispatcher);
                // The output stays on a layout that may have been edited
                // while the move was pending: follow its current body.
                if matches!(bus, PictureBus::Layout(_)) {
                    audio.fallback(index, &bus, tick, None, dispatcher);
                }
            }
        }
    }

    /// Replace a pending take: the old one is Superseded, an in-dispatcher
    /// move is cancelled by re-asserting the current key.
    fn supersede(&mut self, index: usize, tick: u64, dispatcher: &mut RenditionDispatcher) {
        // A member of an atomic set: the set is superseded as a whole.
        if let Some(group) = self.group_of(index) {
            self.end_set(group, TakeResult::Superseded, tick, dispatcher);
            return;
        }
        self.cancel_single(index, tick, dispatcher, TakeResult::Superseded);
    }

    fn cancel_single(
        &mut self,
        index: usize,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
        result: TakeResult,
    ) {
        let Some(old) = self.outputs.get_mut(index).and_then(|o| o.pending.take()) else {
            return;
        };
        if matches!(old.phase, Phase::Moving(_)) {
            self.cancel_dispatcher_move(index, dispatcher, tick);
        }
        self.abandon_audio(index, old.phase, tick, dispatcher);
        if let Phase::Opening(id) = old.phase {
            if let Some(open) = self.opens.get_mut(&id) {
                open.waiter = None;
            }
        }
        self.emit(old.take.operation_id, index, tick, result);
    }

    /// [`Self::supersede`] only a take whose dispatcher move is in flight
    /// (`Moving`): a fallback replaces that move. A take still priming,
    /// opening or warming stays valid from the output's new feed.
    fn supersede_move(&mut self, index: usize, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let moving = self
            .outputs
            .get(index)
            .and_then(|o| o.pending.as_ref())
            .is_some_and(|p| matches!(p.phase, Phase::Moving(_)));
        if moving {
            self.supersede(index, tick, dispatcher);
        }
    }

    /// Cancel the output's pending dispatcher move by re-asserting its
    /// current key. When that key is already failed/retired (its fallback is
    /// on the way), the rebind is refused and the old move would stay
    /// pending and could land later with no take (#330 item 4): cancel it
    /// directly instead, and count it.
    fn cancel_dispatcher_move(
        &mut self,
        index: usize,
        dispatcher: &mut RenditionDispatcher,
        tick: u64,
    ) {
        let Some(key) = self.outputs.get(index).map(|o| o.key) else {
            return;
        };
        if let Err(error) = dispatcher.rebind_video(index, key, tick, 1) {
            self.move_cancel_failures = self.move_cancel_failures.saturating_add(1);
            self.dirty = true;
            let cancelled = dispatcher.cancel_video_move(index);
            tracing::warn!(
                output = index,
                key,
                ?error,
                cancelled,
                "routing: could not re-assert the current key; pending move cancelled directly"
            );
        }
    }

    /// The picture bus a video key carries (`None`: unknown, e.g. closed).
    /// A live key's own bus wins (review M-3): a
    /// reformat key becomes an output's base key while rendering a source,
    /// PVW or Clean, so membership in `base_keys` alone must not report it
    /// as Program.
    fn bus_of_key(&self, key: usize) -> Option<PictureBus> {
        if let Some(d) = self.dynamic.iter().find(|d| d.key == key) {
            return Some(d.bus.clone());
        }
        if let Some(bus) = self.pass.bus_of_key(key) {
            return Some(bus);
        }
        self.cfg
            .base_keys
            .contains(&key)
            .then_some(PictureBus::Program)
    }

    /// A pending take whose dispatcher move vanished without an Applied or
    /// Refused (a newer rebind replaced it): settle it as Superseded so it
    /// never strands (#330 item 3, defensive).
    fn settle_stranded(&mut self, index: usize, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let stranded = self
            .outputs
            .get(index)
            .and_then(|o| o.pending.as_ref())
            .and_then(|p| match p.phase {
                Phase::Moving(k) => Some(k),
                _ => None,
            })
            .is_some_and(|k| dispatcher.pending_video_move(index) != Some(k));
        if !stranded {
            return;
        }
        if let Some(group) = self.group_of(index) {
            self.end_set(group, TakeResult::Superseded, tick, dispatcher);
            return;
        }
        if let Some(old) = self.outputs.get_mut(index).and_then(|o| o.pending.take()) {
            self.abandon_audio(index, old.phase, tick, dispatcher);
            self.emit(old.take.operation_id, index, tick, TakeResult::Superseded);
        }
    }

    fn drain_opens(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        while let Ok(result) = self.open_rx.try_recv() {
            if self.pass.owns_open(result.id) {
                self.passthrough_opened(result.id, result.encoder, result.status, tick, dispatcher);
                continue;
            }
            let Some(open) = self.remove_open(result.id) else {
                // Late (deadline passed): never used.
                if let Ok(encoder) = result.encoder {
                    self.reap(Reap::Encoder(encoder));
                }
                continue;
            };
            self.dirty = true;
            if open.reformat {
                self.reformat_opened(result.id, &open, result.encoder, tick, dispatcher);
                continue;
            }
            if let Some(index) = open.bridge_for {
                let key = match result.encoder {
                    Ok(encoder) if tick < open.deadline => {
                        self.register_live_key(&open, encoder, tick, dispatcher)
                    }
                    Ok(encoder) => {
                        self.reap(Reap::Encoder(encoder));
                        None
                    }
                    // A full GPU keeps the bridge on the slate. Any other
                    // open failure does too: the key returns by itself.
                    Err(OpenError::GpuFull | OpenError::Failed(_)) => None,
                };
                self.bridge_opened(index, key, tick);
                continue;
            }
            let waiter = open.waiter;
            let refuse =
                |router: &mut Self, dispatcher: &mut RenditionDispatcher, reason: RefuseReason| {
                    if let Some(index) = waiter {
                        router.refuse_pending(index, tick, reason, dispatcher);
                    }
                };
            let encoder = match result.encoder {
                Ok(encoder) => encoder,
                // Only a full GPU encoder is capacity. A missing codec, a
                // lost device, or a panicking open stays encoder-not-ready.
                Err(OpenError::GpuFull) => {
                    refuse(self, dispatcher, RefuseReason::Capacity);
                    continue;
                }
                Err(OpenError::Failed(_)) => {
                    refuse(self, dispatcher, RefuseReason::EncoderNotReady);
                    continue;
                }
            };
            // Register the key only while the take still waits for exactly
            // this open within its deadline; otherwise the encoder never
            // takes a dispatcher slot.
            let waiting = waiter.filter(|&index| {
                self.outputs
                    .get(index)
                    .and_then(|o| o.pending.as_ref())
                    .is_some_and(|p| p.phase == Phase::Opening(result.id))
            });
            let Some(index) = waiting.filter(|_| tick < open.deadline) else {
                self.reap(Reap::Encoder(encoder));
                if waiting.is_some() {
                    // The open landed after the take's deadline. That is a
                    // failed open, not a full GPU.
                    refuse(self, dispatcher, RefuseReason::EncoderNotReady);
                }
                continue;
            };
            let Some(key) = self.register_live_key(&open, encoder, tick, dispatcher) else {
                refuse(self, dispatcher, RefuseReason::EncoderNotReady);
                continue;
            };
            // The first offer (frame T, an IDR) is made by `feed` this same
            // tick, after the key exists. The move is requested once the key's
            // first window has been dispatched (see `Phase::Warming`).
            if let Some(p) = self.outputs.get_mut(index).and_then(|o| o.pending.as_mut()) {
                p.phase = Phase::Warming {
                    key,
                    deadline: open.deadline,
                };
            }
        }
    }

    /// Register an opened live encoder as a dynamic key (dispatcher key,
    /// worker, linger state) and return its dispatcher key; `None` when it
    /// could not be registered (the encoder is reaped).
    fn register_live_key(
        &mut self,
        open: &PendingOpen,
        mut encoder: Box<dyn LiveEncoder>,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) -> Option<usize> {
        let tb = encoder.time_base();
        encoder.start_at(tick);
        let gate = encoder.move_gate();
        let Ok(key) = dispatcher.add_video_key(
            DtsTimeBase {
                num: tb.num,
                den: tb.den,
            },
            gate,
        ) else {
            self.reap(Reap::Encoder(encoder));
            return None;
        };
        if let Some(params) = encoder.parameter_sets() {
            let _ = dispatcher.set_parameter_sets(key, params);
        }
        let force_at = Arc::new(AtomicU64::new(NO_FORCE));
        let formatted = encoder.formatted_tap();
        let worker = GapFill {
            inner: encoder,
            force_at: Arc::clone(&force_at),
            next: None,
            last: None,
        };
        let lost = Arc::new(AtomicBool::new(false));
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        let spawned =
            self.spawn_live_worker(key, generation, tb, Box::new(worker), Arc::clone(&lost));
        let Ok(worker) = spawned else {
            let _ = dispatcher.retire_video_key(key);
            return None;
        };
        self.last_forced.insert(key, tick);
        self.push_key(DynamicKey {
            formatted,
            bus: open.bus.clone(),
            format: open.format,
            settings: open.settings,
            reset: open.reset.clone(),
            reformat: false,
            pinned_for: None,
            key,
            worker: Some(worker),
            force_at,
            principal: open.principal.clone(),
            linger_deadline: None,
            lingering_since: tick,
            last_fed: None,
            last_aux_tick: None,
            layout_start: None,
            seen_event: false,
            lost,
            generation,
            silent: 0,
            starved: 0,
            refused_this_tick: false,
            reported_degraded: false,
        });
        Some(key)
    }

    /// An open whose take was superseded (no waiter) and whose result never
    /// arrived releases its capacity at its deadline, like a waited one
    /// (#330: otherwise a wedged open leaked an encoder session forever).
    /// A result arriving later goes to the reaper (`drain_opens`).
    fn expire_orphan_opens(&mut self, tick: u64) {
        let before = self.opens.len();
        self.opens
            .retain(|_, o| o.waiter.is_some() || tick < o.deadline);
        if self.opens.len() != before {
            self.dirty = true;
            self.holdings_dirty = true;
        }
    }

    /// Spawn a live-opened worker whose event sink never blocks: a full
    /// consumer queue drops the event, counts it and marks the key `lost`
    /// (every later event of that worker is dropped too, so the dispatcher
    /// never sees a stream with a hole); a closed queue ends the worker.
    fn spawn_live_worker(
        &self,
        key: usize,
        generation: u64,
        tb: Rational,
        worker: Box<dyn VideoEncodeWorker>,
        lost: Arc<AtomicBool>,
    ) -> Result<RenditionWorker, PipelineError> {
        let tx = self.dyn_tx.clone();
        let dropped = Arc::clone(&self.dyn_dropped);
        RenditionWorker::spawn(key, self.cfg.cadence, tb, worker, move |event| {
            if lost.load(Ordering::Acquire) {
                dropped.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            match tx.try_send((generation, event)) {
                Ok(()) => Ok(()),
                Err(TrySendError::Full(_)) => {
                    lost.store(true, Ordering::Release);
                    dropped.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
                Err(TrySendError::Disconnected(_)) => Err(PipelineError::Output {
                    kind: "routing-worker",
                    reason: "routing consumer ended".to_owned(),
                }),
            }
        })
    }

    fn refuse_pending(
        &mut self,
        index: usize,
        tick: u64,
        reason: RefuseReason,
        dispatcher: &mut RenditionDispatcher,
    ) {
        // A member of an atomic set: every member gets the same refusal.
        if let Some(group) = self.group_of(index) {
            self.end_set(group, TakeResult::Refused(reason), tick, dispatcher);
            return;
        }
        let phase = self
            .outputs
            .get(index)
            .and_then(|o| o.pending.as_ref())
            .map(|p| p.phase);
        if let Some(phase) = phase {
            self.abandon_audio(index, phase, tick, dispatcher);
        }
        if let Some(p) = self.outputs.get_mut(index).and_then(|o| o.pending.take()) {
            self.emit(
                p.take.operation_id,
                index,
                tick,
                TakeResult::Refused(reason),
            );
        }
    }

    /// The video move of output `index` landed on `landed`. A layout edited
    /// while the move was in flight: the audio scheduled with the move
    /// followed the old body's attribute, so follow the body that landed (a
    /// no-op when it resolves the same).
    fn audio_applied(
        &mut self,
        index: usize,
        scheduled: Option<&PictureBus>,
        landed: &PictureBus,
        at: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        let Some(audio) = self.audio.as_mut() else {
            return;
        };
        audio.video_applied(index, landed);
        if matches!(
            (scheduled, landed),
            (Some(PictureBus::Layout(_)), PictureBus::Layout(_))
        ) {
            audio.fallback(index, landed, at, None, dispatcher);
        }
    }

    /// A dispatcher move was refused: a reformat's forced move refuses the
    /// reformat; a take's move refuses the take.
    fn move_refused(
        &mut self,
        output_index: usize,
        reason: MoveRefusal,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        if self.reformat_move_refused(output_index, tick, dispatcher) {
            return;
        }
        if self.passthrough_move_refused(output_index, tick) {
            return;
        }
        let moving = self
            .outputs
            .get(output_index)
            .and_then(|o| o.pending.as_ref())
            .is_some_and(|p| matches!(p.phase, Phase::Moving(_)));
        if moving {
            let reason = match reason {
                MoveRefusal::FormatMismatch => RefuseReason::FormatMismatch,
                MoveRefusal::EncoderNotReady | MoveRefusal::NoGate => RefuseReason::EncoderNotReady,
            };
            self.refuse_pending(output_index, tick, reason, dispatcher);
        }
    }

    fn drain_moves(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let mut superseded: Vec<usize> = Vec::new();
        for outcome in dispatcher.take_move_outcomes() {
            match outcome {
                MoveOutcome::Applied {
                    output_index,
                    key,
                    tick: at,
                    parameter_sets_changed,
                } => {
                    if parameter_sets_changed {
                        self.parameter_set_changes = self.parameter_set_changes.saturating_add(1);
                        self.dirty = true;
                    }
                    if self.reformat_applied(output_index, key, at, dispatcher)
                        || self.passthrough_applied(output_index, key, at, dispatcher)
                    {
                        continue;
                    }
                    let Some(out) = self.outputs.get_mut(output_index) else {
                        continue;
                    };
                    let expected = matches!(out.pending.as_ref().map(|p| p.phase), Some(Phase::Moving(k)) if k == key);
                    if expected {
                        if let Some(p) = out.pending.take() {
                            let (operation_id, scheduled) = out.land(key, at, p);
                            let landed = out.bus.clone();
                            self.audio_applied(
                                output_index,
                                scheduled.as_ref(),
                                &landed,
                                at,
                                dispatcher,
                            );
                            self.emit(operation_id, output_index, at, TakeResult::Applied);
                        }
                    } else if out.key != key {
                        // A fallback (or a stale, uncancelled) move landing
                        // with no take pending for it: the bus follows the
                        // key, so `key` and `bus` never disagree (#330 item
                        // 4). An unknown key (already closed) is left to its
                        // own Fallback.
                        if let Some(bus) = self.bus_of_key(key) {
                            if let Some(out) = self.outputs.get_mut(output_index) {
                                out.bus = bus;
                                out.key = key;
                                out.since = at;
                            }
                            self.count_unrequested(output_index, UnrequestedReason::KeyMove);
                            self.dirty = true;
                        }
                    }
                }
                MoveOutcome::Refused {
                    output_index,
                    reason,
                } => self.move_refused(output_index, reason, tick, dispatcher),
                MoveOutcome::Superseded { output_index } => superseded.push(output_index),
                MoveOutcome::AudioFallback { output_index } => {
                    self.count_unrequested(output_index, UnrequestedReason::AudioFallback);
                }
                MoveOutcome::AudioApplied { .. } | MoveOutcome::AudioRefused { .. } => {
                    if let Some(audio) = self.audio.as_mut() {
                        audio.on_outcome(&outcome, dispatcher);
                    }
                    self.dirty = true;
                }
                MoveOutcome::Fallback { output_index } => {
                    self.count_unrequested(output_index, UnrequestedReason::Fallback);
                    self.pass_fell_back(output_index, dispatcher);
                    if let Some(out) = self.outputs.get_mut(output_index) {
                        out.bus = PictureBus::Program;
                        out.key = self
                            .cfg
                            .base_keys
                            .get(output_index)
                            .copied()
                            .unwrap_or(out.key);
                        out.since = tick;
                    }
                    // A take whose dispatcher move is in flight is settled
                    // (Superseded, its audio restored) and the move cancelled,
                    // before the audio falls back (#330 item 3).
                    self.supersede_move(output_index, tick, dispatcher);
                    if let Some(audio) = self.audio.as_mut() {
                        audio.fallback(output_index, &PictureBus::Program, tick, None, dispatcher);
                    }
                    self.emit(
                        String::new(),
                        output_index,
                        tick,
                        TakeResult::Fallback(FallbackReason::EncoderFailed),
                    );
                }
            }
        }
        // Decided after the whole batch: an Applied/Refused later in it has
        // already settled the take.
        for index in superseded {
            self.settle_stranded(index, tick, dispatcher);
        }
    }

    /// Lag rule and aux failure: move every output on a held bus to Program.
    /// The aux thread failing moves only the buses it composes: Clean is fed
    /// by the bake consumer itself and stays.
    fn check_aux(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let failed = self.aux.failed.load(Ordering::Acquire);
        let fallen: Vec<FeedKey> = self
            .health
            .iter_mut()
            .filter(|((bus, _), h)| {
                let aux_failed = failed && aux_composed(bus);
                !h.fallen && (aux_failed || h.held >= FALLBACK_AFTER_TICKS)
            })
            .map(|(bus, h)| {
                h.fallen = true;
                bus.clone()
            })
            .collect();
        for key in fallen {
            self.fall_back_feed(&key, tick, dispatcher);
        }
    }

    /// Move every output on `feed` back to Program at an IDR (an unrequested
    /// fallback, outcome `fallback:aux-failed`).
    fn fall_back_feed(&mut self, feed: &FeedKey, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let (bus, format) = feed;
        for index in 0..self.outputs.len() {
            let on_bus = self.outputs.get(index).is_some_and(|o| o.bus == *bus)
                && self.feed_key(index, bus).1 == *format;
            if !on_bus {
                continue;
            }
            let Some(&base) = self.cfg.base_keys.get(index) else {
                continue;
            };
            // #342 B3 x #383: the output's base key can be its own reformat
            // key, opened ON this very feed (a reset while on a layout or
            // source). Falling back onto it would keep the fallen feed on air
            // (a deleted layout composed by a pinned key). It is re-keyed to
            // Program instead: the same canvas-sized picture its worker
            // already converts to the output's format (sources/PVW, keyed at
            // a feed format, never reach here: their reset key is not a
            // canvas reader), fed by the bake consumer from the next tick.
            if let Some(d) = self
                .dynamic
                .iter_mut()
                .find(|d| d.key == base && d.bus == *bus && d.pinned_for == Some(index))
            {
                d.bus = PictureBus::Program;
                d.format = None;
                d.last_aux_tick = None;
                self.dirty = true;
            }
            // A take whose dispatcher move is in flight is settled first
            // (Superseded, audio restored): the forced rebind replaces
            // that move, which would otherwise strand it forever (#330
            // item 3).
            self.supersede_move(index, tick, dispatcher);
            let windows = self.request_idr(base, tick);
            // A fallback: the routed feed is gone, so it is never refused
            // for a format mismatch (an out-of-band output takes a loss).
            if dispatcher
                .rebind_video_forced(index, base, tick, windows)
                .is_ok()
            {
                if let Some(out) = self.outputs.get_mut(index) {
                    out.bus = PictureBus::Program;
                }
                if let Some(audio) = self.audio.as_mut() {
                    audio.fallback(index, &PictureBus::Program, tick, Some(base), dispatcher);
                }
                self.emit(
                    String::new(),
                    index,
                    tick,
                    TakeResult::Fallback(FallbackReason::AuxFailed),
                );
            }
        }
    }

    /// Ask `key` for an IDR at `tick` within the per-key floor; returns the
    /// number of windows the move may wait.
    fn request_idr(&mut self, key: usize, tick: u64) -> u32 {
        let last = self.last_forced.get(&key).copied();
        if last.is_none_or(|l| tick.saturating_sub(l) >= FORCE_FLOOR_TICKS) {
            let cell = self.cfg.base_force.get(key).or_else(|| {
                self.dynamic
                    .iter()
                    .find(|d| d.key == key)
                    .map(|d| &d.force_at)
            });
            if let Some(cell) = cell {
                cell.store(tick, Ordering::Release);
                self.last_forced.insert(key, tick);
                return 3;
            }
        }
        self.cfg.gop.saturating_add(3)
    }

    /// The tick and the age of the feed's newest picture.
    fn slot_age(&self, feed: &FeedKey, tick: u64) -> Option<(u64, u64)> {
        let frame = self.feeds.get(feed)?.slot.latest.load()?;
        Some((frame.tick, tick.checked_sub(frame.tick)?))
    }

    fn slot_fresh(&self, feed: &FeedKey, tick: u64) -> bool {
        // A halved aux cadence (§7 back-off) composes every second tick: a
        // picture one tick older is still on time.
        let lag = if self.aux.halved.load(Ordering::Relaxed) {
            2
        } else {
            1
        };
        self.slot_age(feed, tick).is_some_and(|(_, age)| age <= lag)
    }

    /// Whether the feed composes, only late (#745): its picture is of a tick
    /// since the take began. The last picture of an aux thread that stopped
    /// never is, however recent. Not for Preview: a late picture there can be
    /// of the selection before.
    fn slot_late(&self, feed: &FeedKey, tick: u64, started: u64) -> bool {
        feed.0 != PictureBus::Preview
            && self
                .slot_age(feed, tick)
                .is_some_and(|(of, age)| of >= started && age <= TAKE_FRESH_LAG_TICKS)
    }

    fn feed_fresh(&self, feed: &FeedKey, tick: u64, pts: MediaTime, started: u64) -> bool {
        let bus = &feed.0;
        let composing = || {
            !self.aux.failed.load(Ordering::Acquire)
                && (self.slot_fresh(feed, tick) || self.slot_late(feed, tick, started))
        };
        let source: Option<Arc<str>> = match bus {
            // Program and Clean are always fresh (§4.5): both come from the
            // bake consumer's own Program canvas.
            PictureBus::Program | PictureBus::Clean => return true,
            PictureBus::Source(id) => Some(Arc::from(id.as_str())),
            PictureBus::Cell(binding) => Some(Arc::from(binding.input.as_str())),
            PictureBus::Preview => self.aux.preview_selection.as_ref().and_then(|s| s.load()),
            // A layout is fresh once its canvas is composing: a dead cell
            // shows its slate, so a layout never waits on one source.
            PictureBus::Layout(_) => {
                return composing();
            }
        };
        let live = source
            .and_then(|id| (self.aux.stores)(&id))
            .is_some_and(|store: Arc<TileStore<Nv12Image>>| store.state_at(pts).is_live());
        live && composing()
    }

    #[allow(clippy::too_many_lines)]
    // reason: one per-output phase match (Priming/Opening/Warming/Ready/
    // Moving); the set-member arms (#308) are two-line branches into
    // `output_routing_sets`, and splitting the match would scatter the
    // single take state machine.
    fn advance_takes(&mut self, tick: u64, pts: MediaTime, dispatcher: &mut RenditionDispatcher) {
        for index in 0..self.outputs.len() {
            let Some((bus, choice, started, phase, principal, group)) =
                self.outputs.get(index).and_then(|o| {
                    o.pending.as_ref().map(|p| {
                        (
                            p.take.bus.clone(),
                            p.take.audio.clone(),
                            p.started,
                            p.phase,
                            p.take.principal.clone(),
                            p.group,
                        )
                    })
                })
            else {
                continue;
            };
            if let Phase::AudioMoving { deadline } = phase {
                self.advance_audio_take(index, tick, deadline, dispatcher);
                continue;
            }
            let Some(bus) = bus else {
                continue;
            };
            match phase {
                Phase::Moving(_) | Phase::AudioMoving { .. } => {}
                Phase::Ready { key } => {
                    if dispatcher.is_key_failed(key) {
                        self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
                    }
                }
                Phase::Warming { key, deadline } => {
                    let seen = self
                        .dynamic
                        .iter()
                        .find(|d| d.key == key)
                        .map(|d| d.seen_event);
                    if tick >= deadline || seen.is_none() || dispatcher.is_key_failed(key) {
                        self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
                    } else if seen == Some(true) && group.is_some() {
                        // A set member never moves alone: it parks warm.
                        self.member_ready(index, key);
                    } else if seen == Some(true) {
                        if let Some(audio) = self.audio.as_mut() {
                            audio.admit(index, &bus, choice.as_ref(), tick, dispatcher);
                            if !audio.move_has_audio_capacity(index, &bus, choice.as_ref()) {
                                self.refuse_pending(
                                    index,
                                    tick,
                                    RefuseReason::EncoderNotReady,
                                    dispatcher,
                                );
                                continue;
                            }
                        }
                        // The key has no subscriber yet: an IDR on it costs no
                        // viewer anything, so the warm-up force skips the floor.
                        let at = tick.saturating_add(1);
                        if let Some(d) = self.dynamic.iter().find(|d| d.key == key) {
                            d.force_at.store(at, Ordering::Release);
                        }
                        self.last_forced.insert(key, at);
                        let windows = self.cfg.gop.saturating_add(3);
                        if dispatcher.rebind_video(index, key, at, windows).is_ok() {
                            if let Some(p) =
                                self.outputs.get_mut(index).and_then(|o| o.pending.as_mut())
                            {
                                p.phase = Phase::Moving(key);
                            }
                            if self.audio.as_mut().is_some_and(|audio| {
                                !audio.follow(index, &bus, choice, at, Some(key), dispatcher)
                            }) {
                                dispatcher.cancel_video_move(index);
                                self.refuse_pending(
                                    index,
                                    tick,
                                    RefuseReason::EncoderNotReady,
                                    dispatcher,
                                );
                            }
                        } else {
                            self.refuse_pending(
                                index,
                                tick,
                                RefuseReason::EncoderNotReady,
                                dispatcher,
                            );
                        }
                    }
                }
                Phase::Opening(id) => {
                    let late = self.opens.get(&id).is_none_or(|o| tick >= o.deadline);
                    if late {
                        // The result, if it ever comes, goes to the reaper.
                        self.remove_open(id);
                        self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
                    }
                }
                Phase::Priming => {
                    let current = self.outputs.get(index).map(|o| o.bus.clone());
                    let mut choice = choice;
                    if choice.is_none() && current.as_ref() == Some(&bus) {
                        // A re-take of the feed on air (alone or in a set)
                        // re-asserts the output's own audio choice: an audio
                        // bus that failed back to the program mix (an
                        // unrequested fallback) is opened again, so the
                        // output carries what this take requested. Unchanged
                        // audio applies at once; a set switches it at its
                        // tick like any member's audio change (review A-3).
                        let own = self.audio.as_ref().map(|a| a.choice(index));
                        if let (Some(own), Some(p)) = (
                            own,
                            self.outputs.get_mut(index).and_then(|o| o.pending.as_mut()),
                        ) {
                            p.take.audio = Some(own.clone());
                            choice = Some(own);
                        }
                    }
                    if group.is_some() && current.as_ref() == Some(&bus) {
                        // A no-op member: already on air, it lands with the
                        // set. An audio change it carries is admitted (its
                        // private bus opened and warming) now, so it can
                        // switch at the set's tick (review A-3).
                        if choice.is_some() {
                            if let Some(audio) = self.audio.as_mut() {
                                audio.admit(index, &bus, choice.as_ref(), tick, dispatcher);
                            }
                        }
                        let key = self.outputs.get(index).map_or(0, |o| o.key);
                        self.member_ready(index, key);
                        continue;
                    }
                    if current.as_ref() == Some(&bus) {
                        self.cancel_dispatcher_move(index, dispatcher, tick);
                        if choice.is_some() {
                            // The video is already on air: the audio alone.
                            self.start_audio_take(index, tick, dispatcher);
                        } else if let Some(p) =
                            self.outputs.get_mut(index).and_then(|o| o.pending.take())
                        {
                            self.emit(p.take.operation_id, index, tick, TakeResult::Applied);
                        }
                        continue;
                    }
                    let feed = self.feed_key(index, &bus);
                    if !self.feed_fresh(&feed, tick, pts, started) {
                        if tick.saturating_sub(started) >= TAKE_PRIME_DEADLINE_TICKS {
                            self.refuse_pending(
                                index,
                                tick,
                                RefuseReason::FeedNotFresh,
                                dispatcher,
                            );
                        }
                        continue;
                    }
                    if self.wait_for_shared_open(index, &bus, started, tick, dispatcher) {
                        continue;
                    }
                    if group.is_some() {
                        self.member_start(
                            index,
                            &bus,
                            choice.as_ref(),
                            &principal,
                            tick,
                            dispatcher,
                        );
                        continue;
                    }
                    self.start_move(index, &bus, choice.as_ref(), &principal, tick, dispatcher);
                }
            }
        }
    }

    /// Encode once per (bus, settings) (§4.3): while an open for the same
    /// key is in flight, the take waits for it and then reuses its encoder
    /// (#330: two takes opened two encoders). Returns `true` while waiting;
    /// the wait is bounded by [`OPEN_DEADLINE_TICKS`].
    fn wait_for_shared_open(
        &mut self,
        index: usize,
        bus: &PictureBus,
        started: u64,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) -> bool {
        let Some(out) = self.outputs.get(index) else {
            return false;
        };
        let in_flight = self.opens.values().any(|o| {
            o.bus == *bus && o.settings == out.settings && o.reset == out.reset && !o.reformat
        });
        if in_flight && tick.saturating_sub(started) >= OPEN_DEADLINE_TICKS {
            self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
        }
        in_flight
    }

    /// An audio-only take in flight: applied once on air (the tick whose
    /// block holds `G`), refused when its bus fails or at `deadline`.
    fn advance_audio_take(
        &mut self,
        index: usize,
        tick: u64,
        deadline: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        let progress = self
            .audio
            .as_ref()
            .map_or(AudioTakeProgress::Failed, |a| a.take_progress(index));
        match progress {
            AudioTakeProgress::Done(g) => {
                let bus = self
                    .outputs
                    .get(index)
                    .map_or(PictureBus::Program, |o| o.bus.clone());
                let at = self.audio.as_mut().map_or(tick, |a| {
                    a.finish_take(index, true, &bus, tick, dispatcher);
                    a.tick_of_sample(g)
                });
                if let Some(p) = self.outputs.get_mut(index).and_then(|o| o.pending.take()) {
                    self.emit(p.take.operation_id, index, at, TakeResult::Applied);
                }
            }
            AudioTakeProgress::Failed => {
                self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
            }
            AudioTakeProgress::Waiting => {
                if tick >= deadline {
                    self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    // reason: the single take admission (reuse, admission, open); D2b added
    // only the open request's passthrough field.
    fn start_move(
        &mut self,
        index: usize,
        bus: &PictureBus,
        choice: Option<&AudioChoice>,
        principal: &str,
        tick: u64,
        dispatcher: &mut RenditionDispatcher,
    ) {
        let (Some(&base), Some(out)) = (self.cfg.base_keys.get(index), self.outputs.get(index))
        else {
            return;
        };
        // The output's encoder settings (review M-2): its rendition settings
        // index plus, after a live reset, that reset's ad-hoc settings. The
        // base key is only Program's encoder. Its feed is (bus, format) for
        // a routed source/PVW, the canvas picture for Clean.
        let settings = out.settings;
        let reset = out.reset.clone();
        let (_, format) = self.feed_key(index, bus);
        // Take admission: open the output's private audio bus before the
        // video move (§5.2), so it is warm at the grid boundary G.
        if let Some(audio) = self.audio.as_mut() {
            audio.admit(index, bus, choice, tick, dispatcher);
            if !audio.move_has_audio_capacity(index, bus, choice) {
                self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
                return;
            }
        }
        let existing = if *bus == PictureBus::Program {
            Some(base)
        } else {
            self.dynamic
                .iter()
                .find(|d| {
                    d.bus == *bus
                        && d.format == format
                        && d.settings == settings
                        && d.reset == reset
                        && !d.reformat
                        && !dispatcher.is_key_failed(d.key)
                })
                .map(|d| d.key)
        };
        if let Some(key) = existing {
            let windows = self.request_idr(key, tick);
            let set = |router: &mut Self, phase| {
                if let Some(p) = router
                    .outputs
                    .get_mut(index)
                    .and_then(|o| o.pending.as_mut())
                {
                    p.phase = phase;
                }
            };
            // Another output (not this one) already subscribes the key.
            let held_by_other = self.outputs.iter().enumerate().any(|(i, o)| {
                i != index
                    && (o.key == key
                        || matches!(
                            o.pending.as_ref().map(|p| p.phase),
                            Some(Phase::Moving(k) | Phase::Warming { key: k, .. } | Phase::Ready { key: k }) if k == key
                        ))
            });
            if dispatcher.rebind_video(index, key, tick, windows).is_ok() {
                set(self, Phase::Moving(key));
                if self.audio.as_mut().is_some_and(|audio| {
                    !audio.follow(index, bus, choice.cloned(), tick, Some(key), dispatcher)
                }) {
                    dispatcher.cancel_video_move(index);
                    self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
                    return;
                }
                // A re-take of a lingering key adopts it (re-attributed,
                // linger cleared). A key another output still subscribes
                // stays with its holder: the newcomer rides it at +0 and is
                // never able to move the holder's attribution or cap.
                // A reformat key stays charged to its principal (X1).
                self.adopt_key(key, (!held_by_other).then_some(principal));
            } else {
                self.refuse_pending(index, tick, RefuseReason::EncoderNotReady, dispatcher);
            }
            return;
        }
        // Admission is the open queue (ADR-0122). Live keys and the caller's
        // other encoders are not a count the clock refuses on. A full GPU is
        // refused by the open thread, which is the only place that reads it.
        if !self.has_capacity() {
            self.refuse_pending(index, tick, RefuseReason::Capacity, dispatcher);
            return;
        }
        let id = self.next_open;
        self.next_open = self.next_open.wrapping_add(1);
        match self.open_tx.try_send(OpenRequest {
            id,
            settings,
            bus: bus.clone(),
            reformat: reset.clone(),
            passthrough: None,
        }) {
            Ok(()) => {
                self.insert_open(
                    id,
                    PendingOpen {
                        bus: bus.clone(),
                        format,
                        settings,
                        reset,
                        reformat: false,
                        principal: principal.to_owned(),
                        deadline: tick.saturating_add(OPEN_DEADLINE_TICKS),
                        waiter: Some(index),
                        bridge_for: None,
                    },
                );
                if let Some(p) = self.outputs.get_mut(index).and_then(|o| o.pending.as_mut()) {
                    p.phase = Phase::Opening(id);
                }
                self.dirty = true;
            }
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.refuse_pending(index, tick, RefuseReason::Capacity, dispatcher);
            }
        }
    }

    /// Insert an open in flight (a holding: marks holdings changed).
    fn insert_open(&mut self, id: u64, open: PendingOpen) {
        self.holdings_dirty = true;
        self.opens.insert(id, open);
    }

    /// Remove an open in flight (a holding: marks holdings changed when
    /// there was one).
    fn remove_open(&mut self, id: u64) -> Option<PendingOpen> {
        let open = self.opens.remove(&id);
        self.holdings_dirty |= open.is_some();
        open
    }

    /// Clear live key `key`'s linger and, with `principal`, re-attribute it
    /// to that principal unless it is a reformat key (an adoption: marks
    /// holdings changed).
    pub(super) fn adopt_key(&mut self, key: usize, principal: Option<&str>) {
        if let Some(d) = self.dynamic.iter_mut().find(|d| d.key == key) {
            if let Some(principal) = principal.filter(|_| !d.reformat) {
                principal.clone_into(&mut d.principal);
                self.holdings_dirty = true;
            }
            d.linger_deadline = None;
        }
    }

    /// Add a live key (a holding: marks holdings changed).
    fn push_key(&mut self, key: DynamicKey) {
        self.holdings_dirty = true;
        self.dynamic.push(key);
    }

    /// Test seam: drop the opens [`fill_open_queue_for_test`] inserted,
    /// through the same path as a finished open, so the holdings cache
    /// stays honest.
    #[cfg(test)]
    pub(super) fn drain_open_queue_for_test(&mut self) {
        let ids: Vec<u64> = self
            .opens
            .iter()
            .filter(|(_, o)| o.principal == "queue-fill")
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.remove_open(id);
        }
    }

    /// Test seam: fill the open queue so the next admit is a capacity
    /// refusal. The GPU check is not available in this build, so a full
    /// queue is the capacity refusal the clock can make (ADR-0122).
    #[cfg(test)]
    pub(super) fn fill_open_queue_for_test(&mut self) {
        for n in 0..OPEN_QUEUE {
            self.insert_open(
                900_000 + u64::try_from(n).unwrap_or(0),
                PendingOpen {
                    bus: PictureBus::Program,
                    format: None,
                    settings: 0,
                    reset: None,
                    reformat: false,
                    principal: "queue-fill".to_owned(),
                    // Far past any test tick, so the filler is not reaped
                    // as a late open before the test reads the refusal.
                    deadline: u64::MAX,
                    waiter: None,
                    bridge_for: None,
                },
            );
        }
    }

    /// Room for one more open on the `routing-open` queue.
    ///
    /// Opens in flight plus unissued set reservations plus this open must
    /// fit in [`OPEN_QUEUE`]. Live keys are not counted: the GPU encoder
    /// check on the open thread is the capacity decision (ADR-0122), and a
    /// caller is not refused because another caller already holds encoders.
    fn has_capacity(&self) -> bool {
        let (set_all, _) = self.set_reservations("");
        self.opens.len() + set_all < OPEN_QUEUE
    }

    fn subscribers(&self, key: usize) -> usize {
        self.outputs
            .iter()
            .filter(|o| {
                o.key == key
                    || matches!(
                        o.pending.as_ref().map(|p| p.phase),
                        Some(Phase::Moving(k) | Phase::Warming { key: k, .. } | Phase::Ready { key: k }) if k == key
                    )
            })
            .count()
    }

    /// Feed every live-opened encoder its bus's frame for this tick (hold
    /// the last one when none is new), counting held ticks per bus (picture
    /// freshness) and refused offers per KEY (`DynamicKey::starved`): a live
    /// encoder that never drains its input queue degrades and its key is
    /// closed (outputs fall back) even though its picture bus (Clean
    /// included) is published fresh every tick by the bake consumer.
    fn feed(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        // A producer may publish between worker offers. Latch misses as well
        // as pictures so sibling encoders see one decision for this tick.
        let mut dead: Vec<usize> = Vec::new();
        for d in &mut self.dynamic {
            let feed_key = (d.bus.clone(), d.format);
            let health = self.health.entry(feed_key);
            let slot = self.feeds.get(health.key());
            let latest = health.or_default().sample.get_or_init(|| {
                slot.and_then(|f| f.slot.latest.load())
                    .filter(|f| f.tick <= tick)
            });
            let new = latest
                .as_ref()
                .filter(|f| d.last_aux_tick.is_none_or(|t| f.tick > t));
            if let Some(frame) = new {
                d.last_aux_tick = Some(frame.tick);
                d.last_fed = Some(Arc::clone(&frame.frame));
            }
            let (Some(canvas), Some(worker)) = (d.last_fed.clone(), d.worker.as_ref()) else {
                // No canvas to offer yet: nothing was dropped, so this is
                // not (yet) a held tick for the bus beyond slot freshness.
                continue;
            };
            // Never blocks: a full queue drops and the worker gap-fills.
            let offer_result = worker.offer(BakedTick { tick, canvas });
            // FIFO try_send: a rejected offer may become a gap fill from the
            // old image. Only a successful offer of a new publication proves
            // this and all subsequent holds belong to the replacement slot.
            if new.is_some() && offer_result.is_ok() {
                if let Some(start) = &d.layout_start {
                    if start.load(Ordering::Relaxed) == u64::MAX {
                        start.store(tick, Ordering::Release);
                    }
                }
            }
            let ended = matches!(offer_result, Err(OfferRejection::Ended));
            // The bus's health is its picture's freshness; this KEY's
            // encoder refusing frames is counted on the key itself, so a
            // healthy sibling key on the same bus cannot reset it.
            let refused_before = std::mem::take(&mut d.refused_this_tick);
            match offer_result {
                Ok(()) if !refused_before => d.starved = 0,
                Err(OfferRejection::Overloaded) => d.starved = d.starved.saturating_add(1),
                Ok(()) | Err(OfferRejection::Ended) => {}
            }
            // Wherever `starved` moved (here or in `substitute_clean`), a
            // change of the degraded state republishes the snapshot.
            if d.reported_degraded != (d.starved >= DEGRADED_AFTER_TICKS) {
                d.reported_degraded = !d.reported_degraded;
                self.dirty = true;
            }
            d.silent = d.silent.saturating_add(1);
            // A panicked/exited worker, or one that emits nothing while fed
            // (wedged), would freeze its outputs forever: close the key so
            // they fall back to Program (Fallback(EncoderFailed)).
            // A key starved for FALLBACK_AFTER_TICKS (it never drains its
            // queue) is closed the same way.
            if ended
                || worker.is_finished()
                || d.silent >= WEDGED_ENCODER_TICKS
                || d.starved >= FALLBACK_AFTER_TICKS
            {
                dead.push(d.key);
            }
        }
        for key in dead {
            self.dead_encoders = self.dead_encoders.saturating_add(1);
            self.close(key, dispatcher);
        }
        let halved = self.aux.halved.load(Ordering::Relaxed);
        for (bus, health) in &mut self.health {
            let Some(sample) = health.sample.take() else {
                continue;
            };
            let published = sample.map(|f| f.tick);
            // A tick the halved aux cadence skips by design is not a hold:
            // allow the normal one-tick handoff plus one skipped tick. Never
            // sample the slot again after feeding the workers.
            let on_time =
                halved && aux_composed(&bus.0) && published.is_some_and(|t| tick - t <= 2);
            let fresh = published > health.last_publication;
            if fresh {
                health.last_publication = published;
            }
            let before = health.held >= DEGRADED_AFTER_TICKS;
            if fresh || on_time || health.idle {
                health.held = 0;
                health.fallen = false;
            } else {
                health.held = health.held.saturating_add(1);
            }
            if before != (health.held >= DEGRADED_AFTER_TICKS) {
                self.dirty = true;
            }
        }
    }

    fn linger(&mut self, tick: u64, dispatcher: &mut RenditionDispatcher) {
        let counts: Vec<usize> = self
            .dynamic
            .iter()
            .map(|d| {
                // A reformat key held for its output (warming, moving or its
                // base) counts as subscribed: it never lingers out from under
                // the output (#342 B3).
                self.subscribers(d.key) + usize::from(self.reformat_holds(d.key))
            })
            .collect();
        let mut newly: Vec<(usize, String)> = Vec::new();
        for (d, &subs) in self.dynamic.iter_mut().zip(&counts) {
            if subs > 0 {
                d.linger_deadline = None;
            } else if d.linger_deadline.is_none() {
                d.linger_deadline = Some(tick.saturating_add(LINGER_TICKS));
                d.lingering_since = tick;
                newly.push((d.key, d.principal.clone()));
            }
        }
        // One 0-subscriber linger per principal: its older ones close now.
        for (key, principal) in newly {
            while self
                .dynamic
                .iter()
                .any(|d| d.key != key && d.principal == principal && d.linger_deadline.is_some())
            {
                if !self.close_oldest_linger(dispatcher, Some((&principal, key))) {
                    break;
                }
            }
        }
        let due: Vec<usize> = self
            .dynamic
            .iter()
            .filter(|d| d.linger_deadline.is_some_and(|t| tick >= t))
            .map(|d| d.key)
            .collect();
        for key in due {
            self.close(key, dispatcher);
        }
    }

    fn close_oldest_linger(
        &mut self,
        dispatcher: &mut RenditionDispatcher,
        only: Option<(&str, usize)>,
    ) -> bool {
        let oldest = self
            .dynamic
            .iter()
            .filter(|d| d.linger_deadline.is_some())
            .filter(|d| only.is_none_or(|(p, keep)| d.principal == p && d.key != keep))
            .min_by_key(|d| d.lingering_since)
            .map(|d| d.key);
        oldest.is_some_and(|key| {
            self.close(key, dispatcher);
            true
        })
    }

    /// Retire the key, close its worker's input and hand the closing worker
    /// to the reaper. Never joins here; the input is closed BEFORE the
    /// handoff, so a worker the reaper cannot take (queue full, shutdown
    /// grace over) still leaves its loop, finishes and ends on its own.
    fn close(&mut self, key: usize, dispatcher: &mut RenditionDispatcher) {
        let _ = dispatcher.retire_video_key(key);
        if let Some(pos) = self.dynamic.iter().position(|d| d.key == key) {
            let mut d = self.dynamic.swap_remove(pos);
            self.holdings_dirty = true;
            if let Some(worker) = d.worker.take() {
                self.reap(Reap::Worker(worker.close_input()));
            }
            self.last_forced.remove(&key);
            self.dirty = true;
        }
    }

    fn reap(&mut self, item: Reap) {
        self.reaped = self.reaped.saturating_add(1);
        if self.reap_tx.try_send(item).is_err() {
            // Dropped unjoined: the input closes, the thread ends on its own.
            self.reaper_overflow = self.reaper_overflow.saturating_add(1);
        }
    }

    /// Keep the feed set equal to the buses in use.
    ///
    /// Bounded (#342 review A2, ADR-0122): every feed is wanted by a live
    /// key, an open or a pending take. Opens in flight plus unissued set
    /// reservations stay within [`OPEN_QUEUE`]. Live keys are no longer
    /// capped at a compiled count: each admitted open may become one, and a
    /// second output on the same picture shares that key. The set therefore
    /// holds the live keys, at most [`OPEN_QUEUE`] opens, plus one pending
    /// take per output. Layout buses are further bounded by
    /// `routing.max_aux_canvases` at admission. The aux thread is handed
    /// (and the clock's send gate raised for) only the buses it composes
    /// (Preview, sources): routing only Clean never wakes it.
    fn sync_feeds(&mut self) {
        let mut wanted: Vec<FeedKey> = self
            .dynamic
            .iter()
            .map(|d| (d.bus.clone(), d.format))
            .collect();
        wanted.extend(self.opens.values().map(|o| (o.bus.clone(), o.format)));
        let pending: Vec<FeedKey> = self
            .outputs
            .iter()
            .enumerate()
            .filter_map(|(i, o)| {
                o.pending
                    .as_ref()
                    .and_then(|p| p.take.bus.as_ref())
                    .map(|bus| self.feed_key(i, bus))
            })
            .collect();
        wanted.extend(pending);
        // Program is a picture feed only for a dynamic key ON Program (a
        // reformatted output's base key, #342 B3); a take to Program uses
        // the output's base key and needs none.
        let program_key = self.dynamic.iter().any(|d| d.bus == PictureBus::Program);
        wanted.retain(|(b, _)| *b != PictureBus::Program);
        if program_key {
            wanted.push((PictureBus::Program, None));
        }
        wanted.sort_unstable_by_key(feed_order);
        wanted.dedup();
        let idle_changed = self.sync_idle(&wanted);
        let unchanged = wanted.iter().all(|b| self.feeds.contains_key(b))
            && self.feeds.keys().all(|b| wanted.contains(b));
        if unchanged && !idle_changed {
            return;
        }
        self.feeds.retain(|b, _| wanted.contains(b));
        self.health.retain(|b, _| wanted.contains(b));
        for key in wanted {
            let (bus, format) = key.clone();
            self.feeds
                .entry(key)
                .or_insert_with(|| AuxFeed::with_format(bus, format));
        }
        self.clean_active = self.feeds.keys().any(|(b, _)| *b == PictureBus::Clean);
        self.program_active = self.feeds.keys().any(|(b, _)| *b == PictureBus::Program);
        let list: Vec<AuxFeed> = self
            .feeds
            .values()
            .filter(|f| self.composing(f))
            .cloned()
            .collect();
        let active = !list.is_empty();
        self.aux.feeds.store(Arc::new(list));
        self.aux.active.store(active, Ordering::Release);
        self.publish_sizing();
        self.dirty = true;
    }

    /// Whether the aux thread composes `feed` now.
    fn composing(&self, feed: &AuxFeed) -> bool {
        aux_composed(&feed.bus)
            && !self
                .health
                .get(&(feed.bus.clone(), feed.format))
                .is_some_and(|h| h.idle)
    }

    /// Mark each aux feed read only by lingering encoders as idle; `true` when
    /// a mark changed. Its encoder stays open on its last picture and its
    /// sources stay up, so a take adopts it at +0 encoders after one pass.
    /// A layout with history goes on: a pause would be a gap in it. So does
    /// the picture a passthrough output may move back to without a fresh gate.
    /// A formatted reader needs no exception: it ends with its output's move.
    fn sync_idle(&mut self, wanted: &[FeedKey]) -> bool {
        let mut changed = false;
        for key in wanted.iter().filter(|(bus, _)| aux_composed(bus)) {
            let on = |bus: &PictureBus, format: Option<AuxFormat>| *bus == key.0 && format == key.1;
            let used = self
                .dynamic
                .iter()
                .any(|d| d.linger_deadline.is_none() && on(&d.bus, d.format))
                || self.opens.values().any(|o| on(&o.bus, o.format))
                || self.outputs.iter().enumerate().any(|(i, o)| {
                    let taken = o.pending.as_ref().and_then(|p| p.take.bus.as_ref());
                    taken.is_some_and(|bus| self.feed_key(i, bus) == *key)
                });
            let history =
                |f: &AuxFeed| matches!(&f.bus, PictureBus::Layout(l) if l.has_private_history());
            let idle = !used && !self.may_bridge(key) && !self.feeds.get(key).is_some_and(history);
            let health = self.health.entry(key.clone()).or_default();
            if health.idle == idle {
                continue;
            }
            health.idle = idle;
            changed = true;
            if idle {
                // Empty now, not at the next take: neither the last picture nor
                // one that a running pass still publishes can count as fresh.
                if let Some(feed) = self.feeds.get_mut(key) {
                    feed.slot = Arc::default();
                }
            }
        }
        changed
    }

    pub(crate) fn attach_route_demand(
        &mut self,
        manager: &multiview_engine::DemandManager<Nv12Image>,
    ) {
        self.video_demand = Some(RouteVideoDemand(manager.consumer_set(
            multiview_engine::ConsumerClass::VideoRoute,
            multiview_engine::Rails::VIDEO,
        )));
        self.audio_demand = Some(crate::routing_audio::RouteAudioDemand::new(manager));
    }

    /// Publish the composing layouts' cells for the decoders (§2.4 aux
    /// sizing). Runs only when the feed set or a layout body changes; one
    /// O(cells) allocation and a wait-free store, never per tick.
    fn publish_sizing(&self) {
        if let Some(demand) = &self.video_demand {
            demand.update(self.feeds.values());
        }
        self.publish_source_sizing();
        let Some(slot) = &self.aux.sizing else {
            return;
        };
        let mut cells: Vec<multiview_core::layout::Cell> = Vec::new();
        // The VALUE's bus: a live edit swaps the body there (the key keeps
        // the id it hashes by).
        for feed in self.feeds.values() {
            if let PictureBus::Layout(layout) = &feed.bus {
                cells.extend(layout.body.layout.cells.iter().cloned());
            }
        }
        if *slot.load() != cells {
            slot.store(Arc::new(cells));
        }
    }

    /// Publish every source routed to an output as a bare `src:<id>` feed,
    /// at the size it is composed at (#469): the feed's format, or the
    /// canvas (`u32::MAX`, capped to the canvas by the reader). Same cadence
    /// as [`Self::publish_sizing`]: a feed-set change only, never per tick.
    fn publish_source_sizing(&self) {
        let Some(slot) = &self.aux.source_sizing else {
            return;
        };
        let mut routes: Vec<(Arc<str>, (u32, u32))> = self
            .feeds
            .keys()
            .filter_map(|(bus, format)| match bus {
                PictureBus::Source(id)
                | PictureBus::Cell(multiview_control::output_routing::CellBinding {
                    input: id,
                    ..
                }) => Some((
                    Arc::from(id.as_str()),
                    format.map_or((u32::MAX, u32::MAX), |f| (f.width, f.height)),
                )),
                _ => None,
            })
            .collect();
        routes.sort_unstable();
        routes.dedup();
        if *slot.load() != routes {
            slot.store(Arc::new(routes));
        }
    }

    /// Recompute `live_keys` (only while live keys exist or were published).
    fn sync_live_keys(&mut self, dispatcher: &RenditionDispatcher) {
        if self.dynamic.is_empty() && self.live_keys.is_empty() {
            return;
        }
        let mut keys: Vec<(String, usize)> = self
            .dynamic
            .iter()
            // A key at a reset's ad-hoc settings is not the rendition's
            // (review M-2): never reported as carrying `settings`.
            .filter(|d| !dispatcher.is_key_failed(d.key) && d.reset.is_none() && !d.reformat)
            .map(|d| (crate::routing_aux::feed_name(&d.bus, d.format), d.settings))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        if keys != self.live_keys {
            self.live_keys = keys;
            self.dirty = true;
        }
    }

    fn audio_binding(&self, output: usize) -> (bool, Option<&str>) {
        self.audio
            .as_ref()
            .map_or((true, None), |audio| audio.binding(output))
    }

    pub(crate) fn add_base_tap(&mut self, tap: FormattedTap) {
        self.base_formatted.push(tap);
        self.dirty = true;
    }

    fn publish_snapshot(&mut self) {
        self.publish_snapshot_at(0);
    }

    fn output_views(&self, tick: u64) -> Vec<OutputRouteView> {
        self.outputs
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let (audio_settled, owner) = self.audio_binding(i);
                OutputRouteView {
                    cells: o.cell_owners(),
                    formatted: if self.pass.on_key(i, o.key) {
                        FormattedTap::default()
                    } else {
                        self.base_formatted
                            .get(o.key)
                            .or_else(|| {
                                self.dynamic
                                    .iter()
                                    .find(|d| d.key == o.key && d.bus == o.bus)
                                    .map(|d| &d.formatted)
                            })
                            .cloned()
                            .map(|mut tap| {
                                tap.1 = Some(formatted_delay::Landing::new(self, i, o.since));
                                tap
                            })
                            .unwrap_or_default()
                    },
                    work_slot: if aux_composed(&o.bus) && !self.pass.on_key(i, o.key) {
                        self.feeds
                            .get(&self.feed_key(i, &o.bus))
                            .map(|feed| WorkSlot(Arc::downgrade(&feed.slot)))
                            .unwrap_or_default()
                    } else {
                        WorkSlot::default()
                    },
                    bus: o.bus.as_str().into_owned(),
                    key: format!("{}/{}", o.bus.as_str(), o.key),
                    since_tick: o.since,
                    pending: o.pending.as_ref().map(|p| PendingView {
                        bus: p.take.bus.as_ref().unwrap_or(&o.bus).as_str().into_owned(),
                        audio: p.take.audio.as_ref().map(AudioChoice::label),
                        held_ticks: tick.saturating_sub(p.started),
                    }),
                    degraded: self
                        .health
                        .get(&self.feed_key(i, &o.bus))
                        .is_some_and(|h| h.held >= DEGRADED_AFTER_TICKS)
                        || self
                            .dynamic
                            .iter()
                            .any(|d| d.key == o.key && d.starved >= DEGRADED_AFTER_TICKS),
                    audio: self
                        .audio
                        .as_ref()
                        .map_or_else(|| "program".to_owned(), |a| a.carried_label(i)),
                    audio_settled,
                    audio_outgoing: self
                        .audio
                        .as_ref()
                        .map(|a| a.outgoing_labels(i))
                        .unwrap_or_default(),
                    settled_track_input: owner.map(str::to_owned),
                    audio_choice: self
                        .audio
                        .as_ref()
                        .map_or_else(|| "follow".to_owned(), |a| a.choice(i).label()),
                    private_audio: self.audio.as_ref().is_some_and(|a| a.has_private_bus(i)),
                    audio_silenced: self
                        .audio
                        .as_ref()
                        .and_then(|a| a.silenced(i))
                        .map(crate::routing_audio::Silenced::label),
                    path: self.pass.on_key(i, o.key).then(|| "P0".to_owned()),
                    passthrough: self.pass.view(i),
                    reset: o.reset.clone(),
                }
            })
            .collect()
    }

    fn publish_snapshot_at(&mut self, tick: u64) {
        let next = RoutingSnapshot {
            outputs: self.output_views(tick),
            dropped_aux_ticks: self.aux.dropped.load(Ordering::Relaxed),
            dynamic_encoders_live: self.dynamic.len(),
            opens_in_flight: self.opens.len(),
            dropped_outcomes: self.dropped_outcomes,
            reaper_overflow: self.reaper_overflow,
            dead_encoders: self.dead_encoders,
            dropped_live_events: self.dyn_dropped.load(Ordering::Relaxed),
            parameter_set_changes: self.parameter_set_changes,
            video_keys: self.video_keys,
            aux_ticks_sent: self.aux.sent.load(Ordering::Relaxed),
            audio_buses_live: self
                .audio
                .as_ref()
                .map_or(0, crate::routing_audio::RoutedAudio::private_buses),
            audio: self
                .audio
                .as_ref()
                .map(crate::routing_audio::RoutedAudio::counters)
                .unwrap_or_default(),
            live_keys: self.live_keys.clone(),
            boot_takes_pending: self.boot.slots.iter().filter(|b| b.is_some()).count(),
            boot_takes_given_up: self.boot.given_up,
            move_cancel_failures: self.move_cancel_failures,
            aux_canvases: self.layout_buses(),
            history_writers: self
                .history_layouts()
                .map(|layout| (layout.id.clone(), layout.history_bytes()))
                .collect(),
            drained_edits: self.drained_edits,
            aux_halved: self.aux.halved.load(Ordering::Relaxed),
            sets_pending: self.sets.active.len(),
            set_partial: self.sets.partial,
            passthrough: self.pass.counters(),
            principals_held: self.held_by_principal(),
        };
        if *self.snapshot.load() != next {
            self.snapshot.store(Arc::new(next));
        }
        self.dirty = false;
    }

    /// The routed layouts composing now (bus names, sorted): every `aux:`
    /// bus an output carries, a take is moving to, or a live key reads.
    fn layout_buses(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .feeds
            .keys()
            .filter(|(b, _)| matches!(b, PictureBus::Layout(_)))
            .map(|(b, _)| b.as_str().into_owned())
            .collect();
        names.dedup();
        names.sort_unstable();
        names
    }

    /// Point a composing layout bus at `layout`'s body when it changed (a
    /// re-take after an edit, or a live edit of the stored layout). One
    /// feed-list republish, every output and pending take on that layout
    /// re-pointed (so its audio attribute follows too), and an IDR requested
    /// on every live key of that bus so the edited picture starts on a clean
    /// random-access point (within the per-key force floor). `true` when the
    /// body changed.
    fn refresh_layout_body(&mut self, layout: &LayoutRef, tick: u64) -> bool {
        self.refresh_layout_if(layout, tick, || true)
    }

    fn refresh_layout_if(
        &mut self,
        layout: &LayoutRef,
        tick: u64,
        commit: impl FnOnce() -> bool,
    ) -> bool {
        let bus = PictureBus::Layout(layout.clone());
        // A layout is composed at the canvas (like Program; a non-canvas
        // output format converts on the key's worker), so its feed key has
        // no format.
        let Some(feed) = self.feeds.get_mut(&(bus.clone(), None)) else {
            return false;
        };
        if let PictureBus::Layout(current) = &feed.bus {
            if Arc::ptr_eq(&current.body, &layout.body)
                || current.body.revision > layout.body.revision
            {
                return false;
            }
        }
        // All fallible checks precede the acceptance point. Cancellation
        // races only this decision, never a later status write.
        if !commit() {
            return false;
        }
        feed.bus = bus.clone();
        // An in-flight aux tick may still publish to the old feed. Change
        // the slot, not the encoder or its last airing canvas, so late work
        // cannot be mistaken for the first publication of this body.
        feed.slot = Arc::default();
        for o in &mut self.outputs {
            if o.bus == bus {
                o.bus = bus.clone();
            }
            if let Some(pending) = o.pending.as_mut() {
                if pending.take.bus.as_ref() == Some(&bus) {
                    pending.take.bus = Some(bus.clone());
                }
            }
        }
        let keys: Vec<usize> = self
            .dynamic
            .iter_mut()
            .filter(|d| d.bus == bus)
            .map(|d| {
                d.layout_start = Some(Arc::new(AtomicU64::new(u64::MAX)));
                d.key
            })
            .collect();
        for key in keys {
            let _ = self.request_idr(key, tick.saturating_add(1));
        }
        let list: Vec<AuxFeed> = self
            .feeds
            .values()
            .filter(|f| self.composing(f))
            .cloned()
            .collect();
        self.aux.feeds.store(Arc::new(list));
        self.publish_sizing();
        self.dirty = true;
        true
    }

    /// The layout buses other outputs hold (on air, or as a pending take).
    fn layouts_held_by_others(&self, index: usize) -> Vec<PictureBus> {
        let mut held: Vec<PictureBus> = Vec::new();
        for (i, o) in self.outputs.iter().enumerate() {
            if i == index {
                continue;
            }
            let pending = o.pending.as_ref().and_then(|p| p.take.bus.as_ref());
            for bus in std::iter::once(&o.bus).chain(pending) {
                if matches!(bus, PictureBus::Layout(_)) && !held.contains(bus) {
                    held.push(bus.clone());
                }
            }
        }
        held
    }

    /// History is per logical canvas, not per consumer. Charge peak overlap
    /// (including the outgoing writer until retirement), not the settled set.
    /// A second admission in one drain sees pending work before `sync_feeds`.
    fn history_fits<'a>(&'a self, proposed: impl Iterator<Item = &'a LayoutRef>) -> bool {
        let mut proposed = proposed
            .filter(|layout| layout.history_bytes() != 0)
            .peekable();
        if proposed.peek().is_none() {
            return true;
        }
        let mut writers = std::collections::BTreeMap::new();
        for layout in proposed.chain(self.history_layouts()) {
            let entry = writers.entry(layout.id.as_str()).or_insert(0usize);
            *entry = (*entry).max(layout.history_bytes());
        }
        history_within_budget(writers.values().copied(), &self.formatted_history)
    }

    fn history_layouts(&self) -> impl Iterator<Item = &LayoutRef> {
        let pending = self
            .outputs
            .iter()
            .filter_map(|o| o.pending.as_ref()?.take.bus.as_ref());
        // Feed values (not keys) track live edits. A pre-existing dynamic
        // key or open can retain the older body, but consumes this one feed.
        let opening = self
            .opens
            .values()
            .map(|o| &o.bus)
            .chain(self.dynamic.iter().map(|d| &d.bus))
            .filter(|bus| {
                matches!(bus, PictureBus::Layout(_))
                    && !self.feeds.contains_key(&((*bus).clone(), None))
            });
        self.feeds
            .values()
            .map(|f| &f.bus)
            .chain(pending)
            .chain(opening)
            .filter_map(|bus| match bus {
                PictureBus::Layout(layout) => Some(layout),
                _ => None,
            })
    }

    /// §7 admission rule 1 for a take of `layout` onto output `index`: the
    /// layouts other outputs hold, plus this one, stay within
    /// `max_aux_canvases`. The output's own current layout does not count
    /// (the take replaces it). On admission, lingering live keys of layouts
    /// nobody else holds are closed so their canvases stop composing: the
    /// aux thread never composes more layouts than the limit for longer than
    /// one take (while it primes, the output's old layout still airs).
    fn admit_aux_canvas(
        &mut self,
        layout: &LayoutRef,
        index: usize,
        dispatcher: &mut RenditionDispatcher,
    ) -> bool {
        let wanted = PictureBus::Layout(layout.clone());
        let held = self.layouts_held_by_others(index);
        if !held.contains(&wanted) && held.len() >= self.cfg.max_aux_canvases {
            return false;
        }
        let current = self.outputs.get(index).map(|o| o.bus.clone());
        let lingering: Vec<usize> = self
            .dynamic
            .iter()
            .filter(|d| {
                matches!(d.bus, PictureBus::Layout(_))
                    && d.bus != wanted
                    && Some(&d.bus) != current.as_ref()
                    && !held.contains(&d.bus)
                    && d.linger_deadline.is_some()
            })
            .map(|d| d.key)
            .collect();
        for key in lingering {
            self.close(key, dispatcher);
        }
        true
    }

    /// The picture-bus slot of an active canvas-format feed (tests and
    /// diagnostics).
    #[must_use]
    pub fn slot(&self, bus: &PictureBus) -> Option<Arc<PictureBusSlot>> {
        self.slot_at(bus, None)
    }

    /// The slot of the active feed of `bus` at `format` (#342).
    #[must_use]
    pub fn slot_at(
        &self,
        bus: &PictureBus,
        format: Option<AuxFormat>,
    ) -> Option<Arc<PictureBusSlot>> {
        self.feeds
            .get(&(bus.clone(), format))
            .map(|f| Arc::clone(&f.slot))
    }

    /// Active feeds (bus, format), for tests and diagnostics.
    #[must_use]
    pub fn feed_keys(&self) -> Vec<FeedKey> {
        let mut keys: Vec<FeedKey> = self.feeds.keys().cloned().collect();
        keys.sort_unstable_by_key(feed_order);
        keys
    }

    /// Live dynamic keys as (bus, format, settings, dispatcher key).
    #[must_use]
    pub fn dynamic_keys(&self) -> Vec<(PictureBus, Option<AuxFormat>, usize, usize)> {
        self.dynamic
            .iter()
            .map(|d| (d.bus.clone(), d.format, d.settings, d.key))
            .collect()
    }

    /// Clean EOF only, after the clock sender is gone. Keep each key bound
    /// while the base encoders flush: retiring now would discard the last
    /// delayed picture(s) before their base windows close. One shared bound
    /// across all workers, with normal generation and loss checks throughout.
    pub(crate) fn flush_live_video<D: WindowDelivery>(
        &mut self,
        dispatcher: &mut RenditionDispatcher,
        delivery: &mut D,
        bound: std::time::Duration,
    ) -> Result<(), DispatchError> {
        let start = Instant::now();
        let closing: Vec<_> = self
            .dynamic
            .iter_mut()
            .filter_map(|d| d.worker.take().map(|worker| (d.key, worker.close_input())))
            .collect();
        while closing.iter().any(|(_, worker)| !worker.is_finished()) && start.elapsed() < bound {
            self.drain_live_events(dispatcher, delivery)?;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        for (key, worker) in closing {
            if !worker.is_finished() {
                self.close(key, dispatcher);
            }
            self.reap(Reap::Worker(worker));
        }
        self.drain_live_events(dispatcher, delivery)
    }

    /// End of run: retire every live key and hand its worker to the reaper,
    /// then let the reaper finish. Joins only the reaper, bounded by `bound`,
    /// and only when something was handed to it: a run without a live open
    /// returns at once (its end-of-run timing is unchanged).
    pub(crate) fn shutdown(
        mut self,
        dispatcher: &mut RenditionDispatcher,
        bound: std::time::Duration,
    ) {
        let keys: Vec<usize> = self.dynamic.iter().map(|d| d.key).collect();
        for key in keys {
            self.close(key, dispatcher);
        }
        self.close_all_passthrough(dispatcher);
        if let Some(audio) = self.audio.as_mut() {
            audio.shutdown(dispatcher);
        }
        self.aux.active.store(false, Ordering::Release);
        // Drain what the closing workers already queued (bounded): their keys
        // are retired, so the events are only counted, never dispatched.
        for _ in 0..DYNAMIC_EVENT_QUEUE.saturating_mul(2) {
            if self.dyn_rx.try_recv().is_err() {
                break;
            }
            self.dyn_dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.video_keys = dispatcher.video_key_count();
        self.live_keys.clear();
        self.publish_snapshot();
        let reaper = self.reaper.take();
        let handed_over = self.reaped;
        drop(self);
        if handed_over == 0 {
            return;
        }
        if let Some(reaper) = reaper {
            let deadline = Instant::now() + bound;
            while !reaper.is_finished() && Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if reaper.is_finished() {
                let _ = reaper.join();
            }
        }
    }
}

/// Wait-free publication only. `DemandLease::drop` locks the manager's book,
/// so the worker, never the output consumer, must own the actual leases.
struct RouteVideoDemand(multiview_engine::ConsumerSet<Nv12Image>);

impl RouteVideoDemand {
    fn update<'a>(&self, feeds: impl Iterator<Item = &'a AuxFeed>) {
        use multiview_engine::{RequestedSize, SetItem};
        let mut items = Vec::new();
        let label: Arc<str> = "output-picture".into();
        for feed in feeds {
            let id = match &feed.bus {
                PictureBus::Source(id) => id,
                PictureBus::Cell(binding) => &binding.input,
                PictureBus::Layout(layout) => {
                    for mut item in crate::source_demand::layout_items_for(&layout.body.layout) {
                        item.label = Arc::clone(&label);
                        items.push(item);
                    }
                    continue;
                }
                PictureBus::Program | PictureBus::Clean | PictureBus::Preview => continue,
            };
            items.push(SetItem {
                id: Arc::from(id.as_str()),
                label: Arc::clone(&label),
                size: feed.format.map(|f| RequestedSize {
                    width: f.width,
                    height: f.height,
                }),
            });
        }
        items.sort_unstable_by_key(|item| {
            (Arc::clone(&item.id), item.size.map(|s| (s.width, s.height)))
        });
        items.dedup();
        if *self.0.items() != items {
            self.0.publish(items);
        }
    }
}

impl Drop for RouteVideoDemand {
    fn drop(&mut self) {
        self.0.publish(Vec::new());
    }
}

/// A total order over feed keys (dedup and stable listings).
fn feed_order(key: &FeedKey) -> (String, Option<(u32, u32, String)>) {
    (
        crate::routing_aux::feed_name(&key.0, None),
        key.1.map(|f| {
            (
                f.width,
                f.height,
                format!("{:?}/{:?}", f.fit.mode, f.fit.anchor),
            )
        }),
    )
}

/// Spawn the `routing-open` thread: it opens live encoders off the consumer
/// (a panicking open is an error result, never a dead thread).
fn spawn_opener(
    mut open: BusOpenFn,
    mut reformat_open: Option<ReformatOpenFn>,
    mut pass_open: Option<PassOpenFn>,
) -> std::io::Result<(SyncSender<OpenRequest>, Receiver<OpenResult>)> {
    let (open_tx, open_req_rx) = mpsc::sync_channel::<OpenRequest>(OPEN_QUEUE);
    let (open_res_tx, open_rx) = mpsc::sync_channel::<OpenResult>(OPEN_QUEUE);
    std::thread::Builder::new()
        .name("routing-open".to_owned())
        .spawn(move || {
            while let Ok(req) = open_req_rx.recv() {
                if let Some(pass) = req.passthrough.as_ref() {
                    let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        pass_open.as_mut().map_or_else(
                            || Err(OpenError::Failed("no passthrough opener".to_owned())),
                            |open| open(pass),
                        )
                    }))
                    .unwrap_or_else(|_| {
                        Err(OpenError::Failed("passthrough open panicked".to_owned()))
                    });
                    let (encoder, status) = match opened {
                        Ok((encoder, status)) => (Ok(encoder), Some(status)),
                        // A full GPU stays GpuFull. The clock maps only that
                        // variant to a capacity refusal (ADR-0122).
                        Err(error) => (Err(error), None),
                    };
                    if open_res_tx
                        .send(OpenResult {
                            id: req.id,
                            encoder,
                            status,
                        })
                        .is_err()
                    {
                        return;
                    }
                    continue;
                }
                let encoder = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    match (&req.reformat, reformat_open.as_mut()) {
                        (Some(settings), Some(reformat_open)) => reformat_open(settings, &req.bus),
                        (Some(_), None) => Err(OpenError::Failed("no reformat opener".to_owned())),
                        (None, _) => open(req.settings, &req.bus),
                    }
                }))
                .unwrap_or_else(|_| Err(OpenError::Failed("encoder open panicked".to_owned())));
                if open_res_tx
                    .send(OpenResult {
                        id: req.id,
                        encoder,
                        status: None,
                    })
                    .is_err()
                {
                    return;
                }
            }
        })?;
    Ok((open_tx, open_rx))
}

/// Whether the `routing-aux` thread composes `bus` (Program and Clean come
/// from the bake consumer).
fn aux_composed(bus: &PictureBus) -> bool {
    matches!(
        bus,
        PictureBus::Preview | PictureBus::Source(_) | PictureBus::Cell(_) | PictureBus::Layout(_)
    )
}

#[path = "output_routing_sets.rs"]
mod sets;

#[path = "output_routing_reformat.rs"]
mod reformat;

#[path = "output_routing_passthrough.rs"]
mod passthrough;

#[cfg(test)]
#[path = "output_routing_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "output_routing_pipeline_tests.rs"]
mod pipeline_tests;
