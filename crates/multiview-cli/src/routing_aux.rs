//! The `routing-aux` thread (ADR-0108 slice 1, design §2.2-2.5, §4.4).
//!
//! One OS thread per run, at `nice +10`, never a tokio task. It blocks on the
//! clock's capacity-4 tick channel ([`multiview_engine::aux_tick_channel`]); the
//! clock sends a tick only while some routed feed is active, so an idle thread
//! costs nothing. Per tick it builds one canvas-size picture per active one-cell
//! feed (a source, or the M/E's PVW source) and publishes it into that picture
//! bus's wait-free slot. It reads only `TileStore::read_at` and `SwapCell`s; it
//! takes no lock the clock holds, and it never writes anything the clock reads.
//!
//! A tile that is already canvas-sized, opaque and tagged like the canvas is
//! passed through as the same `Arc` (the identity path, §2.4). Any other tile is
//! letterboxed or pillarboxed with the pure-integer wall scaler into one of four
//! reusable canvas buffers; colour samples are copied, never converted. A tile
//! whose colour tag differs from the canvas is NOT drawn (copying its samples
//! under the canvas tag would mislabel them, invariant #8): the bus holds and
//! the consumer's lag rule takes over.
//!
//! A routed stored layout (ADR-0108 slice 3) is an N-cell aux canvas composed
//! here by the integer path of [`crate::aux_layout`], from the same stores.
//! M/E source stores publish at T+1's exact rational PTS to preserve Program's
//! one-tick delay, whether this worker finishes before or after Program reads.
//!
//! A feed may carry an output format (#342, [`AuxFormat`]): the tile is then
//! composed directly at that size with that fit (contain, cover at an anchor,
//! fill) — one convert per (picture, format), shared by every output with the
//! same (bus, format). A tile already at the format is passed as the same
//! `Arc`. A feed without a format is the canvas, exactly as before.
//!
//! A stored layout registered as an M/E source (#307, [`MeLayoutCompose`]) is
//! composed here too, after the routed feeds, with its own [`LayoutCanvas`]
//! and published into its `layout:<id>` [`TileStore`] at the next tick's exact
//! PTS; the Program drive samples that store like any source, one tick later. In
//! overlay builds it carries the same overlay bake as a routed layout.
//!
//! A panic in a tick body, or any other exit, raises `failed`; the consumer
//! then moves every output on an aux bus back to Program (§4.4). An M/E layout
//! store then simply stops being fed and ages to STALE, then NO_SIGNAL (its
//! slate) on Program; the output clock never waits for it.
//!
//! [`LayoutCanvas`]: crate::aux_layout::LayoutCanvas

use std::borrow::Cow;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::thread::JoinHandle;

use multiview_compositor::pipeline::Nv12Image;
use multiview_config::{OutputBus, OutputFit, VideoFeed};
#[cfg(test)]
use multiview_control::preview::WallCell;
use multiview_core::color::ColorInfo;
use multiview_core::fabric::{Bus, CompileError, Execution, Graph, Plane, Producer, Tap};
use multiview_core::presentation::PresentationWindow;
use multiview_core::time::{MediaTime, Rational};
use multiview_engine::{AuxTick, OutputClock};
use multiview_framestore::{SwapCell, TileStore};

#[cfg(test)]
use crate::nv12_blit::blit_cell;
use crate::nv12_blit::blit_region;
use crate::output_fit::{fit_rects, Rect};

/// Reusable letterbox buffers per feed (§2.4). A buffer still held by an
/// encoder is not reused; with none free the bus holds for that tick.
pub const AUX_RING_BUFFERS: usize = 4;

use multiview_config::layout_doc::FeedbackPlan;
/// Maximum detached NV12 history payload per routing-aux worker, including
/// writer spares. Does not include ordinary compositor or encoder surfaces.
pub use multiview_config::layout_doc::MAX_HISTORY_BYTES;

/// Physical backstop shared by all local runs, including overlapping workers
/// during restart. Logical per-run impact and plan checks remain separate.
pub(crate) static HISTORY_PAYLOAD: std::sync::LazyLock<
    multiview_compositor::pipeline::history::PictureBudget,
> = std::sync::LazyLock::new(|| {
    multiview_compositor::pipeline::history::PictureBudget::new(MAX_HISTORY_BYTES)
});

/// A routed layout on a picture bus: its id and the body resolved by the
/// control plane at take time. Two refs are the same bus when their ids are
/// equal (the body is what that bus composes; a re-take may carry a newer one).
#[derive(Debug, Clone)]
pub struct LayoutRef {
    /// The stored layout id.
    pub id: String,
    /// The resolved body.
    pub body: Arc<crate::aux_layout::RoutedLayout>,
    feedback: Option<Arc<FeedbackPlan>>,
    #[cfg(feature = "ffmpeg")]
    formatted: Option<(usize, std::sync::Weak<FormattedCell>)>,
}

/// Runtime-only lease. The owner is responsible for checking the full route
/// and revoking it on a permission change. The layout cannot keep it alive.
#[cfg(feature = "ffmpeg")]
pub struct FormattedCell {
    reader: crate::output_routing::FormattedDelay,
    first_tick: AtomicU64,
}

impl LayoutRef {
    /// Detached storage required by the instance, independent of fan-out.
    #[must_use]
    pub fn history_bytes(&self) -> usize {
        self.feedback.as_ref().map_or(0, |plan| plan.bytes)
    }

    /// A ref to `body`.
    #[must_use]
    pub fn new(body: Arc<crate::aux_layout::RoutedLayout>) -> Self {
        Self {
            id: body.id.clone(),
            feedback: body.feedback.clone(),
            #[cfg(feature = "ffmpeg")]
            formatted: None,
            body,
        }
    }

    pub(crate) fn has_private_history(&self) -> bool {
        #[cfg(feature = "ffmpeg")]
        if self.formatted.is_some() {
            return true;
        }
        self.feedback.is_some()
    }

    pub(crate) fn delayed_picture(
        &self,
        index: usize,
        tick: u64,
        history: &[Option<Arc<Nv12Image>>],
    ) -> Option<Arc<Nv12Image>> {
        #[cfg(feature = "ffmpeg")]
        if let Some((_, lease)) = self
            .formatted
            .as_ref()
            .filter(|(target, _)| index == *target)
        {
            let binding = lease.upgrade()?;
            return binding
                .reader
                .at_since(tick, binding.first_tick.load(Ordering::Acquire));
        }
        #[cfg(not(feature = "ffmpeg"))]
        let _ = tick;
        self.feedback.as_ref()?;
        history.get(index).cloned().flatten()
    }

    /// Bind one empty cell to a positive-delay encoder input. The first tick
    /// is a lower bound on the sampled submission, not the display tick.
    #[must_use]
    #[cfg(feature = "ffmpeg")]
    pub fn with_formatted_cell(
        mut self,
        cell: &str,
        reader: crate::output_routing::FormattedDelay,
        first_tick: u64,
    ) -> Option<(Self, Arc<FormattedCell>)> {
        let index = *self.body.cell_indices.get(cell)?;
        if self.formatted.is_some()
            || self.feedback.is_some()
            || cell.is_empty()
            || self.body.layout.cells.get(index)?.source.is_some()
        {
            return None;
        }
        let lease = Arc::new(FormattedCell {
            reader,
            first_tick: AtomicU64::new(first_tick),
        });
        self.formatted = Some((index, Arc::downgrade(&lease)));
        Some((self, lease))
    }

    #[cfg(feature = "ffmpeg")]
    pub(crate) fn formatted_cell(&self) -> Option<&std::sync::Weak<FormattedCell>> {
        self.formatted.as_ref().map(|(_, lease)| lease)
    }

    #[cfg(feature = "ffmpeg")]
    pub(crate) fn activate_return(&self, first: u64) -> Option<()> {
        self.formatted_cell()?
            .upgrade()?
            .first_tick
            .fetch_max(first, Ordering::Release);
        Some(())
    }

    /// Route prior clean canvases into otherwise unbound cells. The caller
    /// reserves the aggregate budget across active and priming instances.
    /// The picture is delayed in output ticks, never source timestamp units.
    #[must_use]
    pub fn with_clean_feedback<'a>(
        mut self,
        cells: impl IntoIterator<Item = (&'a str, u16)>,
        budget: usize,
    ) -> Option<Self> {
        #[cfg(feature = "ffmpeg")]
        if self.formatted.is_some() {
            return None;
        }
        let canvas = &self.body.layout.canvas;
        let plan = FeedbackPlan::compile(
            cells,
            |id| {
                let index = *self.body.cell_indices.get(id)?;
                self.body
                    .layout
                    .cells
                    .get(index)?
                    .source
                    .is_none()
                    .then_some(index)
            },
            canvas.width,
            canvas.height,
            budget,
        )?;
        self.feedback = Some(Arc::new(plan));
        Some(self)
    }
}

struct Feedback {
    writer: Bus,
    missing_reads: u64,
    run: multiview_compositor::pipeline::history::PictureHistory,
    indices: Vec<usize>,
    frames: Vec<Option<Arc<Nv12Image>>>,
}

impl Feedback {
    fn compile(plan: &FeedbackPlan, layout: &LayoutRef, inputs: &AuxInputs) -> Option<Self> {
        use multiview_compositor::pipeline::history::{PictureFormat, PictureHistory};
        let spec = inputs.layout_canvas;
        let format = PictureFormat {
            width: spec.width,
            height: spec.height,
            color: spec.tag(),
            alpha: false,
        };
        let mut graph = Graph::default();
        let clean = FeedbackPlan::writer(&layout.id);
        let mut order = std::collections::BTreeMap::new();
        for (&index, (cell, ticks)) in &plan.targets {
            if layout.body.cell_indices.get(cell) != Some(&index)
                || layout.body.layout.cells.get(index)?.source.is_some()
            {
                return None;
            }
            let tap = FeedbackPlan::reader(&layout.id, cell, *ticks);
            graph.connect(&tap, &clean).ok()?;
            graph.connect(&clean, &tap).ok()?;
            order.insert(tap, index);
        }
        Some(Self {
            writer: clean,
            missing_reads: 0,
            run: PictureHistory::compile_in(
                &graph,
                inputs.cadence,
                plan.bytes,
                |_| Some(format),
                &HISTORY_PAYLOAD,
            )
            .ok()?,
            indices: order.into_values().collect(),
            frames: vec![None; layout.body.layout.cells.len()],
        })
    }

    fn render(
        &mut self,
        window: PresentationWindow,
        mut draw: impl FnMut(&[Option<Arc<Nv12Image>>]) -> Option<Arc<Nv12Image>>,
    ) -> Option<Arc<Nv12Image>> {
        let mut result = None;
        self.run.tick(window, |_, reads| {
            // Delay nodes are read-only steps. The sole render is the clean
            // canvas. Inputs iterate in the canonical order captured above.
            for (&index, (_, frame)) in self.indices.iter().zip(reads.iter()) {
                if frame.is_none() {
                    self.missing_reads = self.missing_reads.saturating_add(1);
                }
                *self.frames.get_mut(index)? = frame.cloned();
            }
            result = draw(&self.frames);
            self.frames.fill(None);
            result.clone()
        });
        result
    }
}

impl PartialEq for LayoutRef {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for LayoutRef {}

impl std::hash::Hash for LayoutRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

/// The picture an output's encoder reads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PictureBus {
    /// The Program canvas (the base encoders; not composed here).
    Program,
    /// The M/E's PVW source as a one-cell canvas.
    Preview,
    /// The Program canvas before the overlay bake (published by the bake
    /// consumer itself; not composed here).
    Clean,
    /// One source as a one-cell canvas.
    Source(String),
    /// An instance's input before placement, including its resolved owner.
    Cell(multiview_control::output_routing::CellBinding),
    /// A stored layout as an N-cell aux canvas (slice 3).
    Layout(LayoutRef),
}

impl PictureBus {
    /// The picture-bus name, matching [`VideoFeed::picture_bus`]:
    /// `program`, `preview`, `clean`, `src:<id>` or `aux:<layout>`.
    #[must_use]
    pub fn as_str(&self) -> Cow<'_, str> {
        match self {
            Self::Program => Cow::Borrowed("program"),
            Self::Preview => Cow::Borrowed("preview"),
            Self::Clean => Cow::Borrowed("clean"),
            Self::Source(id) => Cow::Owned(format!("src:{id}")),
            Self::Cell(binding) => Cow::Owned(binding.address.picture_bus()),
            Self::Layout(layout) => Cow::Owned(format!("aux:{}", layout.id)),
        }
    }
}

/// A feed that cannot be built from config alone (a layout needs its body,
/// resolved by the control plane).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnroutableFeed;

impl TryFrom<&VideoFeed> for PictureBus {
    type Error = UnroutableFeed;

    fn try_from(feed: &VideoFeed) -> Result<Self, Self::Error> {
        match feed {
            VideoFeed::Bus(OutputBus::Program) => Ok(Self::Program),
            VideoFeed::Bus(OutputBus::Preview) => Ok(Self::Preview),
            VideoFeed::Bus(OutputBus::Clean) => Ok(Self::Clean),
            VideoFeed::Source(id) => Ok(Self::Source(id.clone())),
            _ => Err(UnroutableFeed),
        }
    }
}

/// One composed aux picture for one tick.
#[derive(Debug)]
pub struct AuxFrame {
    /// The output tick it was composed for.
    pub tick: u64,
    /// Increments when the bus's content source changes (a PVW selection change).
    pub generation: u64,
    /// The canvas-size picture.
    pub frame: Arc<Nv12Image>,
}

/// One aux writer, diagnostics readers. A racing sample is omitted rather
/// than mixing two writer generations. No retry or allocation on either end.
#[derive(Debug, Default)]
struct HistoryMeter {
    sequence: AtomicU64,
    generation: AtomicU64,
    reserved: AtomicU64,
    copied: AtomicU64,
    reused: AtomicU64,
    missing: AtomicU64,
    exhausted: AtomicU64,
    incompatible: AtomicU64,
}

impl HistoryMeter {
    fn publish(&self, feedback: &Feedback, generation: u64) {
        let Some(work) = feedback.run.work(&feedback.writer) else {
            return;
        };
        self.sequence.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        self.generation.store(generation, Ordering::Relaxed);
        self.reserved.store(
            u64::try_from(work.reserved_bytes).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        self.copied.store(work.copied_bytes, Ordering::Relaxed);
        self.reused.store(work.reused, Ordering::Relaxed);
        self.missing
            .store(feedback.missing_reads, Ordering::Relaxed);
        self.exhausted.store(work.exhausted, Ordering::Relaxed);
        self.incompatible
            .store(work.incompatible, Ordering::Relaxed);
        self.sequence.fetch_add(1, Ordering::Release);
    }

    fn read(&self, generation: u64) -> Option<multiview_control::output_routing::FrameStoreWork> {
        let seq = self.sequence.load(Ordering::Acquire);
        if seq == 0 || seq & 1 != 0 || generation != self.generation.load(Ordering::Relaxed) {
            return None;
        }
        let work = multiview_control::output_routing::FrameStoreWork {
            reserved_bytes: self.reserved.load(Ordering::Relaxed),
            copied_bytes: self.copied.load(Ordering::Relaxed),
            reused: self.reused.load(Ordering::Relaxed),
            missing_reads: self.missing.load(Ordering::Relaxed),
            exhausted: self.exhausted.load(Ordering::Relaxed),
            incompatible: self.incompatible.load(Ordering::Relaxed),
        };
        std::sync::atomic::fence(Ordering::Acquire);
        (seq == self.sequence.load(Ordering::Relaxed)).then_some(work)
    }
}

/// A picture bus's wait-free slot: the newest composed frame.
#[derive(Debug, Default)]
pub struct PictureBusSlot {
    // Assigned only by off-clock return planning. The clock never reads or
    // initializes this cell, even when it rotates the publication slot.
    #[cfg(feature = "ffmpeg")]
    review_generation: std::sync::OnceLock<u64>,
    /// The newest frame (read by the bake consumer without waiting).
    pub latest: SwapCell<Option<Arc<AuxFrame>>>,
    /// Frames published into this slot.
    pub composed: AtomicU64,
    /// Of those, frames that carry a successful overlay bake (a routed
    /// layout with overlays; diagnostics and tests).
    pub baked: AtomicU64,
    /// Frames that reused an immutable layout render or a previously fitted picture.
    pub reused: AtomicU64,
    /// Actual source/preview box-filter operations, excluding identity and cache hits.
    pub fitted: AtomicU64,
    shared_cells: AtomicU64,
    box_blits: AtomicU64,
    forwarded: AtomicU64,
    history: HistoryMeter,
}

impl PictureBusSlot {
    #[cfg(feature = "ffmpeg")]
    pub(crate) fn review_generation(&self) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        *self
            .review_generation
            .get_or_init(|| NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// Sample only on request; never republish routing state on every tick.
    #[must_use]
    pub fn work(&self) -> Option<multiview_control::output_routing::PictureWork> {
        let latest = self.latest.load()?;
        Some(multiview_control::output_routing::PictureWork {
            tick: latest.tick,
            width: latest.frame.width(),
            height: latest.frame.height(),
            published: self.composed.load(Ordering::Relaxed),
            fitted: self.fitted.load(Ordering::Relaxed),
            reused: self.reused.load(Ordering::Relaxed),
            shared_cells: self.shared_cells.load(Ordering::Relaxed),
            box_blits: self.box_blits.load(Ordering::Relaxed),
            forwarded: self.forwarded.load(Ordering::Relaxed),
            baked: self.baked.load(Ordering::Relaxed),
            history: self.history.read(latest.generation),
        })
    }

    fn record_layout(
        &self,
        before: crate::aux_layout::LayoutCounters,
        after: crate::aux_layout::LayoutCounters,
    ) {
        for (counter, delta) in [
            (&self.shared_cells, after.shared_fits - before.shared_fits),
            (&self.box_blits, after.box_blits - before.box_blits),
            (&self.forwarded, after.forwarded - before.forwarded),
        ] {
            if delta != 0 {
                counter.fetch_add(delta, Ordering::Relaxed);
            }
        }
    }
}

/// An output picture format a routed feed is composed at (#342): size and fit.
/// Colour, rate, scan and pixel format always equal the canvas (config
/// refuses anything else in slice B).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AuxFormat {
    /// Width in pixels (even).
    pub width: u32,
    /// Height in pixels (even).
    pub height: u32,
    /// How a picture is brought to this size.
    pub fit: OutputFit,
}

impl AuxFormat {
    /// A format of `width × height` with `fit`.
    #[must_use]
    pub const fn new(width: u32, height: u32, fit: OutputFit) -> Self {
        Self { width, height, fit }
    }

    /// The format of an output's BASE (Program) key: `None` whenever its size
    /// is the canvas's. The Program canvas is identity there (the fit is
    /// irrelevant for a canvas-sized picture, §12.4 P2), so such an output
    /// shares the canvas key and its zero-copy path.
    #[must_use]
    pub fn base_of_output(output: &multiview_config::Output, canvas: AuxCanvas) -> Option<Self> {
        let f = output.format()?;
        (f.width != canvas.width || f.height != canvas.height)
            .then(|| Self::new(f.width, f.height, f.fit))
    }

    /// The format a routed source/PVW FEED is composed at for an output:
    /// `None` only when it is the canvas size with the default fit (contain,
    /// centre) — exactly today's letterbox. A canvas-sized cover/fill or an
    /// anchored contain is honoured (#342 review M3).
    #[must_use]
    pub fn feed_of_output(output: &multiview_config::Output, canvas: AuxCanvas) -> Option<Self> {
        let f = output.format()?;
        let format = Self::new(f.width, f.height, f.fit);
        (format != Self::new(canvas.width, canvas.height, OutputFit::default())).then_some(format)
    }
}

/// One active routed feed the aux thread composes.
#[derive(Debug, Clone)]
pub struct AuxFeed {
    /// The bus (Program entries are ignored: Program is not composed here).
    pub bus: PictureBus,
    /// The output format composed (`None` = the canvas, as before #342).
    pub format: Option<AuxFormat>,
    /// Stable per-feed key (the bus name), so the thread's per-feed state is
    /// found without allocating each tick.
    pub key: Arc<str>,
    /// Where its frames go.
    pub slot: Arc<PictureBusSlot>,
}

impl AuxFeed {
    /// Build a feed for `bus` with a fresh slot.
    #[must_use]
    pub fn new(bus: PictureBus) -> Self {
        Self::with_format(bus, None)
    }

    /// Build a feed for `bus` composed at `format` (`None` = the canvas).
    #[must_use]
    pub fn with_format(bus: PictureBus, format: Option<AuxFormat>) -> Self {
        let key: Arc<str> = Arc::from(feed_name(&bus, format));
        Self {
            bus,
            format,
            key,
            slot: Arc::new(PictureBusSlot::default()),
        }
    }
}

/// The stable name of a (bus, format) feed: the bus name for the canvas
/// format, otherwise a distinct namespace with the variable-length bus
/// name last. Never parse user IDs as a format suffix. `transform:` sorts
/// after the native cell/preview/source keys, preserving the graph's native
/// fit ownership when an explicit format requests identical pixels.
#[must_use]
pub fn feed_name(bus: &PictureBus, format: Option<AuxFormat>) -> String {
    let name = match bus {
        PictureBus::Cell(binding) => Cow::Owned(binding.content_name()),
        _ => bus.as_str(),
    };
    match format {
        None => name.into_owned(),
        Some(f) => format!(
            "transform:{}x{}/{:?}/{:?}:{}",
            f.width, f.height, f.fit.mode, f.fit.anchor, name
        ),
    }
}

/// The active feed set, replaced whole by the consumer when it changes.
pub type AuxFeeds = Arc<SwapCell<Arc<Vec<AuxFeed>>>>;

/// One stored layout registered as an M/E source (#307): its engine key
/// (`layout:<id>`), its resolved body and the store the aux thread feeds.
#[derive(Debug, Clone)]
pub struct MeLayoutCompose {
    /// The engine source key, `layout:<id>`.
    pub key: Arc<str>,
    /// The resolved body (swapped whole on a live edit).
    pub body: Arc<crate::aux_layout::RoutedLayout>,
    /// The composed-picture store the Program drive samples.
    pub store: Arc<TileStore<Nv12Image>>,
}

/// The registered M/E layout sources, replaced whole by the registry.
pub type MeLayoutComposeSet = Arc<SwapCell<Arc<Vec<MeLayoutCompose>>>>;

/// Return the exact output PTS after this aux tick.
fn next_layout_pts(tick: AuxTick, clock: &OutputClock) -> MediaTime {
    clock.pts_at(tick.index.saturating_add(1))
}

/// Retain only the M/E output history Program may still sample. At tick T,
/// preserve the existing picture stamped at T; the next publication is
/// future-stamped at T+1 and cannot be selected by Program at T.
fn prune_layout_history(store: &TileStore<Nv12Image>, tick: AuxTick, clock: &OutputClock) {
    let _ = store.prune_through(clock.pts_at(tick.index));
}

/// Resolve a source id to its store. Must see sources added at runtime and must
/// never take a lock the clock holds (the pipeline passes a closure over the
/// catalogue `SwapCell`).
pub type StoreLookup = Arc<dyn Fn(&str) -> Option<Arc<TileStore<Nv12Image>>> + Send + Sync>;

/// `base`, falling back to the stores of the stored layouts registered as
/// M/E sources (#307 review M2), so `PictureBus::Preview` (and a routed
/// `src:` lookup) resolves `layout:<id>`. Wait-free: one `SwapCell` load
/// and a linear find over at most four entries, and only for an id `base`
/// does not know.
#[must_use]
pub fn with_me_layouts(base: StoreLookup, me_layouts: Option<MeLayoutComposeSet>) -> StoreLookup {
    let Some(set) = me_layouts else {
        return base;
    };
    Arc::new(move |id: &str| {
        base(id).or_else(|| {
            id.starts_with("layout:")
                .then(|| {
                    set.load()
                        .iter()
                        .find(|entry| entry.key.as_ref() == id)
                        .map(|entry| Arc::clone(&entry.store))
                })
                .flatten()
        })
    })
}

/// The output canvas the aux pictures match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuxCanvas {
    /// Width in pixels (even).
    pub width: u32,
    /// Height in pixels (even).
    pub height: u32,
    /// The canvas output colour tag.
    pub color: ColorInfo,
}

/// Owner handle of the aux thread. Dropping it never joins.
#[derive(Debug)]
pub struct RoutingAuxHandle {
    /// Raised on a panic or any exit of the thread.
    pub failed: Arc<AtomicBool>,
    /// The thread, for an optional bounded join at teardown (never on the consumer).
    pub join: Option<JoinHandle<()>>,
    /// Raised while the aux cadence is halved (§7 back-off).
    pub halved: Arc<AtomicBool>,
}

/// Everything the aux thread reads.
pub struct AuxInputs {
    /// Exact program cadence. The rounded back-off threshold is not a clock.
    pub cadence: Rational,
    /// Canonical tick clock for layout-source stamps. Aux input tick T is
    /// published at T+1 so Program keeps sampling the previous layout at T.
    pub output_clock: OutputClock,
    /// Ticks from the clock.
    pub rx: Receiver<AuxTick>,
    /// The channel's dropped-tick counter: a waiting tick skipped for a newer
    /// one counts like one dropped at a full channel.
    pub dropped: Arc<AtomicU64>,
    /// The active feeds.
    pub feeds: AuxFeeds,
    /// Store lookup over the live catalogue.
    pub stores: StoreLookup,
    /// The M/E's PVW source id, if a switcher exists.
    pub preview_selection: Option<Arc<SwapCell<Option<Arc<str>>>>>,
    /// The canvas.
    pub canvas: AuxCanvas,
    /// The canvas a routed layout composes onto (size, colour, background).
    pub layout_canvas: crate::aux_layout::LayoutCanvasSpec,
    /// Program's lateness, for the §7 back-off (filled once Program runs;
    /// `None` in tests that do not exercise it).
    pub program_lateness: Option<ProgramLateness>,
    /// The output tick period in nanoseconds (the back-off threshold is half).
    pub tick_ns: u64,
    /// Stored layouts registered as M/E sources (#307); `None` without a
    /// switcher.
    pub me_layouts: Option<MeLayoutComposeSet>,
    /// What a routed layout's overlay bake reads (`None`: layouts are
    /// published clean, as in builds without the `overlay` feature).
    #[cfg(feature = "overlay")]
    pub overlays: Option<crate::aux_overlays::AuxOverlayInputs>,
    /// Test-only gate around the actual M/E store publication. It does not
    /// change production scheduling or add a branch outside test builds.
    #[cfg(test)]
    pub me_publish_gate: Option<Arc<MePublishGate>>,
}

#[cfg(test)]
/// Deterministic test gate around clean M/E store publication.
pub struct MePublishGate {
    before: std::sync::mpsc::Sender<()>,
    before_ack: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    continue_publish: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    after: std::sync::mpsc::Sender<()>,
    after_ack: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    continue_after: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    test_continue_publish: std::sync::mpsc::Sender<()>,
    test_continue_after: std::sync::mpsc::Sender<()>,
}

#[cfg(test)]
impl MePublishGate {
    fn wait_before(&self) -> bool {
        self.before.send(()).is_ok()
            && self
                .continue_publish
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(3))
                .is_ok()
    }

    fn wait_after(&self) -> bool {
        self.after.send(()).is_ok()
            && self
                .continue_after
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(3))
                .is_ok()
    }
}

#[cfg(test)]
impl MePublishGate {
    fn new() -> Arc<Self> {
        let (before_tx, before_rx) = std::sync::mpsc::channel();
        let (continue_publish_tx, continue_publish_rx) = std::sync::mpsc::channel();
        let (after_tx, after_rx) = std::sync::mpsc::channel();
        let (continue_after_tx, continue_after_rx) = std::sync::mpsc::channel();
        Arc::new(Self {
            before: before_tx,
            before_ack: std::sync::Mutex::new(before_rx),
            continue_publish: std::sync::Mutex::new(continue_publish_rx),
            after: after_tx,
            after_ack: std::sync::Mutex::new(after_rx),
            continue_after: std::sync::Mutex::new(continue_after_rx),
            test_continue_publish: continue_publish_tx,
            test_continue_after: continue_after_tx,
        })
    }

    fn wait_publish_start(&self) -> bool {
        self.before_ack
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(3))
            .is_ok()
    }

    fn release_publish(&self) {
        let _ = self.test_continue_publish.send(());
    }

    fn wait_publish_done(&self) -> bool {
        self.after_ack
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_secs(3))
            .is_ok()
    }

    fn release_done(&self) {
        let _ = self.test_continue_after.send(());
    }
}

/// Program's lateness histogram, published once Program runs (the slot the
/// pipeline fills; `None` inside before that).
pub type ProgramLateness = Arc<SwapCell<Option<Arc<multiview_engine::lateness::TickLateness>>>>;

/// Program-lateness window of the §7 back-off.
pub const BACKOFF_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

/// ADR-0108 §7 "never degrade Program": when Program's tick lateness p99
/// over a [`BACKOFF_WINDOW`] exceeds half the tick, the aux thread halves its
/// cadence (composes even ticks only; picture buses hold) until a window
/// recovers. Reads Program's wait-free histogram only; never touches Program.
#[derive(Debug)]
pub struct BackOff {
    tick_ns: u64,
    window: Option<(
        std::time::Instant,
        multiview_engine::lateness::LatenessSnapshot,
    )>,
    halved: bool,
}

impl BackOff {
    /// A back-off for a tick of `tick_ns` nanoseconds (0 disables it).
    #[must_use]
    pub const fn new(tick_ns: u64) -> Self {
        Self {
            tick_ns,
            window: None,
            halved: false,
        }
    }

    /// The smallest integral lateness that is over half the tick:
    /// `L > tick/2` iff `L >= floor(tick/2) + 1`, for odd and even ticks
    /// alike. Never 0 while enabled (0 = disabled).
    #[must_use]
    pub const fn threshold_ns(&self) -> u64 {
        if self.tick_ns == 0 {
            0
        } else {
            self.tick_ns / 2 + 1
        }
    }

    /// Start a fresh window (Program's histogram was replaced: counts from
    /// two histograms never form a window). The halved state holds until
    /// the new window decides.
    pub fn rebase(&mut self) {
        self.window = None;
    }

    /// Whether the cadence is halved now.
    #[must_use]
    pub const fn halved(&self) -> bool {
        self.halved
    }

    /// Feed the cumulative lateness `now_counts` at `now`; returns whether
    /// the cadence is halved. A window decides only once it is
    /// [`BACKOFF_WINDOW`] long and holds at least one tick.
    pub fn observe(
        &mut self,
        now: std::time::Instant,
        now_counts: multiview_engine::lateness::LatenessSnapshot,
    ) -> bool {
        let Some((start, earlier)) = self.window else {
            self.window = Some((now, now_counts));
            return self.halved;
        };
        if now.saturating_duration_since(start) < BACKOFF_WINDOW {
            return self.halved;
        }
        let window = now_counts.since(&earlier);
        // Decide on the exact over-half-tick count, never on a bucket edge:
        // at 29.97 fps half a tick (16.683 ms) sits inside the 8..16.7 ms
        // bucket, so a bucketed p99 of "16.7 ms" fired on windows where no
        // tick was anywhere near half a tick late (mda001, Dec 2026).
        if let Some(late) = window.quantile_exceeds(990, self.threshold_ns()) {
            if late != self.halved {
                if late {
                    tracing::warn!(
                        over_half_tick = window.over(),
                        ticks = window.tally.watched(),
                        p99_bucket_ns = window.fine_quantile_upper_ns(990),
                        "routing-aux: Program is late; routed pictures compose every second tick"
                    );
                } else {
                    tracing::info!(
                        "routing-aux: Program recovered; routed pictures compose every tick"
                    );
                }
            }
            self.halved = late;
        }
        self.window = Some((now, now_counts));
        self.halved
    }

    /// Whether tick `index` is skipped (halved cadence: odd ticks).
    #[must_use]
    pub const fn skips(&self, index: u64) -> bool {
        self.halved && index % 2 == 1
    }
}

/// Spawn the `routing-aux` thread.
///
/// # Errors
/// Returns the OS error if the thread cannot be spawned.
pub fn spawn_routing_aux(inputs: AuxInputs) -> std::io::Result<RoutingAuxHandle> {
    let failed = Arc::new(AtomicBool::new(false));
    let thread_failed = Arc::clone(&failed);
    let halved = Arc::new(AtomicBool::new(false));
    let thread_halved = Arc::clone(&halved);
    let join = std::thread::Builder::new()
        .name("routing-aux".to_owned())
        .spawn(move || {
            let _guard = FailGuard(Arc::clone(&thread_failed));
            lower_priority();
            run(&inputs, &thread_failed, &thread_halved);
        })?;
    Ok(RoutingAuxHandle {
        failed,
        join: Some(join),
        halved,
    })
}

/// Raises `failed` however the thread ends (§4.4 drop guard).
struct FailGuard(Arc<AtomicBool>);

impl Drop for FailGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[cfg(all(
    target_os = "linux",
    any(feature = "moq-output", feature = "heartbeat")
))]
fn lower_priority() {
    // On Linux the nice value is per thread; `who = 0` names the calling thread.
    let requested_nice = multiview_clocksys::ThreadClass::Layout.nice();
    if let Err(error) = rustix::process::setpriority_process(None, requested_nice) {
        tracing::warn!(%error, "routing-aux: could not lower thread priority");
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(feature = "moq-output", feature = "heartbeat")
)))]
fn lower_priority() {
    tracing::info!("routing-aux: runs at normal priority (no priority control in this build)");
}

/// The newest waiting tick, or `tick` when none waits. After a slow pass older
/// ticks wait: working them off in order keeps every picture a full queue
/// behind for as long as a pass costs more than a tick (#745). Never blocks.
///
/// `history` is asked after each tick taken off the queue. Once a layout with
/// history is there, no tick is skipped: the one taken is returned second and
/// comes next. So only ticks from before that layout was published are skipped.
fn newest_tick(
    mut tick: AuxTick,
    waiting: impl Iterator<Item = AuxTick>,
    history: impl Fn() -> bool,
    backoff: &BackOff,
    dropped: &AtomicU64,
) -> (AuxTick, Option<AuxTick>) {
    for newer in waiting {
        if history() {
            return (tick, Some(newer));
        }
        // An odd tick is no picture at the halved cadence: never give up a
        // waiting even one for it.
        if backoff.skips(newer.index) {
            continue;
        }
        if !backoff.skips(tick.index) {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
        tick = newer;
    }
    (tick, None)
}

/// Which received tick the aux thread composes (§7 back-off and #745).
struct Pacer {
    backoff: BackOff,
    watched: Option<Arc<multiview_engine::lateness::TickLateness>>,
    /// A tick taken off the queue that comes next (a layout has history).
    carried: Option<AuxTick>,
}

impl Pacer {
    const fn new(tick_ns: u64) -> Self {
        Self {
            backoff: BackOff::new(tick_ns),
            watched: None,
            carried: None,
        }
    }

    /// The tick to compose now that `tick` was received at `now`; `None`
    /// holds every routed picture. Never blocks.
    fn next(
        &mut self,
        inputs: &AuxInputs,
        halved: &AtomicBool,
        now: std::time::Instant,
        mut tick: AuxTick,
    ) -> Option<AuxTick> {
        // The cadence first: it says which waiting ticks are pictures.
        self.observe(inputs, halved, now);
        (tick, self.carried) = newest_tick(
            tick,
            inputs.rx.try_iter(),
            || has_history(&inputs.feeds.load()),
            &self.backoff,
            &inputs.dropped,
        );
        (!self.backoff.skips(tick.index)).then_some(tick)
    }

    /// Decide the cadence from Program's lateness.
    fn observe(&mut self, inputs: &AuxInputs, halved: &AtomicBool, now: std::time::Instant) {
        let Some(metrics) = inputs
            .program_lateness
            .as_ref()
            .and_then(|slot| slot.load())
        else {
            return;
        };
        if !self
            .watched
            .as_ref()
            .is_some_and(|w| Arc::ptr_eq(w, &metrics))
        {
            // A new Program histogram (first run or a replacement):
            // watch it and start a fresh window on it.
            metrics.watch_over_ns(self.backoff.threshold_ns());
            self.backoff.rebase();
            self.watched = Some(Arc::clone(&metrics));
        }
        halved.store(
            self.backoff.observe(now, metrics.snapshot()),
            Ordering::Relaxed,
        );
    }
}

/// Whether a layout in `feeds` reads its own earlier pictures: it needs one
/// per tick, because a skipped tick is a gap in its history.
fn has_history(feeds: &[AuxFeed]) -> bool {
    feeds
        .iter()
        .any(|f| matches!(&f.bus, PictureBus::Layout(layout) if layout.has_private_history()))
}

fn run(inputs: &AuxInputs, failed: &AtomicBool, halved: &AtomicBool) {
    let mut state = AuxState::default();
    let mut pacer = Pacer::new(inputs.tick_ns);
    while let Some(tick) = pacer.carried.take().or_else(|| inputs.rx.recv().ok()) {
        let Some(tick) = pacer.next(inputs, halved, std::time::Instant::now(), tick) else {
            continue; // halved cadence: every routed picture holds this tick
        };
        let body = std::panic::catch_unwind(AssertUnwindSafe(|| state.tick(inputs, tick)));
        if body.is_err() {
            failed.store(true, Ordering::Release);
            tracing::error!("routing-aux: a compose panicked; routed feeds fall back to Program");
            return;
        }
    }
}

#[derive(Default)]
struct AuxState {
    source_plan: Option<SourcePlan>,
    last_window: Option<u64>,
    /// Exactly one observation per source in this aux tick, including absence.
    /// Distinct from post-bake M/E stores, which publish later in this tick.
    samples: TickSamples,
    /// Last tick's physical fits. No source reference (even a Weak would
    /// deny exclusive mutation of reusable decoder slots). The weak output
    /// targets the publication wrapper, not a mutable ring image.
    fitted: HashMap<(std::num::NonZeroU64, BoxFit), FittedPicture>,
    feeds_seen: Option<Arc<Vec<AuxFeed>>>,
    per_feed: HashMap<Arc<str>, FeedState>,
    me_seen: Option<Arc<Vec<MeLayoutCompose>>>,
    /// Per M/E layout key: its compose state (rebuilt when the body changes).
    per_me_layout: HashMap<Arc<str>, MeLayoutState>,
    layout_plan: LayoutRenderPlan,
    /// Set when the feed set or a layout body changed: `wanted` is
    /// recomputed at the end of that tick only (never per tick).
    #[cfg(feature = "overlay")]
    bakes_changed: bool,
    /// This tick's composed layouts awaiting their overlay bake. Reused every
    /// tick (cleared, never shrunk): bounded by the active layout feeds.
    #[cfg(feature = "overlay")]
    pending: Vec<PendingBake>,
    /// Per registered M/E layout key: the source ids its body binds, for
    /// the tally (a source inside `layout:<id>` on PGM/PVW is on PGM/PVW).
    /// Rebuilt only when the M/E set changes (a body change replaces the
    /// set), never per tick.
    #[cfg(feature = "overlay")]
    me_bound: MeBound,
}

#[derive(Default)]
struct TickSamples(HashMap<Arc<str>, multiview_framestore::TileRead<Nv12Image>>);

impl TickSamples {
    fn observe(
        &mut self,
        id: &Arc<str>,
        inputs: &AuxInputs,
        tick: AuxTick,
    ) -> multiview_framestore::TileRead<Nv12Image> {
        self.0
            .entry(Arc::clone(id))
            .or_insert_with(|| {
                (inputs.stores)(id).map_or(multiview_framestore::TileRead::NoSignal, |store| {
                    store.read_at(tick.pts)
                })
            })
            .clone()
    }
}

struct SharedLayoutRender {
    body: Arc<crate::aux_layout::RoutedLayout>,
    picture: Arc<Nv12Image>,
    states: Vec<(Arc<str>, multiview_core::traits::SourceState)>,
    frames: Vec<Option<Arc<Nv12Image>>>,
}

/// A slot owns its metadata storage across ticks, but no image survives the
/// compose pass here. Each bake retains just its own required probe frames.
#[derive(Default)]
struct LayoutRenderSlot {
    active: Option<SharedLayoutRender>,
    states: Vec<(Arc<str>, multiview_core::traits::SourceState)>,
    frames: Vec<Option<Arc<Nv12Image>>>,
}

impl LayoutRenderSlot {
    fn release(&mut self) {
        if let Some(mut render) = self.active.take() {
            render.states.clear();
            render.frames.clear();
            self.states = render.states;
            self.frames = render.frames;
        }
    }

    fn publish(&mut self, canvas: &crate::aux_layout::LayoutCanvas, picture: &Arc<Nv12Image>) {
        self.release();
        self.states.extend_from_slice(canvas.cell_states());
        self.frames.extend_from_slice(canvas.cell_frames());
        self.active = Some(SharedLayoutRender {
            body: Arc::clone(canvas.layout()),
            picture: Arc::clone(picture),
            states: std::mem::take(&mut self.states),
            frames: std::mem::take(&mut self.frames),
        });
    }

    fn reuse(&mut self, samples: &TickSamples, needs_frames: bool) -> Option<&SharedLayoutRender> {
        let render = self.active.as_mut()?;
        if needs_frames && render.frames.is_empty() {
            // A clean producer kept no probes. Recover the exact observations
            // that drew its cells, including repeated sources and NoSignal.
            // Never re-read a store, substitute a slate, or guess a missing row.
            for (id, _) in &render.states {
                let Some(read) = samples.0.get(id) else {
                    render.frames.clear();
                    return None;
                };
                render.frames.push(read.frame().cloned());
            }
        }
        shared_render_metadata_ok(render, needs_frames).then_some(render)
    }
}

struct FittedPicture {
    output: std::sync::Weak<AuxFrame>,
    tick: u64,
}

/// Only a full crop filling the entire destination can represent a scaled
/// cell. Letterbox bars and cropped covers are never interchangeable here.
fn cell_fit(
    fitted: &HashMap<(std::num::NonZeroU64, BoxFit), FittedPicture>,
    tile: &Nv12Image,
    width: u32,
    height: u32,
) -> Option<Arc<Nv12Image>> {
    let fit = BoxFit {
        width,
        height,
        crop: Rect::full(tile.width(), tile.height()),
        dst: Rect::full(width, height),
    };
    let publication = fitted
        .get(&(tile.publication_id()?, fit))?
        .output
        .upgrade()?;
    Some(Arc::clone(&publication.frame))
}

fn same_layout_render(
    a: &crate::aux_layout::RoutedLayout,
    b: &crate::aux_layout::RoutedLayout,
) -> bool {
    // Overlay and audio settings do not change the clean pixel render. Each
    // consumer still owns its own bake and current tally snapshot.
    a.layout == b.layout && a.slates == b.slates && a.sampling == b.sampling
}

/// Group equivalent immutable bodies once per registry change. Instance names
/// and revisions affect routing, not pixels. Indices are valid only for the
/// captured feed and M/E arrays; singleton renders need no metadata snapshot.
#[derive(Default)]
struct LayoutRenderPlan {
    feeds: Vec<Option<usize>>,
    mixer: Vec<Option<usize>>,
    renders: Vec<LayoutRenderSlot>,
}

impl LayoutRenderPlan {
    fn compile(feeds: &[AuxFeed], mixer: &[MeLayoutCompose]) -> Self {
        let mut classes: Vec<(&crate::aux_layout::RoutedLayout, usize)> = Vec::new();
        let routed = feeds.iter().map(|feed| match &feed.bus {
            // A prior picture belongs to this instance and revision alone.
            PictureBus::Layout(layout) if !layout.has_private_history() => {
                Some(layout.body.as_ref())
            }
            _ => None,
        });
        let mut indices = Vec::with_capacity(feeds.len() + mixer.len());
        for body in routed.chain(mixer.iter().map(|entry| Some(entry.body.as_ref()))) {
            indices.push(body.map(|body| {
                if let Some((index, (_, count))) = classes
                    .iter_mut()
                    .enumerate()
                    .find(|(_, (other, _))| same_layout_render(body, other))
                {
                    *count += 1;
                    index
                } else {
                    classes.push((body, 1));
                    classes.len() - 1
                }
            }));
        }
        let mut renders = Vec::new();
        let slots: Vec<_> = classes
            .into_iter()
            .map(|(_, count)| {
                (count > 1).then(|| {
                    renders.push(LayoutRenderSlot::default());
                    renders.len() - 1
                })
            })
            .collect();
        for index in &mut indices {
            *index = index.and_then(|i| slots.get(i).copied().flatten());
        }
        Self {
            mixer: indices.split_off(feeds.len()),
            feeds: indices,
            renders,
        }
    }
}

fn shared_render_metadata_ok(render: &SharedLayoutRender, needs_frames: bool) -> bool {
    !needs_frames
        || render.frames.len()
            == render
                .body
                .layout
                .cells
                .iter()
                .filter(|cell| cell.source.is_some())
                .count()
}

/// Per M/E layout key, the source ids its body binds.
#[cfg(feature = "overlay")]
type MeBound = Vec<(Arc<str>, std::collections::HashSet<String>)>;

/// The aux bakes' tally (M1): a source is on Program when the consumer's
/// snapshot names it OR names an M/E layout source whose body binds it;
/// on Preview likewise for the PVW selection. No allocation: set lookups
/// over at most [`multiview_engine::switcher_layouts::MAX_ME_LAYOUT_SOURCES`]
/// keys.
#[cfg(feature = "overlay")]
struct MeTally<'a> {
    signals: &'a crate::aux_overlays::AuxOverlaySignals,
    preview: Option<&'a str>,
    me: &'a [(Arc<str>, std::collections::HashSet<String>)],
}

#[cfg(feature = "overlay")]
impl crate::aux_overlays::TallyLookup for MeTally<'_> {
    fn is_program(&self, id: &str) -> bool {
        self.signals.program.contains(id)
            || self
                .me
                .iter()
                .any(|(key, bound)| self.signals.program.contains(&**key) && bound.contains(id))
    }

    fn is_preview(&self, id: &str) -> bool {
        self.preview == Some(id)
            || self
                .me
                .iter()
                .any(|(key, bound)| self.preview == Some(&**key) && bound.contains(id))
    }
}

/// The wanted set (M2): the M/E layout `keys` first (so the snapshot says
/// which layout is on Program), then each bake's bound sources (at most
/// [`crate::aux_overlays::MAX_BAKED_CELLS`] per bake), deduplicated before
/// the [`crate::aux_overlays::MAX_WANTED_SOURCES`] cap.
#[cfg(feature = "overlay")]
fn wanted_set<'a, B>(
    keys: impl Iterator<Item = &'a str>,
    bakes: impl Iterator<Item = B>,
) -> std::collections::HashSet<String>
where
    B: Iterator<Item = &'a str>,
{
    crate::aux_overlays::collect_wanted(
        keys.chain(bakes.flat_map(|b| b.take(crate::aux_overlays::MAX_BAKED_CELLS))),
        crate::aux_overlays::MAX_WANTED_SOURCES,
    )
}

/// One M/E layout source's compose state (#307): its canvas and, in
/// overlay builds, its overlay bake (both rebuilt when the body changes).
#[derive(Default)]
struct MeLayoutState {
    /// Successful final render only, cleared before returning from the tick.
    /// A store read would also accept last-good pixels after a missed render.
    rendered: Option<Arc<Nv12Image>>,
    /// `None`: a body for another canvas size (never composed).
    canvas: Option<crate::aux_layout::LayoutCanvas>,
    /// The layout's overlay bake (`None`: every layer off, no overlay
    /// inputs, or no canvas). Rebuilt with `canvas`.
    #[cfg(feature = "overlay")]
    bake: Option<crate::aux_overlays::LayoutOverlayBake>,
}

/// Where a baked layout picture is published.
#[cfg(feature = "overlay")]
enum BakeTarget {
    /// A routed layout's picture-bus slot (its state lives in `per_feed`).
    Bus {
        slot: Arc<PictureBusSlot>,
        generation: u64,
    },
    /// An M/E layout source's `layout:<id>` store (its state lives in
    /// `per_me_layout`), published at the next tick's exact PTS.
    MeStore { store: Arc<TileStore<Nv12Image>> },
}

/// One composed layout picture awaiting its overlay bake this tick. The
/// layout's canvas and bake are moved out of its [`FeedState`] (or
/// [`MeLayoutState`]) for the bake (so several bakes can run at once) and
/// moved back after it.
#[cfg(feature = "overlay")]
struct PendingBake {
    key: Arc<str>,
    target: BakeTarget,
    picture: Arc<Nv12Image>,
    canvas: crate::aux_layout::LayoutCanvas,
    bake: crate::aux_overlays::LayoutOverlayBake,
    out: Option<Arc<Nv12Image>>,
}

/// At most this many layout bakes run at once (the aux thread + scoped
/// threads); config caps routed layouts at the same bound.
#[cfg(feature = "overlay")]
pub const MAX_PARALLEL_BAKES: usize = multiview_config::routing::MAX_AUX_CANVASES_LIMIT;

/// The name of a scoped layout-bake thread (the first bake of a tick runs on
/// `routing-aux` itself).
#[cfg(feature = "overlay")]
pub const BAKE_THREAD_NAME: &str = "routing-aux-bake";

#[derive(Default)]
struct FeedState {
    feedback_plan: Option<Arc<FeedbackPlan>>,
    feedback: Option<Box<Feedback>>,
    source: Option<Arc<str>>,
    /// Registration identity survives a registry republish, not a body swap.
    registration: Option<std::sync::Weak<TileStore<Nv12Image>>>,
    generation: u64,
    ring: BlitRing,
    warned_color: bool,
    /// A routed layout's compose state (rebuilt when the body changes).
    layout: Option<crate::aux_layout::LayoutCanvas>,
    /// A routed layout's overlay bake (`None`: every layer off, or no
    /// overlay inputs). Rebuilt with `layout`.
    #[cfg(feature = "overlay")]
    bake: Option<crate::aux_overlays::LayoutOverlayBake>,
}

/// The first graph partition: source or dynamic preview selection -> requested
/// video representations. A missing picture still carries source identity for
/// the generation fence. Layout-backed selections are finished after bake.
struct SourcePlan {
    run: Execution<(Arc<str>, Option<Arc<Nv12Image>>)>,
    names: HashMap<String, Arc<str>>,
    destinations: HashMap<Arc<str>, usize>,
}

impl SourcePlan {
    fn compile(feeds: &[AuxFeed], cadence: Rational) -> Result<Self, CompileError> {
        let mut graph = Graph::default();
        let mut names = HashMap::new();
        let mut destinations = HashMap::new();
        for (index, feed) in feeds.iter().enumerate() {
            let root = match &feed.bus {
                PictureBus::Source(id)
                | PictureBus::Cell(multiview_control::output_routing::CellBinding {
                    input: id,
                    ..
                }) => {
                    names
                        .entry(id.clone())
                        .or_insert_with(|| Arc::from(id.as_str()));
                    let source = Bus::local(Producer::Source { id: id.clone() }, Plane::Video);
                    if let PictureBus::Cell(binding) = &feed.bus {
                        // A rebind may prime the successor while the outgoing
                        // owner is still on air. Never join those two inputs.
                        let mut cell = (*binding.address).clone().into_video_bus();
                        cell.tap = Tap::Derived {
                            key: format!("input:{id}"),
                        };
                        graph.connect(&cell, &source)?;
                        cell
                    } else {
                        source
                    }
                }
                PictureBus::Preview => Bus::local(
                    Producer::Mixer {
                        id: "preview".into(),
                    },
                    Plane::Video,
                ),
                _ => continue,
            };
            let mut fit = root.clone();
            fit.tap = Tap::Derived {
                key: feed.key.to_string(),
            };
            graph.connect(&fit, &root)?;
            destinations.insert(Arc::clone(&feed.key), index);
        }
        Ok(Self {
            run: graph.compile(cadence, 0)?,
            names,
            destinations,
        })
    }
}

impl AuxState {
    /// Defensive admission for direct registry publishers, in addition to
    /// the router's take/set preflight. Existing writers take precedence.
    /// A coalesced publication may shrink one writer and grow another:
    /// release replaced pools before allocating in arbitrary feed order.
    fn reconcile_history(&mut self, feeds: &[AuxFeed], inputs: &AuxInputs, mut available: usize) {
        for feed in feeds {
            let Some(state) = self.per_feed.get_mut(&feed.key) else {
                continue;
            };
            if state.feedback.is_none() {
                continue;
            }
            if let PictureBus::Layout(layout) = &feed.bus {
                let same_slot = self
                    .feeds_seen
                    .as_ref()
                    .is_some_and(|old| old.iter().any(|f| Arc::ptr_eq(&f.slot, &feed.slot)));
                if same_slot
                    && state.feedback_plan == layout.feedback
                    && state
                        .layout
                        .as_ref()
                        .is_some_and(|c| Arc::ptr_eq(c.layout(), &layout.body))
                {
                    available = available.saturating_sub(layout.history_bytes());
                    continue;
                }
            }
            state.feedback = None;
        }
        for feed in feeds {
            let PictureBus::Layout(layout) = &feed.bus else {
                continue;
            };
            let Some(plan) = &layout.feedback else {
                continue;
            };
            let state = self.per_feed.entry(Arc::clone(&feed.key)).or_default();
            if state.feedback.is_some() {
                continue;
            }
            let spec = inputs.layout_canvas;
            let canvas = &layout.body.layout.canvas;
            if available >= plan.bytes && (spec.width, spec.height) == (canvas.width, canvas.height)
            {
                state.feedback = Feedback::compile(plan, layout, inputs).map(Box::new);
            }
            if state.feedback.is_some() {
                available -= plan.bytes;
            } else {
                tracing::warn!(layout=%layout.id,available,requested=plan.bytes,"holding routed layout: frame store unavailable");
            }
        }
    }

    fn update_demand(
        &mut self,
        feeds: &Arc<Vec<AuxFeed>>,
        me: Option<&Arc<Vec<MeLayoutCompose>>>,
        inputs: &AuxInputs,
    ) -> Result<(), CompileError> {
        let changed = self
            .feeds_seen
            .as_ref()
            .is_none_or(|seen| !Arc::ptr_eq(seen, feeds));
        if changed {
            // Compile only on revision changes, on routing-aux, never on the
            // program clock. Never execute an old plan against new slots.
            self.source_plan = Some(SourcePlan::compile(feeds, inputs.cadence)?);
            // Rare (a take or a close): forget state of feeds no longer active.
            self.per_feed
                .retain(|key, _| feeds.iter().any(|f| f.key == *key));
            self.reconcile_history(feeds, inputs, MAX_HISTORY_BYTES);
            self.feeds_seen = Some(Arc::clone(feeds));
            #[cfg(feature = "overlay")]
            {
                self.bakes_changed = true;
            }
        }
        let me_changed = match (&self.me_seen, me) {
            (Some(old), Some(current)) => !Arc::ptr_eq(old, current),
            (None, None) => false,
            _ => true,
        };
        if changed || me_changed {
            self.layout_plan =
                LayoutRenderPlan::compile(feeds, me.map_or(&[], |set| set.as_slice()));
        }
        if me_changed {
            if let Some(set) = me {
                self.per_me_layout
                    .retain(|key, _| set.iter().any(|entry| entry.key == *key));
                self.me_seen = Some(Arc::clone(set));
                // The tally's per-key bound sources (and the keys in `wanted`);
                // a set change (a key added or dropped, with or without a
                // bake) recomputes `wanted` once.
                #[cfg(feature = "overlay")]
                {
                    self.me_bound = set
                        .iter()
                        .map(|entry| {
                            let bound = entry
                                .body
                                .layout
                                .cells
                                .iter()
                                .filter_map(|c| c.source.clone())
                                .collect();
                            (Arc::clone(&entry.key), bound)
                        })
                        .collect();
                    self.bakes_changed = true;
                }
            } else {
                self.per_me_layout.clear();
                self.me_seen = None;
                #[cfg(feature = "overlay")]
                {
                    self.me_bound.clear();
                    self.bakes_changed = true;
                }
            }
        }
        Ok(())
    }

    /// Drop cache references to decoder and canvas surfaces before any bake.
    /// Reuse the allocations, bounded by the active render groups and sources.
    fn finish_compose(&mut self) {
        for slot in &mut self.layout_plan.renders {
            slot.release();
        }
        self.samples.0.clear();
    }

    fn select_input(&mut self, feed: &AuxFeed, source: &Arc<str>) {
        // Switching through a missing input still fences the generation.
        let entry = self.per_feed.entry(Arc::clone(&feed.key)).or_default();
        if entry.source.as_ref() != Some(source) {
            entry.generation = entry.generation.wrapping_add(1);
            entry.source = Some(Arc::clone(source));
            entry.registration = None;
        }
    }

    fn tick(&mut self, inputs: &AuxInputs, tick: AuxTick) {
        if self.last_window.is_some_and(|last| last >= tick.index) {
            return;
        }
        let Some(window) = PresentationWindow::new(tick.index, inputs.cadence, 0) else {
            return;
        };
        let feeds = inputs.feeds.load();
        let me = inputs.me_layouts.as_ref().map(|set| set.load());
        if let Err(error) = self.update_demand(&feeds, me.as_ref(), inputs) {
            tracing::error!(%error, "invalid aux video graph");
            return;
        }
        // Latch preview once across all output formats. When it names an M/E
        // store, the current render is routed directly to aux output, while
        // Program's store read stays one tick behind.
        let preview = inputs.preview_selection.as_ref().and_then(|s| s.load());
        let mut delayed_reads = false;
        let Some(mut plan) = self.source_plan.take() else {
            return;
        };
        let accepted = plan.run.tick(window, |bus, dependencies| {
            let Tap::Derived { key } = &bus.tap else {
                let source = match &bus.producer {
                    Producer::Source { id } => plan.names.get(id)?,
                    Producer::Mixer { .. } => preview.as_ref()?,
                    _ => return None,
                };
                let frame = if source.starts_with("layout:") && me.is_some() {
                    delayed_reads = true;
                    None
                } else {
                    self.samples.observe(source, inputs, tick).frame().cloned()
                };
                return Some((Arc::clone(source), frame));
            };
            if matches!(bus.producer, Producer::Cell { .. }) && key.starts_with("input:") {
                return dependencies.iter().next()?.1.cloned();
            }
            let feed = feeds.get(*plan.destinations.get(key.as_str())?)?;
            let (source, frame) = dependencies.iter().next()?.1?;
            self.select_input(feed, source);
            if let Some(tile) = frame {
                self.publish_input(inputs, tick, feed, tile);
            }
            None
        });
        self.source_plan = Some(plan);
        if !accepted {
            return;
        }
        self.last_window = Some(tick.index);
        self.fitted.retain(|_, frame| frame.tick == tick.index);
        // Resolve source fits first regardless of route insertion order. Only
        // this tick's successful fits may participate in a layout render.
        for (index, feed) in feeds.iter().enumerate() {
            if let PictureBus::Layout(layout) = &feed.bus {
                let slot = self.layout_plan.feeds.get(index).copied().flatten();
                self.compose_layout(inputs, feed, layout, tick, slot, window);
            }
        }
        if let Some(set) = &me {
            self.compose_me_layouts(inputs, tick, set);
        }
        self.finish_compose();
        #[cfg(feature = "overlay")]
        self.bake_layouts(inputs, tick, preview.as_deref());
        if let Some(set) = me.filter(|_| delayed_reads) {
            // Use only this tick's successful final render, from the captured
            // registry. Neither an old held frame nor a concurrent replacement
            // may appear as fresh content. All formats share the same pixels.
            for feed in feeds.iter() {
                let id = match &feed.bus {
                    PictureBus::Preview => preview.as_deref(),
                    PictureBus::Source(id) => Some(id.as_str()),
                    PictureBus::Cell(binding) => Some(binding.input.as_str()),
                    _ => None,
                };
                let Some(id) = id.filter(|id| id.starts_with("layout:")) else {
                    continue;
                };
                let Some(tile) = self.per_me_layout.get(id).and_then(|s| s.rendered.clone()) else {
                    continue;
                };
                let Some(layout) = set.iter().find(|l| l.key.as_ref() == id) else {
                    continue;
                };
                if let Some(entry) = self.per_feed.get_mut(&feed.key) {
                    let registration = Arc::downgrade(&layout.store);
                    if entry
                        .registration
                        .as_ref()
                        .is_some_and(|old| !old.ptr_eq(&registration))
                    {
                        entry.generation = entry.generation.wrapping_add(1);
                    }
                    entry.registration = Some(registration);
                }
                self.publish_input(inputs, tick, feed, &tile);
            }
        }
        for state in self.per_me_layout.values_mut() {
            state.rendered = None;
        }
        #[cfg(feature = "overlay")]
        self.refresh_wanted(inputs);
    }

    fn publish_input(
        &mut self,
        inputs: &AuxInputs,
        tick: AuxTick,
        feed: &AuxFeed,
        tile: &Arc<Nv12Image>,
    ) {
        let Some(entry) = self.per_feed.get_mut(&feed.key) else {
            return;
        };
        let (picture, key) = if passes_through(tile, inputs.canvas, feed.format) {
            (Arc::clone(tile), None)
        } else {
            let Some(fit) = BoxFit::resolve(tile, inputs.canvas, feed.format) else {
                return;
            };
            let key = tile.publication_id().map(|id| (id, fit));
            let cached = key
                .and_then(|key| self.fitted.get(&key))
                .and_then(|f| f.output.upgrade());
            let picture = if let Some(previous) = cached {
                feed.slot.reused.fetch_add(1, Ordering::Relaxed);
                Arc::clone(&previous.frame)
            } else if let Some(frame) = entry.fit(tile, inputs.canvas, fit) {
                feed.slot.fitted.fetch_add(1, Ordering::Relaxed);
                frame
            } else {
                return;
            };
            (picture, key)
        };
        let publication = Arc::new(AuxFrame {
            tick: tick.index,
            generation: entry.generation,
            frame: picture,
        });
        if let Some(key) = key {
            self.fitted.insert(
                key,
                FittedPicture {
                    output: Arc::downgrade(&publication),
                    tick: tick.index,
                },
            );
        }
        feed.slot.latest.store(Some(publication));
        feed.slot.composed.fetch_add(1, Ordering::Relaxed);
    }

    /// Bake every composed layout of this tick and publish it. One bake runs
    /// on the aux thread itself (no spawn); with several, each further bake
    /// runs on its own scoped thread, so the tick's wall time is the slowest
    /// bake, not the sum. Bounded: at most [`MAX_PARALLEL_BAKES`] at once
    /// (any beyond run on the aux thread after). A panic in a scoped bake
    /// propagates out of the scope, so `run`'s `catch_unwind` raises
    /// `failed` (§4.4).
    #[cfg(feature = "overlay")]
    fn bake_layouts(&mut self, inputs: &AuxInputs, tick: AuxTick, preview: Option<&str>) {
        if self.pending.is_empty() {
            return;
        }
        let signals = inputs
            .overlays
            .as_ref()
            .map(|o| o.signals.load())
            .unwrap_or_default();
        let signals = signals.as_ref();
        let tally = MeTally {
            signals,
            preview,
            me: &self.me_bound,
        };
        let tally = &tally;
        let run = |item: &mut PendingBake| {
            item.out = Some(item.bake.bake_with_tally(
                &item.picture,
                tick.pts,
                item.canvas.cell_states(),
                item.canvas.cell_frames(),
                signals,
                tally,
            ));
            item.canvas.release_probe_frames();
        };
        if let Some((first, rest)) = self.pending.split_first_mut() {
            if rest.is_empty() {
                run(first);
            } else {
                std::thread::scope(|scope| {
                    for item in rest.iter_mut().take(MAX_PARALLEL_BAKES - 1) {
                        // A failed spawn leaves `out` empty: baked inline below.
                        let _spawned = std::thread::Builder::new()
                            .name(BAKE_THREAD_NAME.to_owned())
                            .spawn_scoped(scope, || run(item));
                    }
                    run(first);
                });
            }
        }
        for mut item in self.pending.drain(..) {
            if item.out.is_none() {
                run(&mut item);
            }
            // A failed bake (or none) publishes the clean picture.
            let frame = item.out.take().unwrap_or_else(|| Arc::clone(&item.picture));
            match item.target {
                BakeTarget::Bus { slot, generation } => {
                    if !Arc::ptr_eq(&frame, &item.picture) {
                        slot.baked.fetch_add(1, Ordering::Relaxed);
                    }
                    slot.latest.store(Some(Arc::new(AuxFrame {
                        tick: tick.index,
                        generation,
                        frame,
                    })));
                    slot.composed.fetch_add(1, Ordering::Relaxed);
                    if let Some(entry) = self.per_feed.get_mut(&item.key) {
                        entry.layout = Some(item.canvas);
                        entry.bake = Some(item.bake);
                    }
                }
                BakeTarget::MeStore { store } => {
                    #[cfg(test)]
                    if let Some(gate) = &inputs.me_publish_gate {
                        assert!(gate.wait_before(), "test released pre-publish gate");
                    }
                    prune_layout_history(store, tick, &inputs.output_clock);
                    store.publish_arc(
                        Arc::clone(&frame),
                        next_layout_pts(tick, &inputs.output_clock),
                    );
                    #[cfg(test)]
                    if let Some(gate) = &inputs.me_publish_gate {
                        assert!(gate.wait_after(), "test released post-publish gate");
                    }
                    // Do not latch the future-stamped frame before Program
                    // samples the prior picture at this tick boundary.
                    if let Some(entry) = self.per_me_layout.get_mut(&item.key) {
                        entry.rendered = Some(frame);
                        entry.canvas = Some(item.canvas);
                        entry.bake = Some(item.bake);
                    }
                }
            }
        }
    }

    /// Raise `wanted` while some active layout feed or M/E layout source
    /// bakes overlays (the bake consumer then publishes its signals).
    /// Recomputed only when the feed set, the M/E layout set or a body
    /// changed — not per tick.
    #[cfg(feature = "overlay")]
    fn refresh_wanted(&mut self, inputs: &AuxInputs) {
        if !std::mem::take(&mut self.bakes_changed) {
            return;
        }
        if let Some(overlays) = inputs.overlays.as_ref() {
            // Bounded by construction: at most MAX_PARALLEL_BAKES baking
            // routed layouts (config caps routed layouts at the same bound)
            // plus at most MAX_ME_LAYOUT_SOURCES M/E layout sources, of at
            // most MAX_BAKED_CELLS cells each (larger layouts get no bake),
            // plus the M/E layout keys while anything bakes (the tally of a
            // source inside a layout on Program), deduplicated, capped at
            // MAX_WANTED_SOURCES.
            let wanted = self.per_feed.values().any(|f| f.bake.is_some())
                || self.per_me_layout.values().any(|m| m.bake.is_some());
            let routed = self
                .per_feed
                .values()
                .filter_map(|f| f.bake.as_ref())
                .take(MAX_PARALLEL_BAKES);
            let me = self
                .per_me_layout
                .values()
                .filter_map(|m| m.bake.as_ref())
                .take(multiview_engine::switcher_layouts::MAX_ME_LAYOUT_SOURCES);
            let keys = self
                .me_bound
                .iter()
                .filter(|_| wanted)
                .map(|(key, _)| &**key)
                .take(multiview_engine::switcher_layouts::MAX_ME_LAYOUT_SOURCES);
            let sources = wanted_set(
                keys,
                routed
                    .chain(me)
                    .map(crate::aux_overlays::LayoutOverlayBake::bound_sources),
            );
            overlays.wanted_sources.store(Arc::new(sources));
            overlays.wanted.store(wanted, Ordering::Relaxed);
        }
    }
}

impl AuxState {
    /// Compose every stored layout registered as an M/E source into its
    /// store at the next tick's exact PTS (#307). Per-key state is forgotten
    /// for keys that left the set; a body swap rebuilds that key's canvas and
    /// overlay bake. A layout with overlays publishes after its bake, with the
    /// same next-tick stamp as a layout without overlays.
    fn compose_me_layouts(&mut self, inputs: &AuxInputs, tick: AuxTick, set: &[MeLayoutCompose]) {
        for (index, entry) in set.iter().enumerate() {
            let slot = self.layout_plan.mixer.get(index).copied().flatten();
            let layout_state = self
                .per_me_layout
                .entry(Arc::clone(&entry.key))
                .or_default();
            let stale = layout_state
                .canvas
                .as_ref()
                .is_none_or(|c| !Arc::ptr_eq(c.layout(), &entry.body));
            if stale {
                layout_state.canvas = crate::aux_layout::LayoutCanvas::new(
                    Arc::clone(&entry.body),
                    inputs.layout_canvas,
                );
                #[cfg(feature = "overlay")]
                {
                    let had = layout_state.bake.is_some();
                    layout_state.bake = rebuild_bake(
                        layout_state.bake.take(),
                        layout_state.canvas.as_mut(),
                        &entry.body,
                        inputs.overlays.as_ref(),
                    );
                    // Only a bake that came, went or was rebuilt changes
                    // `wanted` (a body for another canvas size re-checks
                    // every tick and must not recompute it every tick).
                    self.bakes_changed |= had || layout_state.bake.is_some();
                }
            }
            let Some(canvas) = layout_state.canvas.as_mut() else {
                continue; // another canvas size: never composed (the store ages)
            };
            let needs_frames = {
                #[cfg(feature = "overlay")]
                {
                    layout_state
                        .bake
                        .as_ref()
                        .is_some_and(crate::aux_overlays::LayoutOverlayBake::wants_frames)
                }
                #[cfg(not(feature = "overlay"))]
                {
                    false
                }
            };
            let cached = slot
                .and_then(|i| self.layout_plan.renders.get_mut(i))
                .and_then(|target| target.reuse(&self.samples, needs_frames));
            let picture = if let Some(render) = cached {
                canvas.use_shared_render(&render.states, &render.frames);
                canvas.note_shared_render();
                Arc::clone(&render.picture)
            } else {
                let Some(picture) = canvas.compose_with_fits(
                    |id| self.samples.observe(id, inputs, tick),
                    |tile, w, h| cell_fit(&self.fitted, tile, w, h),
                ) else {
                    continue; // every buffer in use downstream: the store holds
                };
                if let Some(target) = slot.and_then(|i| self.layout_plan.renders.get_mut(i)) {
                    target.publish(canvas, &picture);
                }
                picture
            };
            #[cfg(feature = "overlay")]
            if layout_state.bake.is_some() {
                if let (Some(canvas), Some(bake)) =
                    (layout_state.canvas.take(), layout_state.bake.take())
                {
                    self.pending.push(PendingBake {
                        key: Arc::clone(&entry.key),
                        target: BakeTarget::MeStore {
                            store: Arc::clone(&entry.store),
                        },
                        picture,
                        canvas,
                        bake,
                        out: None,
                    });
                }
                continue;
            }
            layout_state.rendered = Some(Arc::clone(&picture));
            #[cfg(test)]
            if let Some(gate) = &inputs.me_publish_gate {
                assert!(gate.wait_before(), "test released pre-publish gate");
            }
            prune_layout_history(&entry.store, tick, &inputs.output_clock);
            entry
                .store
                .publish_arc(picture, next_layout_pts(tick, &inputs.output_clock));
            #[cfg(test)]
            if let Some(gate) = &inputs.me_publish_gate {
                assert!(gate.wait_after(), "test released post-publish gate");
            }
            // Do not advance the prune watermark: Program still needs the
            // prior picture at this tick, even when aux finishes early.
        }
    }

    /// Compose one routed layout for `tick` into its slot (hold on `None`).
    fn compose_layout(
        &mut self,
        inputs: &AuxInputs,
        feed: &AuxFeed,
        layout: &LayoutRef,
        tick: AuxTick,
        slot: Option<usize>,
        window: PresentationWindow,
    ) {
        let entry = self.per_feed.entry(Arc::clone(&feed.key)).or_default();
        let stale = entry
            .layout
            .as_ref()
            .is_none_or(|c| !Arc::ptr_eq(c.layout(), &layout.body))
            || entry.feedback_plan != layout.feedback;
        if stale {
            entry.feedback_plan.clone_from(&layout.feedback);
            entry.layout = crate::aux_layout::LayoutCanvas::new(
                Arc::clone(&layout.body),
                inputs.layout_canvas,
            );
            entry.generation = entry.generation.wrapping_add(1);
            #[cfg(feature = "overlay")]
            {
                entry.bake = rebuild_bake(
                    entry.bake.take(),
                    entry.layout.as_mut(),
                    &layout.body,
                    inputs.overlays.as_ref(),
                );
                self.bakes_changed = true;
            }
        }
        let Some(canvas) = entry.layout.as_mut() else {
            return; // a layout for another canvas size: never composed (hold)
        };
        let cached = slot
            .and_then(|i| self.layout_plan.renders.get_mut(i))
            .and_then(|target| {
                #[cfg(feature = "overlay")]
                let needs_frames = entry
                    .bake
                    .as_ref()
                    .is_some_and(crate::aux_overlays::LayoutOverlayBake::wants_frames);
                #[cfg(not(feature = "overlay"))]
                let needs_frames = false;
                target.reuse(&self.samples, needs_frames)
            });
        let picture = if let Some(render) = cached {
            canvas.use_shared_render(&render.states, &render.frames);
            canvas.note_shared_render();
            feed.slot.reused.fetch_add(1, Ordering::Relaxed);
            Arc::clone(&render.picture)
        } else {
            let before = canvas.counters();
            let mut draw = |history: &[Option<Arc<Nv12Image>>]| {
                canvas.compose_with_history(
                    |id| self.samples.observe(id, inputs, tick),
                    |tile, w, h| cell_fit(&self.fitted, tile, w, h),
                    |index| layout.delayed_picture(index, tick.index, history),
                )
            };
            let picture = match &mut entry.feedback {
                Some(feedback) => {
                    let result = feedback.render(window, draw);
                    feed.slot.history.publish(feedback, entry.generation);
                    result
                }
                None if layout.feedback.is_none() => draw(&[]),
                None => return, // never retry a failed allocation every tick or bypass the delay
            };
            let Some(picture) = picture else {
                return;
            };
            feed.slot.record_layout(before, canvas.counters());
            if let Some(target) = slot.and_then(|i| self.layout_plan.renders.get_mut(i)) {
                target.publish(canvas, &picture);
            }
            picture
        };
        // A layout with overlays is published after its bake (this tick,
        // see `bake_layouts`); one without is published now.
        #[cfg(feature = "overlay")]
        if entry.bake.is_some() {
            if let (Some(canvas), Some(bake)) = (entry.layout.take(), entry.bake.take()) {
                self.pending.push(PendingBake {
                    key: Arc::clone(&feed.key),
                    target: BakeTarget::Bus {
                        slot: Arc::clone(&feed.slot),
                        generation: entry.generation,
                    },
                    picture,
                    canvas,
                    bake,
                    out: None,
                });
            }
            return;
        }
        feed.slot.latest.store(Some(Arc::new(AuxFrame {
            tick: tick.index,
            generation: entry.generation,
            frame: picture,
        })));
        feed.slot.composed.fetch_add(1, Ordering::Relaxed);
    }
}

/// The overlay bake for a (re)built layout `canvas` of `body`: `None`
/// without overlay inputs or a canvas, or when every layer is off; an edited
/// body of the same layout keeps its fonts and meter ballistics (`previous`
/// is rebuilt in place). Also tells `canvas` whether to keep per-cell frames.
/// Shared by routed layouts and M/E layout sources.
#[cfg(feature = "overlay")]
fn rebuild_bake(
    previous: Option<crate::aux_overlays::LayoutOverlayBake>,
    canvas: Option<&mut crate::aux_layout::LayoutCanvas>,
    body: &Arc<crate::aux_layout::RoutedLayout>,
    overlays: Option<&crate::aux_overlays::AuxOverlayInputs>,
) -> Option<crate::aux_overlays::LayoutOverlayBake> {
    let canvas = canvas?;
    let overlays = overlays?;
    let bake = match previous {
        Some(mut bake) => bake.rebuild(body, &overlays.labels).then_some(bake),
        None => crate::aux_overlays::LayoutOverlayBake::new(body, overlays),
    };
    canvas.keep_frames(
        bake.as_ref()
            .is_some_and(crate::aux_overlays::LayoutOverlayBake::wants_frames),
    );
    bake
}

impl FeedState {
    #[cfg(test)]
    fn compose(&mut self, tile: &Arc<Nv12Image>, canvas: AuxCanvas) -> Option<Arc<Nv12Image>> {
        self.compose_at(tile, canvas, None)
    }

    #[cfg(test)]
    /// Compose `tile` at `format` (`None` = the canvas, as before #342).
    fn compose_at(
        &mut self,
        tile: &Arc<Nv12Image>,
        canvas: AuxCanvas,
        format: Option<AuxFormat>,
    ) -> Option<Arc<Nv12Image>> {
        if passes_through(tile, canvas, format) {
            return Some(Arc::clone(tile));
        }
        self.fit(tile, canvas, BoxFit::resolve(tile, canvas, format)?)
    }

    fn fit(&mut self, tile: &Nv12Image, canvas: AuxCanvas, fit: BoxFit) -> Option<Arc<Nv12Image>> {
        if tile.color() != canvas.color {
            if !self.warned_color {
                tracing::warn!(
                    "routing-aux: a routed source's colour tag differs from the output canvas; \
                     it is held instead of being shown mislabelled"
                );
                self.warned_color = true;
            }
            return None;
        }
        self.ring.fit(tile, canvas, fit)
    }
}

/// Physical box-filter operation, not the logical name of a requested fit.
/// The canvas colour is fixed for the worker lifetime and must match input.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct BoxFit {
    width: u32,
    height: u32,
    crop: Rect,
    dst: Rect,
}

impl BoxFit {
    fn resolve(tile: &Nv12Image, canvas: AuxCanvas, format: Option<AuxFormat>) -> Option<Self> {
        let (sw, sh) = (tile.width(), tile.height());
        if sw < 2 || sh < 2 {
            return None;
        }
        if let Some(f) = format {
            let (crop, dst) = fit_rects(sw, sh, f.width, f.height, f.fit.mode, f.fit.anchor)?;
            return Some(Self {
                width: f.width,
                height: f.height,
                crop,
                dst,
            });
        }
        let (width, height) = (canvas.width, canvas.height);
        let (x, y, w, h) = contain_rect(sw, sh, width, height)?;
        Some(Self {
            width,
            height,
            crop: Rect::full(sw, sh),
            dst: Rect::new(x, y, w, h),
        })
    }
}

/// The identity rule of §2.4: canvas-sized, opaque, tagged like the canvas.
/// (`Nv12Image` is always NV12 and carries no interlace flag: ingest
/// deinterlaces or delivers progressive frames, so every tile is progressive.)
#[must_use]
pub fn is_identity(tile: &Nv12Image, canvas: AuxCanvas) -> bool {
    tile.width() == canvas.width
        && tile.height() == canvas.height
        && tile.alpha_plane().is_none()
        && tile.color() == canvas.color
}

/// Whether the aux thread passes `tile` to a feed at `format` as the SAME
/// `Arc` (no copy, no convert): §12.4 P2. `None` = the canvas, the §2.4
/// identity rule; `Some(format)`: the tile is exactly the format's size,
/// opaque and tagged like the canvas — any fit of an equal-size picture is
/// the identity. The one predicate the aux compose and the plan share
/// (#342 review M1/M2), so they cannot drift.
#[must_use]
pub fn passes_through(tile: &Nv12Image, canvas: AuxCanvas, format: Option<AuxFormat>) -> bool {
    match format {
        None => is_identity(tile, canvas),
        Some(f) => {
            tile.width() == f.width
                && tile.height() == f.height
                && tile.alpha_plane().is_none()
                && tile.color() == canvas.color
        }
    }
}

/// The centred, aspect-preserving rectangle for `(sw, sh)` inside the canvas,
/// with even origin and size (4:2:0 chroma).
#[must_use]
pub fn contain_rect(sw: u32, sh: u32, cw: u32, ch: u32) -> Option<(u32, u32, u32, u32)> {
    if sw == 0 || sh == 0 || cw < 2 || ch < 2 {
        return None;
    }
    let (src_w, src_h) = (u64::from(sw), u64::from(sh));
    let (dst_w, dst_h) = (u64::from(cw), u64::from(ch));
    let (w, h) = if src_w * dst_h >= src_h * dst_w {
        (dst_w, src_h * dst_w / src_w)
    } else {
        (src_w * dst_h / src_h, dst_h)
    };
    let even = |v: u64| u32::try_from(v & !1).ok();
    let (w, h) = (even(w)?.max(2), even(h)?.max(2));
    let x = ((cw - w) / 2) & !1;
    let y = ((ch - h) / 2) & !1;
    Some((x, y, w, h))
}

#[derive(Default)]
struct BlitRing {
    buffers: Vec<Arc<Nv12Image>>,
}

impl BlitRing {
    /// A free buffer of `w × h` (allocating up to [`AUX_RING_BUFFERS`]);
    /// `None` when every buffer is still held downstream.
    fn free(&mut self, w: u32, h: u32, color: ColorInfo) -> Option<usize> {
        match self
            .buffers
            .iter_mut()
            .position(|b| Arc::get_mut(b).is_some())
        {
            Some(index) => Some(index),
            None if self.buffers.len() < AUX_RING_BUFFERS => {
                let image = Nv12Image::solid(w, h, 16, 128, 128, color).ok()?;
                self.buffers.push(Arc::new(image));
                Some(self.buffers.len() - 1)
            }
            None => None,
        }
    }

    fn fit(&mut self, tile: &Nv12Image, canvas: AuxCanvas, fit: BoxFit) -> Option<Arc<Nv12Image>> {
        let index = self.free(fit.width, fit.height, canvas.color)?;
        let buffer = self.buffers.get_mut(index)?;
        let (y_plane, uv_plane) = Arc::get_mut(buffer)?.planes_mut();
        if fit.dst != Rect::full(fit.width, fit.height) {
            y_plane.fill(16);
            uv_plane.fill(128);
        }
        blit_region(tile, fit.crop, fit.width, y_plane, uv_plane, fit.dst);
        Some(Arc::clone(buffer))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
    use super::*;
    use multiview_compositor::pipeline::CanvasColor;
    use multiview_engine::aux_tick_channel;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    fn canvas() -> AuxCanvas {
        AuxCanvas {
            width: 1920,
            height: 1080,
            color: CanvasColor::default().output_tag(),
        }
    }

    fn gradient(w: u32, h: u32, color: ColorInfo) -> Nv12Image {
        let (wu, hu) = (usize::try_from(w).unwrap(), usize::try_from(h).unwrap());
        let y = (0..wu * hu)
            .map(|i| u8::try_from(16 + (i * 7) % 219).unwrap())
            .collect();
        let uv = (0..wu * hu / 2)
            .map(|i| u8::try_from(16 + (i * 3) % 224).unwrap())
            .collect();
        Nv12Image::new(w, h, y, uv, color).unwrap()
    }

    #[test]
    fn picture_bus_names_match_the_config_feed_names() {
        // Clean is now a routable picture bus (behaviour intentionally
        // changed by #305): it joins the accepted feeds below instead of
        // being refused. Only an actual layout feed is still unroutable.
        for feed in [
            VideoFeed::PROGRAM,
            VideoFeed::Bus(OutputBus::Preview),
            VideoFeed::Bus(OutputBus::Clean),
            VideoFeed::Source("cam-1".to_owned()),
        ] {
            let bus = PictureBus::try_from(&feed).unwrap();
            assert_eq!(bus.as_str(), feed.picture_bus());
        }
        assert!(PictureBus::try_from(&VideoFeed::Layout("l".to_owned())).is_err());
    }

    #[test]
    fn identity_returns_the_same_arc() {
        let tile = Arc::new(gradient(1920, 1080, canvas().color));
        let mut state = FeedState::default();
        let out = state.compose(&tile, canvas()).unwrap();
        assert!(Arc::ptr_eq(&out, &tile));
    }

    #[test]
    #[allow(clippy::many_single_char_names)]
    fn letterbox_keeps_aspect_and_matches_blit_cell_byte_for_byte() {
        let c = canvas();
        // 640x360 is 16:9 like the canvas: full-canvas rect, scaled.
        assert_eq!(contain_rect(640, 360, 1920, 1080), Some((0, 0, 1920, 1080)));
        // 4:3 pillarbox and 21:9-ish letterbox keep aspect, centred.
        assert_eq!(
            contain_rect(640, 480, 1920, 1080),
            Some((240, 0, 1440, 1080))
        );
        assert_eq!(
            contain_rect(1920, 800, 1920, 1080),
            Some((0, 140, 1920, 800))
        );

        for (sw, sh) in [(640, 360), (640, 480)] {
            let tile = Arc::new(gradient(sw, sh, c.color));
            let mut state = FeedState::default();
            let out = state.compose(&tile, c).unwrap();
            assert!(!Arc::ptr_eq(&out, &tile));
            assert_eq!((out.width(), out.height()), (1920, 1080));
            assert_eq!(out.color(), c.color);
            let (x, y, w, h) = contain_rect(sw, sh, 1920, 1080).unwrap();
            let mut ey = vec![16u8; 1920 * 1080];
            let mut euv = vec![128u8; 1920 * 1080 / 2];
            let cell = WallCell {
                source: String::new(),
                x,
                y,
                w,
                h,
                live: true,
            };
            blit_cell(&tile, 1920, &mut ey, &mut euv, &cell);
            assert!(out.y_plane() == ey.as_slice(), "luma parity {sw}x{sh}");
            assert!(out.uv_plane() == euv.as_slice(), "chroma parity {sw}x{sh}");
        }
    }

    /// H (lens 1 #5): odd source sizes. An NV12 tile itself can never be odd
    /// (`Nv12Image::new` rejects it), but `contain_rect` takes any size: the
    /// rect for 641x481 -> 1920x1080 and for a sweep of odd sizes is
    /// even-aligned and inside the canvas (no out-of-bounds blit), and the
    /// largest even tile below it composes to a canvas-size image.
    #[test]
    fn odd_sizes_give_an_even_in_bounds_rect() {
        let (x, y, w, h) = contain_rect(641, 481, 1920, 1080).unwrap();
        assert_eq!((x % 2, y % 2, w % 2, h % 2), (0, 0, 0, 0));
        assert!(x + w <= 1920 && y + h <= 1080);
        assert_eq!(h, 1080, "4:3-ish pillarbox fills the height");
        for sw in (1..2000).step_by(37) {
            for sh in (1..1200).step_by(41) {
                for (cw, ch) in [(1920, 1080), (1280, 720), (2, 2), (642, 482)] {
                    let (x, y, w, h) = contain_rect(sw, sh, cw, ch).unwrap();
                    assert_eq!((x | y | w | h) & 1, 0, "{sw}x{sh} in {cw}x{ch}");
                    assert!(x + w <= cw && y + h <= ch, "{sw}x{sh} in {cw}x{ch}");
                }
            }
        }
        assert!(Nv12Image::new(
            641,
            481,
            vec![16; 641 * 481],
            vec![128; 641 * 481 / 2],
            canvas().color
        )
        .is_err());
        let tile = Arc::new(gradient(640, 480, canvas().color));
        let out = FeedState::default().compose(&tile, canvas()).unwrap();
        assert_eq!((out.width(), out.height()), (1920, 1080));
    }

    #[test]
    fn the_ring_reuses_free_buffers_and_holds_when_all_are_in_use() {
        let c = canvas();
        let tile = Arc::new(gradient(640, 360, c.color));
        let mut state = FeedState::default();
        let mut held = Vec::new();
        for _ in 0..AUX_RING_BUFFERS {
            held.push(state.compose(&tile, c).unwrap());
        }
        assert!(state.compose(&tile, c).is_none(), "no free buffer: hold");
        let first = Arc::as_ptr(&held[0]);
        held.remove(0);
        let reused = state.compose(&tile, c).unwrap();
        assert_eq!(
            Arc::as_ptr(&reused),
            first,
            "freed buffer reused, no allocation"
        );
    }

    #[test]
    fn a_mislabelled_tile_is_held_not_drawn() {
        let c = canvas();
        let other = ColorInfo::default().resolve_defaults(640, 480);
        assert_ne!(other, c.color);
        let tile = Arc::new(gradient(640, 480, other));
        assert!(FeedState::default().compose(&tile, c).is_none());
    }

    fn spawn_with(
        stores: StoreLookup,
        feeds: Vec<AuxFeed>,
    ) -> (multiview_engine::AuxTickSender, RoutingAuxHandle) {
        let (tx, rx) = aux_tick_channel();
        tx.active_flag().store(true, Ordering::Release);
        let cadence = Rational::new(30_000, 1001);
        let handle = spawn_routing_aux(AuxInputs {
            rx,
            dropped: Arc::default(),
            feeds: Arc::new(SwapCell::from_pointee(feeds)),
            stores,
            preview_selection: None,
            canvas: canvas(),
            layout_canvas: crate::aux_layout::LayoutCanvasSpec {
                width: 1920,
                height: 1080,
                color: CanvasColor::default(),
                background: [16, 128, 128],
            },
            program_lateness: None,
            cadence,
            output_clock: OutputClock::new(cadence).unwrap(),
            tick_ns: 0,
            me_layouts: None,
            #[cfg(feature = "overlay")]
            overlays: None,
            #[cfg(test)]
            me_publish_gate: None,
        })
        .unwrap();
        (tx, handle)
    }

    /// A stored layout registered as an M/E source (#307) is composed into
    /// its `layout:<id>` store at the next exact output PTS; Program still
    /// reads the previous picture at the compose tick.
    #[test]
    fn me_layouts_publish_at_next_exact_pts_and_program_keeps_prior_picture() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let lookup_store = Arc::clone(&cam);
        let stores: StoreLookup =
            Arc::new(move |id: &str| (id == "cam").then(|| Arc::clone(&lookup_store)));
        let body = |revision: u64| {
            Arc::new(crate::aux_layout::RoutedLayout {
                cell_indices: std::collections::HashMap::new(),
                feedback: None,
                sampling: multiview_config::layout_doc::RoutedSampling::Reference,
                id: "wall".to_owned(),
                layout: multiview_core::layout::Layout {
                    name: "wall".into(),
                    canvas: multiview_core::layout::Canvas {
                        width: 1920,
                        height: 1080,
                        fps_num: 30,
                        fps_den: 1,
                    },
                    cells: vec![multiview_core::layout::Cell {
                        x: 0.,
                        y: 0.,
                        w: 0.5,
                        h: 0.5,
                        source: Some("cam".into()),
                        ..multiview_core::layout::Cell::default()
                    }],
                },
                slates: vec![multiview_config::FailoverSlate::Black],
                audio: multiview_config::LayoutAudio::default(),
                overlays: multiview_config::LayoutOverlays::none(),
                revision,
            })
        };
        let store = Arc::new(TileStore::<Nv12Image>::with_defaults("layout:wall"));
        let set: MeLayoutComposeSet = Arc::new(SwapCell::from_pointee(vec![MeLayoutCompose {
            key: Arc::from("layout:wall"),
            body: body(1),
            store: Arc::clone(&store),
        }]));
        let (tx, rx) = aux_tick_channel();
        // Only the M/E flag: no routed feed is active.
        tx.me_layout_flag().store(true, Ordering::Release);
        let cadence = Rational::new(30_000, 1001);
        let mut handle = spawn_routing_aux(AuxInputs {
            rx,
            dropped: Arc::default(),
            feeds: Arc::new(SwapCell::from_pointee(Vec::new())),
            stores,
            preview_selection: None,
            canvas: canvas(),
            layout_canvas: crate::aux_layout::LayoutCanvasSpec {
                width: 1920,
                height: 1080,
                color: CanvasColor::default(),
                background: [16, 128, 128],
            },
            program_lateness: None,
            cadence,
            output_clock: OutputClock::new(cadence).unwrap(),
            tick_ns: 0,
            me_layouts: Some(Arc::clone(&set)),
            #[cfg(feature = "overlay")]
            overlays: None,
            #[cfg(test)]
            me_publish_gate: None,
        })
        .unwrap();
        let clock = OutputClock::new(cadence).unwrap();
        let layout_tick = |i| AuxTick {
            index: i,
            pts: clock.pts_at(i),
        };
        let black = gradient(1920, 1080, canvas().color);
        let white = Nv12Image::solid(1920, 1080, 235, 128, 128, canvas().color).unwrap();
        cam.publish(black.clone(), clock.pts_at(0));
        let initial = gradient(1920, 1080, canvas().color);
        store.publish(initial.clone(), clock.pts_at(0));
        tx.offer(layout_tick(0));
        assert!(wait_for(|| store.sequence() == 2));
        assert_eq!(
            store.read_at(clock.pts_at(0)).frame().unwrap().y_plane()[0],
            initial.y_plane()[0]
        );
        assert_eq!(
            store.read_at(clock.pts_at(1)).frame().unwrap().y_plane()[0],
            black.y_plane()[0]
        );
        let frame = store
            .read_at(clock.pts_at(1))
            .frame()
            .expect("new layout at next tick PTS")
            .clone();
        assert_eq!((frame.width(), frame.height()), (1920, 1080));
        assert!(store.state_at(clock.pts_at(0)).is_live());
        // A late source picture remains unavailable at T and appears at T+1.
        cam.publish(white, clock.pts_at(1));
        tx.offer(layout_tick(1));
        assert!(wait_for(|| store.sequence() == 3));
        assert_eq!(
            store.read_at(clock.pts_at(1)).frame().unwrap().y_plane()[0],
            black.y_plane()[0]
        );
        assert_eq!(
            store.read_at(clock.pts_at(2)).frame().unwrap().y_plane()[0],
            235
        );
        // A body swap keeps composing into the same store.
        set.store(Arc::new(vec![MeLayoutCompose {
            key: Arc::from("layout:wall"),
            body: body(2),
            store: Arc::clone(&store),
        }]));
        tx.offer(layout_tick(2));
        assert!(wait_for(|| store.sequence() == 4
            && store.read_at(clock.pts_at(3)).frame().is_some()
            && store.state_at(clock.pts_at(2)).is_live()));
        // Unregistered: the store is no longer fed (it ages on Program).
        set.store(Arc::new(Vec::new()));
        tx.offer(layout_tick(3));
        tx.offer(layout_tick(4));
        drop(tx);
        join_ended(&mut handle);
        assert!(handle.failed.load(Ordering::Acquire));
        assert_eq!(store.sequence(), 4, "a removed key is not fed");
    }

    #[test]
    fn layout_store_next_pts_is_exact_at_integer_and_fractional_rates() {
        for cadence in [Rational::new(25, 1), Rational::new(30_000, 1001)] {
            let clock = OutputClock::new(cadence).unwrap();
            for index in [0, 1, 2, 3, 17, 299, 300] {
                let tick = AuxTick {
                    index,
                    pts: clock.pts_at(index),
                };
                assert_eq!(
                    next_layout_pts(tick, &clock),
                    clock.pts_at(index + 1),
                    "cadence {}/{} tick {index}",
                    cadence.num,
                    cadence.den
                );
            }
        }
    }

    #[test]
    fn me_program_boundary_is_deterministic_for_fast_and_late_aux() {
        for cadence in [Rational::new(25, 1), Rational::new(30_000, 1001)] {
            for aux_first in [false, true] {
                let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
                let lookup_store = Arc::clone(&cam);
                let stores: StoreLookup =
                    Arc::new(move |id: &str| (id == "cam").then(|| Arc::clone(&lookup_store)));
                let store = Arc::new(TileStore::<Nv12Image>::with_defaults("layout:wall"));
                let set: MeLayoutComposeSet =
                    Arc::new(SwapCell::from_pointee(vec![MeLayoutCompose {
                        key: Arc::from("layout:wall"),
                        body: wall_body(1, vec![cell(0., 0., 1., 1., "cam")]),
                        store: Arc::clone(&store),
                    }]));
                let (tx, rx) = aux_tick_channel();
                tx.me_layout_flag().store(true, Ordering::Release);
                let gate = MePublishGate::new();
                let (compose_seen_tx, compose_seen_rx) = std::sync::mpsc::channel();
                let stores_for_worker = Arc::clone(&stores);
                let inputs = AuxInputs {
                    rx,
                    dropped: Arc::default(),
                    feeds: Arc::new(SwapCell::from_pointee(Vec::new())),
                    stores: Arc::new(move |id| {
                        let store = stores_for_worker(id)?;
                        if id == "cam" {
                            let _ = compose_seen_tx.send(());
                        }
                        Some(store)
                    }),
                    preview_selection: None,
                    canvas: canvas(),
                    layout_canvas: crate::aux_layout::LayoutCanvasSpec {
                        width: 1920,
                        height: 1080,
                        color: CanvasColor::default(),
                        background: [16, 128, 128],
                    },
                    program_lateness: None,
                    cadence,
                    output_clock: OutputClock::new(cadence).unwrap(),
                    tick_ns: 0,
                    me_layouts: Some(Arc::clone(&set)),
                    #[cfg(feature = "overlay")]
                    overlays: None,
                    me_publish_gate: Some(Arc::clone(&gate)),
                };
                let mut handle = spawn_routing_aux(inputs).unwrap();
                let clock = OutputClock::new(cadence).unwrap();
                let previous = gradient(1920, 1080, canvas().color);
                let next = Nv12Image::solid(1920, 1080, 235, 128, 128, canvas().color).unwrap();
                store.publish(previous.clone(), clock.pts_at(0));
                cam.publish(next.clone(), clock.pts_at(0));
                tx.offer(AuxTick {
                    index: 0,
                    pts: clock.pts_at(0),
                });
                assert!(compose_seen_rx.recv_timeout(Duration::from_secs(3)).is_ok());

                assert!(gate.wait_publish_start(), "aux reached publish boundary");
                if aux_first {
                    gate.release_publish();
                    assert!(
                        gate.wait_publish_done(),
                        "fast aux published before Program"
                    );
                    let program_t = store.read_at(clock.pts_at(0));
                    assert_eq!(
                        program_t.frame().unwrap().y_plane()[0],
                        previous.y_plane()[0]
                    );
                    gate.release_done();
                    let program_t1 = store.read_at(clock.pts_at(1));
                    assert_eq!(program_t1.frame().unwrap().y_plane()[0], 235);
                } else {
                    let program_t = store.read_at(clock.pts_at(0));
                    assert_eq!(
                        program_t.frame().unwrap().y_plane()[0],
                        previous.y_plane()[0]
                    );
                    gate.release_publish();
                    assert!(gate.wait_publish_done(), "late aux published after Program");
                    let program_t1 = store.read_at(clock.pts_at(1));
                    assert_eq!(program_t1.frame().unwrap().y_plane()[0], 235);
                    gate.release_done();
                }
                assert_eq!(store.sequence(), 2);
                drop(tx);
                join_ended(&mut handle);
                assert!(handle.failed.load(Ordering::Acquire));
            }
        }
    }

    fn wall_body(
        revision: u64,
        cells: Vec<multiview_core::layout::Cell>,
    ) -> Arc<crate::aux_layout::RoutedLayout> {
        Arc::new(crate::aux_layout::RoutedLayout {
            cell_indices: std::collections::HashMap::new(),
            feedback: None,
            sampling: multiview_config::layout_doc::RoutedSampling::Reference,
            id: "wall".to_owned(),
            layout: multiview_core::layout::Layout {
                name: "wall".into(),
                canvas: multiview_core::layout::Canvas {
                    width: 1920,
                    height: 1080,
                    fps_num: 30,
                    fps_den: 1,
                },
                cells,
            },
            slates: vec![multiview_config::FailoverSlate::Black],
            audio: multiview_config::LayoutAudio::default(),
            overlays: multiview_config::LayoutOverlays::none(),
            revision,
        })
    }

    fn cell(x: f32, y: f32, w: f32, h: f32, source: &str) -> multiview_core::layout::Cell {
        multiview_core::layout::Cell {
            x,
            y,
            w,
            h,
            source: Some(source.into()),
            ..multiview_core::layout::Cell::default()
        }
    }

    fn me_inputs(
        rx: std::sync::mpsc::Receiver<multiview_engine::routing_aux::AuxTick>,
        feeds: Vec<AuxFeed>,
        stores: StoreLookup,
        preview: Option<Arc<SwapCell<Option<Arc<str>>>>>,
        set: &MeLayoutComposeSet,
    ) -> AuxInputs {
        let cadence = Rational::new(30_000, 1001);
        AuxInputs {
            rx,
            dropped: Arc::default(),
            feeds: Arc::new(SwapCell::from_pointee(feeds)),
            stores: with_me_layouts(stores, Some(Arc::clone(set))),
            preview_selection: preview,
            canvas: canvas(),
            layout_canvas: crate::aux_layout::LayoutCanvasSpec {
                width: 1920,
                height: 1080,
                color: CanvasColor::default(),
                background: [16, 128, 128],
            },
            program_lateness: None,
            cadence,
            output_clock: OutputClock::new(cadence).unwrap(),
            tick_ns: 0,
            me_layouts: Some(Arc::clone(set)),
            #[cfg(feature = "overlay")]
            overlays: None,
            #[cfg(test)]
            me_publish_gate: None,
        }
    }

    #[test]
    #[cfg(feature = "ffmpeg")]
    fn formatted_cell_reads_exact_authorized_ticks_without_polluting_an_equal_wall() {
        use crate::output_routing::{FormattedMeter, FormattedTap};
        use multiview_compositor::pipeline::history::PictureFormat;
        let meter = Arc::new(FormattedMeter::default());
        let format = PictureFormat {
            width: 8,
            height: 8,
            color: canvas().color,
            alpha: false,
        };
        let reader = FormattedTap::new(&meter)
            .subscribe_delay(format, 2, 384)
            .unwrap();
        let mut empty = cell(0., 0., 1., 1., "unused");
        empty.source = None;
        let mut body = (*wall_body(1, vec![empty])).clone();
        body.layout.canvas.width = 8;
        body.layout.canvas.height = 8;
        body.cell_indices.insert("return".into(), 0);
        let mut sibling = body.clone();
        sibling.id = "other".into();
        let sibling = AuxFeed::new(PictureBus::Layout(LayoutRef::new(Arc::new(sibling))));
        let base = LayoutRef::new(Arc::new(body));
        assert!(base
            .clone()
            .with_formatted_cell("unknown", reader.clone(), 3)
            .is_none());
        let (patched, lease) = base.with_formatted_cell("return", reader, 3).unwrap();
        let mut lease = Some(lease);
        let patched = AuxFeed::new(PictureBus::Layout(patched));
        let (_, rx) = aux_tick_channel();
        let mut inputs = me_inputs(
            rx,
            vec![patched.clone(), sibling.clone()],
            Arc::new(|_| None),
            None,
            &Arc::new(SwapCell::from_pointee(vec![])),
        );
        inputs.layout_canvas.width = 8;
        inputs.layout_canvas.height = 8;
        let mut state = AuxState::default();
        for t in 0..12_u64 {
            if t == 9 {
                drop(lease.take());
            }
            if t != 5 {
                meter.record(&crate::rendition_workers::BakedTick {
                    tick: t,
                    canvas: Arc::new(
                        Nv12Image::solid(8, 8, 80 + t.to_le_bytes()[0], 128, 128, canvas().color)
                            .unwrap(),
                    ),
                });
            }
            state.tick(&inputs, tick(t));
            let expected = if matches!(t, 5 | 6 | 8) {
                78 + t.to_le_bytes()[0]
            } else {
                16
            };
            assert_eq!(
                patched.slot.latest.load().unwrap().frame.y_plane()[0],
                expected,
                "tick {t}"
            );
            assert_eq!(sibling.slot.latest.load().unwrap().frame.y_plane()[0], 16);
        }
    }

    #[test]
    fn routed_clean_feedback_observes_exact_prior_ticks_and_resets_on_edit() {
        let mut echo = cell(0.5, 0., 0.5, 1., "unused");
        echo.source = None;
        echo.z = -1;
        let mut body = (*wall_body(1, vec![cell(0., 0., 0.5, 1., "cam"), echo])).clone();
        body.layout.canvas.width = 16;
        body.layout.canvas.height = 8;
        body.cell_indices.insert("echo".into(), 1);
        body.cell_indices.insert("live".into(), 0);
        body.slates.push(multiview_config::FailoverSlate::Black);
        let make = |revision| {
            let mut next = body.clone();
            next.revision = revision;
            LayoutRef::new(Arc::new(next))
        };
        assert!(make(1).with_clean_feedback([("live", 1)], 384).is_none());
        assert!(make(1).with_clean_feedback([("echo", 0)], 384).is_none());
        assert!(make(1).with_clean_feedback([("echo", 1)], 383).is_none());
        let feed = |revision| {
            AuxFeed::new(PictureBus::Layout(
                make(revision)
                    .with_clean_feedback([("echo", 1)], 384)
                    .unwrap(),
            ))
        };
        let mut live = feed(1);
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let read = Arc::clone(&cam);
        let stores: StoreLookup = Arc::new(move |id| {
            assert_eq!(id, "cam");
            Some(read.clone())
        });
        let (_, rx) = aux_tick_channel();
        let mut inputs = me_inputs(
            rx,
            vec![live.clone()],
            stores,
            None,
            &Arc::new(SwapCell::from_pointee(vec![])),
        );
        inputs.layout_canvas.width = 16;
        inputs.layout_canvas.height = 8;
        let mut state = AuxState::default();
        // Tick, copies, missing cell reads. Tick 3 is skipped; tick 6 reopens.
        for (index, copies, missing) in [
            (0_u64, 1, 1),
            (1, 2, 1),
            (2, 3, 1),
            (4, 4, 2),
            (5, 5, 2),
            (6, 1, 1),
            (7, 2, 1),
        ] {
            if index == 2 {
                inputs.feeds.store(Arc::new(vec![
                    live.clone(),
                    AuxFeed::new(PictureBus::Preview),
                ]));
            }
            if index == 6 {
                live = feed(2);
                inputs.feeds.store(Arc::new(vec![live.clone()]));
            }
            let y = 80 + index.to_le_bytes()[0];
            cam.publish(
                Nv12Image::solid(8, 8, y, 128, 128, canvas().color).unwrap(),
                tick(index).pts,
            );
            state.tick(&inputs, tick(index));
            let current = live.slot.latest.load().unwrap();
            assert_eq!(current.tick, index);
            assert_eq!(current.frame.y_plane()[0], y);
            let expected = if matches!(index, 0 | 4 | 6) {
                16
            } else {
                y - 1
            };
            assert_eq!(current.frame.y_plane()[8], expected, "tick {index}");
            let work = live.slot.work().unwrap().history.unwrap();
            assert_eq!(work.reserved_bytes, 384);
            assert_eq!(work.copied_bytes, 192 * copies);
            assert_eq!(work.missing_reads, missing);
            assert_eq!((work.reused, work.exhausted, work.incompatible), (0, 0, 0));
        }
        let mut newcomer = make(3);
        newcomer.id = "other".into();
        Arc::make_mut(&mut newcomer.body)
            .id
            .clone_from(&newcomer.id);
        let other = AuxFeed::new(PictureBus::Layout(
            newcomer.with_clean_feedback([("echo", 1)], 384).unwrap(),
        ));
        state.reconcile_history(&[other.clone(), live.clone()], &inputs, 384);
        assert!(state.per_feed[&other.key].feedback.is_none());
        assert!(state.per_feed[&live.key].feedback.is_some());
        // A remove/re-add coalesced between ticks can have identical body
        // and address but a different slot; never replay its predecessor.
        let replacement = AuxFeed::new(live.bus.clone());
        inputs.feeds.store(Arc::new(vec![replacement.clone()]));
        state.tick(&inputs, tick(8));
        assert_eq!(
            replacement.slot.latest.load().unwrap().frame.y_plane()[8],
            16
        );
    }

    #[test]
    fn one_source_observation_per_tick_including_misses_across_preview_layouts_and_routes() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reads = Arc::clone(&count);
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let frame = Arc::new(gradient(1920, 1080, canvas().color));
        cam.publish_arc(Arc::clone(&frame), tick(0).pts);
        let stores: StoreLookup = Arc::new(move |id| {
            assert_eq!(id, "cam");
            (reads.fetch_add(1, Ordering::Relaxed) == 1).then(|| Arc::clone(&cam))
        });
        let me = Arc::new(TileStore::<Nv12Image>::with_defaults("layout:other"));
        let mut other = (*wall_body(
            1,
            vec![cell(0., 0., 0.5, 1., "cam"), cell(0.5, 0., 0.5, 1., "cam")],
        ))
        .clone();
        other.id = "other".into();
        let set = Arc::new(SwapCell::from_pointee(vec![MeLayoutCompose {
            key: Arc::from("layout:other"),
            body: Arc::new(other),
            store: Arc::clone(&me),
        }]));
        let preview = Arc::new(SwapCell::new(Some(Arc::from("cam"))));
        let pvw = AuxFeed::new(PictureBus::Preview);
        let source = AuxFeed::new(PictureBus::Source("cam".into()));
        let wall = AuxFeed::new(PictureBus::Layout(LayoutRef::new(wall_body(
            1,
            vec![cell(0., 0., 1., 1., "cam")],
        ))));
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(
            rx,
            vec![source.clone(), pvw.clone(), wall.clone()],
            stores,
            Some(preview),
            &set,
        );
        let mut state = AuxState::default();
        state.tick(&inputs, tick(0));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert!(source.slot.latest.load().is_none() && pvw.slot.latest.load().is_none());
        state.tick(&inputs, tick(1));
        assert_eq!(count.load(Ordering::Relaxed), 2);
        for feed in [&source, &pvw, &wall] {
            let current = feed.slot.latest.load().unwrap();
            assert_eq!(current.tick, 1);
            assert!(Arc::ptr_eq(&frame, &current.frame));
        }
        let current = me.read_at(tick(2).pts);
        let y = current.frame().unwrap().y_plane();
        assert_eq!(y.get(..960), y.get(960..1920));
        assert!(y.iter().any(|&sample| sample != 16));
        state.tick(&inputs, tick(2));
        assert_eq!(count.load(Ordering::Relaxed), 3);
        assert_eq!(source.slot.latest.load().unwrap().tick, 1);
    }

    #[test]
    fn overlapping_cell_bindings_share_only_the_matching_source_fit() {
        let a = Arc::new(TileStore::<Nv12Image>::with_defaults("a"));
        let b = Arc::new(TileStore::<Nv12Image>::with_defaults("b"));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&reads);
        for (store, y) in [(&a, 64), (&b, 170)] {
            store.publish(
                Nv12Image::solid(640, 360, y, 128, 128, canvas().color).unwrap(),
                tick(0).pts,
            );
        }
        let stores: StoreLookup = Arc::new(move |id| {
            count.fetch_add(1, Ordering::Relaxed);
            match id {
                "a" => Some(a.clone()),
                "b" => Some(b.clone()),
                _ => None,
            }
        });
        let format = Some(AuxFormat::new(320, 180, OutputFit::default()));
        let revision = std::cell::Cell::new(0_u64);
        let cell = |id: &str| {
            revision.set(revision.get() + 1);
            AuxFeed::with_format(
                PictureBus::Cell(multiview_control::output_routing::CellBinding {
                    revision: revision.get(),
                    address: Arc::new(multiview_config::CellFeed {
                        layout: "show".into(),
                        cell: "left".into(),
                    }),
                    input: id.into(),
                }),
                format,
            )
        };
        let old = cell("a");
        let new = cell("b");
        let live = std::collections::HashSet::from([old.bus.clone()]);
        assert!(
            live.contains(&cell("a").bus),
            "a later read shares the same owner"
        );
        assert!(!live.contains(&new.bus));
        assert_eq!(old.bus.as_str(), new.bus.as_str());
        assert_ne!(old.key, new.key);
        let direct = AuxFeed::with_format(PictureBus::Source("a".into()), format);
        let set = Arc::new(SwapCell::from_pointee(Vec::new()));
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(
            rx,
            vec![new.clone(), direct.clone(), old.clone()],
            stores,
            None,
            &set,
        );
        let mut state = AuxState::default();
        state.tick(&inputs, tick(0));
        let one = old.slot.latest.load().unwrap();
        let two = new.slot.latest.load().unwrap();
        assert!(Arc::ptr_eq(
            &one.frame,
            &direct.slot.latest.load().unwrap().frame
        ));
        assert_eq!(one.frame.sample(8, 8).unwrap().0, 64);
        assert_eq!(two.frame.sample(8, 8).unwrap().0, 170);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        inputs.feeds.store(Arc::new(vec![new.clone()]));
        state.tick(&inputs, tick(1));
        assert_eq!(new.slot.latest.load().unwrap().tick, 1);
        assert_eq!(old.slot.latest.load().unwrap().tick, 0);
        assert_eq!(reads.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn aux_revision_swap_cannot_replay_a_completed_window_or_regress_a_live_slot() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&reads);
        cam.publish(gradient(1920, 1080, canvas().color), tick(0).pts);
        let stores: StoreLookup = Arc::new(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
            Some(Arc::clone(&cam))
        });
        let set = Arc::new(SwapCell::from_pointee(Vec::new()));
        let source = AuxFeed::new(PictureBus::Source("cam".into()));
        let small = AuxFeed::with_format(
            PictureBus::Source("cam".into()),
            Some(AuxFormat::new(320, 180, OutputFit::default())),
        );
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(rx, vec![source.clone()], stores, None, &set);
        let mut state = AuxState::default();
        state.tick(&inputs, tick(4));
        state.tick(&inputs, tick(4));
        inputs
            .feeds
            .store(Arc::new(vec![source.clone(), small.clone()]));
        state.tick(&inputs, tick(3));
        state.tick(&inputs, tick(4));
        assert_eq!(source.slot.work().unwrap().published, 1);
        assert!(small.slot.latest.load().is_none());
        state.tick(&inputs, tick(8));
        assert_eq!(source.slot.work().unwrap().published, 2);
        assert_eq!(small.slot.work().unwrap().tick, 8);
        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn layout_preview_never_marks_a_held_render_fresh() {
        let (inputs, feed, set) = layout_preview_fixture();
        let mut state = AuxState::default();
        let program_store = Arc::clone(&set.load()[0].store);
        let depth = u64::try_from(crate::aux_layout::LAYOUT_RING_BUFFERS).unwrap();
        let pinned: Vec<_> = (0..depth)
            .map(|i| {
                let _ = program_store.read_at(tick(i).pts);
                state.tick(&inputs, tick(i));
                let published = feed.slot.latest.load().unwrap();
                assert_eq!(published.tick, i);
                published
            })
            .collect();
        let _ = program_store.read_at(tick(depth).pts);
        state.tick(&inputs, tick(depth));
        assert_eq!(
            state.per_me_layout["layout:wall"]
                .canvas
                .as_ref()
                .unwrap()
                .counters()
                .held_no_buffer,
            1
        );
        assert!(Arc::ptr_eq(
            &feed.slot.latest.load().unwrap(),
            pinned.last().unwrap()
        ));
        assert_eq!(feed.slot.work().unwrap().published, depth);
        drop(pinned);
        let _ = program_store.read_at(tick(depth + 1).pts);
        state.tick(&inputs, tick(depth + 1));
        assert_eq!(feed.slot.latest.load().unwrap().tick, depth + 1);
    }

    #[test]
    fn unselected_me_layout_recycles_without_reader_and_reattaches_on_exact_ticks() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let stores_cam = Arc::clone(&cam);
        let stores: StoreLookup =
            Arc::new(move |id| (id == "cam").then(|| Arc::clone(&stores_cam)));
        let store = Arc::new(TileStore::<Nv12Image>::with_defaults("layout:wall"));
        let set: MeLayoutComposeSet = Arc::new(SwapCell::from_pointee(vec![MeLayoutCompose {
            key: Arc::from("layout:wall"),
            body: wall_body(1, vec![cell(0., 0., 1., 1., "cam")]),
            store: Arc::clone(&store),
        }]));
        let (tx, rx) = aux_tick_channel();
        tx.me_layout_flag().store(true, Ordering::Release);
        let inputs = AuxInputs {
            rx,
            dropped: Arc::default(),
            feeds: Arc::new(SwapCell::from_pointee(Vec::new())),
            stores,
            preview_selection: None,
            canvas: canvas(),
            layout_canvas: crate::aux_layout::LayoutCanvasSpec {
                width: 1920,
                height: 1080,
                color: CanvasColor::default(),
                background: [16, 128, 128],
            },
            program_lateness: None,
            cadence: Rational::new(25, 1),
            output_clock: OutputClock::new(Rational::new(25, 1)).unwrap(),
            tick_ns: 0,
            me_layouts: Some(Arc::clone(&set)),
            #[cfg(feature = "overlay")]
            overlays: None,
            me_publish_gate: None,
        };
        let mut state = AuxState::default();
        let clock = OutputClock::new(Rational::new(25, 1)).unwrap();
        for index in 0..12_u64 {
            cam.publish(
                Nv12Image::solid(1920, 1080, 40 + index as u8, 128, 128, canvas().color).unwrap(),
                clock.pts_at(index),
            );
            state.tick(
                &inputs,
                AuxTick {
                    index,
                    pts: clock.pts_at(index),
                },
            );
            assert_eq!(
                store.retained_frames(),
                (index + 1).min(2) as usize,
                "no-reader ring at tick {index}"
            );
        }

        // Reattach Program after the no-reader run: its T read stays on the
        // prior layout and T+1 observes the newly published layout picture.
        let program_t = store.read_at(clock.pts_at(12)).frame().unwrap().clone();
        cam.publish(
            Nv12Image::solid(1920, 1080, 235, 128, 128, canvas().color).unwrap(),
            clock.pts_at(12),
        );
        state.tick(
            &inputs,
            AuxTick {
                index: 12,
                pts: clock.pts_at(12),
            },
        );
        assert_eq!(
            store.read_at(clock.pts_at(12)).frame().unwrap().y_plane()[0],
            program_t.y_plane()[0]
        );
        assert_eq!(
            store.read_at(clock.pts_at(13)).frame().unwrap().y_plane()[0],
            235
        );
    }

    fn layout_preview_fixture() -> (AuxInputs, AuxFeed, MeLayoutComposeSet) {
        let stores: StoreLookup = Arc::new(|_| None);
        let set = Arc::new(SwapCell::from_pointee(vec![MeLayoutCompose {
            key: Arc::from("layout:wall"),
            body: wall_body(1, vec![cell(0., 0., 0.5, 0.5, "cam")]),
            store: Arc::new(TileStore::with_defaults("layout:wall")),
        }]));
        let preview = Arc::new(SwapCell::new(Some(Arc::from("layout:wall"))));
        let feed = AuxFeed::new(PictureBus::Preview);
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(rx, vec![feed.clone()], stores, Some(preview), &set);
        (inputs, feed, set)
    }

    #[test]
    fn layout_preview_fences_same_name_registration_but_not_registry_republication() {
        let (inputs, feed, set) = layout_preview_fixture();
        let mut state = AuxState::default();
        state.tick(&inputs, tick(0));
        let first = feed.slot.latest.load().unwrap();
        let mut items = set.load().as_ref().clone();
        set.store(Arc::new(items.clone()));
        state.tick(&inputs, tick(1));
        assert_eq!(
            feed.slot.latest.load().unwrap().generation,
            first.generation
        );
        let old = Arc::downgrade(&items[0].store);
        items[0].store = Arc::new(TileStore::with_defaults("layout:wall"));
        set.store(Arc::new(items));
        state.tick(&inputs, tick(2));
        let next = feed.slot.latest.load().unwrap();
        // SwapCell intentionally retains one prior publication.
        set.store(set.load());
        assert!(old.upgrade().is_none());
        assert_eq!(next.generation, first.generation + 1);
        assert_eq!(next.tick, 2);
    }

    #[test]
    fn routed_layout_preview_uses_this_ticks_pixels_even_on_first_publication() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let reader = Arc::clone(&cam);
        let stores: StoreLookup = Arc::new(move |id| (id == "cam").then(|| Arc::clone(&reader)));
        let wall = Arc::new(TileStore::<Nv12Image>::with_defaults("layout:wall"));
        let set = Arc::new(SwapCell::from_pointee(vec![MeLayoutCompose {
            key: Arc::from("layout:wall"),
            body: wall_body(1, vec![cell(0., 0., 1., 1., "cam")]),
            store: Arc::clone(&wall),
        }]));
        let preview = Arc::new(SwapCell::new(Some(Arc::from("layout:wall"))));
        let feed = AuxFeed::new(PictureBus::Preview);
        let direct = AuxFeed::new(PictureBus::Source("layout:wall".into()));
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(
            rx,
            vec![feed.clone(), direct.clone()],
            stores,
            Some(preview),
            &set,
        );
        let mut state = AuxState::default();
        for i in [0, 1, 4, 5] {
            let marker = 40 + u8::try_from(i).unwrap();
            let frame = Nv12Image::new(
                1920,
                1080,
                vec![marker; 1920 * 1080],
                vec![128; 1920 * 540],
                canvas().color,
            )
            .unwrap();
            cam.publish(frame, tick(i).pts);
            state.tick(&inputs, tick(i));
            let current = wall.read_at(
                OutputClock::new(Rational::new(30_000, 1001))
                    .unwrap()
                    .pts_at(i.saturating_add(1)),
            );
            for route in [&feed, &direct] {
                let published = route.slot.latest.load().expect("no one-tick warmup");
                assert_eq!(published.tick, i);
                assert_eq!(published.frame.y_plane()[0], marker);
                assert!(Arc::ptr_eq(current.frame().unwrap(), &published.frame));
            }
        }
    }

    #[test]
    fn box_layout_reuses_uhd_fit_regardless_of_order_and_matches_standalone() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        cam.publish(gradient(3840, 2160, canvas().color), tick(0).pts);
        let stores: StoreLookup = Arc::new(move |_| Some(Arc::clone(&cam)));
        let set = Arc::new(SwapCell::from_pointee(Vec::new()));
        let legacy = wall_body(1, vec![cell(0., 0., 1., 1., "cam")]);
        let mut body = legacy.as_ref().clone();
        body.sampling = multiview_config::layout_doc::RoutedSampling::Box;
        let layout = AuxFeed::new(PictureBus::Layout(LayoutRef::new(Arc::new(body.clone()))));
        let source = AuxFeed::new(PictureBus::Source("cam".into()));
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(rx, vec![layout.clone(), source.clone()], stores, None, &set);
        let mut state = AuxState::default();
        state.tick(&inputs, tick(0));
        let hd = source.slot.latest.load().unwrap();
        let wall = layout.slot.latest.load().unwrap();
        assert!(Arc::ptr_eq(&hd.frame, &wall.frame));
        assert!(!same_layout_render(&legacy, &body));
        let counts = |state: &AuxState| {
            state.per_feed[&layout.key]
                .layout
                .as_ref()
                .unwrap()
                .counters()
        };
        assert_eq!(source.slot.fitted.load(Ordering::Relaxed), 1);
        assert_eq!(counts(&state).shared_fits, 1);
        assert_eq!(counts(&state).box_blits, 0);
        let work = layout.slot.work().unwrap();
        assert_eq!((work.tick, work.width, work.height), (0, 1920, 1080));
        assert_eq!(
            (work.shared_cells, work.box_blits, work.forwarded),
            (1, 0, 1)
        );
        assert_eq!((work.published, work.fitted, work.reused), (1, 0, 0));
        assert_eq!(source.slot.work().unwrap().fitted, 1);
        inputs.feeds.store(Arc::new(vec![layout.clone()]));
        state.tick(&inputs, tick(1));
        let standalone = layout.slot.latest.load().unwrap();
        assert_eq!(standalone.tick, 1);
        assert_eq!(counts(&state).box_blits, 1);
        let work = layout.slot.work().unwrap();
        assert_eq!((work.tick, work.published), (1, 2));
        assert_eq!(
            (work.shared_cells, work.box_blits, work.forwarded),
            (1, 1, 1)
        );
        assert!(!Arc::ptr_eq(&hd.frame, &standalone.frame));
        assert!(
            hd.frame == standalone.frame,
            "demand must not change pixels"
        );
    }

    #[test]
    fn measure_paired_uhd_to_hd_layout_fit() {
        // Same publications and consumers, isolated aux states vs one graph.
        // The control pays for a second tick dispatch too. Do not infer codec
        // performance or enforce a wall-time threshold on shared CI hosts.
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let store = Arc::clone(&cam);
        let stores: StoreLookup = Arc::new(move |_| Some(Arc::clone(&store)));
        let set = Arc::new(SwapCell::from_pointee(Vec::new()));
        let inputs =
            |feeds| me_inputs(aux_tick_channel().1, feeds, Arc::clone(&stores), None, &set);
        let mut body = (*wall_body(1, vec![cell(0., 0., 1., 1., "cam")])).clone();
        body.sampling = multiview_config::layout_doc::RoutedSampling::Box;
        let layout = LayoutRef::new(Arc::new(body));
        let source = || AuxFeed::new(PictureBus::Source("cam".into()));
        let wall = || AuxFeed::new(PictureBus::Layout(layout.clone()));
        let (single, solo, pair_source, pair_wall) = (source(), wall(), source(), wall());
        let direct = inputs(vec![single.clone()]);
        let standalone = inputs(vec![solo.clone()]);
        let combined = inputs(vec![pair_wall.clone(), pair_source.clone()]);
        let mut isolated_source = AuxState::default();
        let mut isolated_wall = AuxState::default();
        let mut shared = AuxState::default();
        let mut times = [Vec::new(), Vec::new()];
        let samples = if std::env::var_os("CONSPECT_MEASURE_UHD").is_some() {
            60u64
        } else {
            4
        };
        let pattern = gradient(3840, 2160, canvas().color);
        for i in 0..=samples {
            let t = AuxTick {
                index: i,
                pts: MediaTime::from_nanos(i64::try_from(i).unwrap() * 1_001_000_000_000 / 30_000),
            };
            let marker = 20 + u8::try_from(i).unwrap();
            let mut y = pattern.y_plane().to_vec();
            for line in y.chunks_exact_mut(3840).take(16) {
                line[..16].fill(marker);
            }
            cam.publish(
                Nv12Image::new(3840, 2160, y, pattern.uv_plane().to_vec(), canvas().color).unwrap(),
                t.pts,
            );
            for mode in if i % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                if mode == 0 {
                    isolated_source.tick(&direct, t);
                    isolated_wall.tick(&standalone, t);
                } else {
                    shared.tick(&combined, t);
                }
                let elapsed = start.elapsed();
                if i > 0 {
                    times[mode].push(elapsed);
                }
            }
            let [out, clean, fit, forward] =
                [&single, &solo, &pair_source, &pair_wall].map(|f| f.slot.latest.load().unwrap());
            for frame in [&out, &clean, &fit, &forward] {
                assert_eq!(frame.tick, i);
                assert_eq!(frame.frame.y_plane()[0], marker);
                assert!(
                    out.frame == frame.frame,
                    "pixels or metadata differ at tick {i}"
                );
            }
            assert!(!Arc::ptr_eq(&out.frame, &clean.frame));
            assert!(Arc::ptr_eq(&fit.frame, &forward.frame));
        }
        let ticks = samples + 1;
        assert_eq!(single.slot.work().unwrap().fitted, ticks);
        assert_eq!(solo.slot.work().unwrap().box_blits, ticks);
        assert_eq!(pair_source.slot.work().unwrap().fitted, ticks);
        let work = pair_wall.slot.work().unwrap();
        assert_eq!(
            (work.shared_cells, work.forwarded, work.box_blits),
            (ticks, ticks, 0)
        );
        for (name, mut durations) in ["isolated", "shared"].into_iter().zip(times) {
            durations.sort_unstable();
            let n = durations.len();
            println!(
                "UHD→HD {name} ticks={n} median_us={} p95_us={} max_us={}",
                durations[n / 2].as_micros(),
                durations[(95 * n).div_ceil(100) - 1].as_micros(),
                durations[n - 1].as_micros()
            );
        }
    }

    #[test]
    fn equivalent_uhd_fits_share_one_hd_surface_without_pinning_decoder_slots() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let store = Arc::clone(&cam);
        let stores: StoreLookup = Arc::new(move |_| Some(Arc::clone(&store)));
        let set = Arc::new(SwapCell::from_pointee(Vec::new()));
        let implicit = AuxFeed::with_format(PictureBus::Source("cam".into()), None);
        let explicit = AuxFeed::with_format(
            PictureBus::Source("cam".into()),
            Some(AuxFormat::new(1920, 1080, OutputFit::default())),
        );
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(
            rx,
            vec![implicit.clone(), explicit.clone()],
            stores,
            None,
            &set,
        );
        let mut state = AuxState::default();
        cam.publish(
            Nv12Image::solid(3840, 2160, 75, 90, 120, canvas().color).unwrap(),
            tick(0).pts,
        );
        let original = cam.read_at(tick(0).pts).frame().cloned().unwrap();
        let before = Arc::weak_count(&original);
        state.tick(&inputs, tick(0));
        let hd = implicit.slot.latest.load().unwrap();
        assert_eq!((hd.frame.width(), hd.frame.height()), (1920, 1080));
        assert!(Arc::ptr_eq(
            &hd.frame,
            &explicit.slot.latest.load().unwrap().frame
        ));
        assert_eq!(
            Arc::weak_count(&original),
            before,
            "no Weak blocking Arc::get_mut"
        );
        assert_eq!(explicit.slot.reused.load(Ordering::Relaxed), 1);
        assert_eq!(state.fitted.len(), 1);
        cam.publish(original.as_ref().clone(), tick(1).pts);
        state.tick(&inputs, tick(1));
        assert!(Arc::ptr_eq(
            &hd.frame,
            &implicit.slot.latest.load().unwrap().frame
        ));
        assert_eq!(implicit.slot.latest.load().unwrap().tick, 1);
        assert_eq!(implicit.slot.fitted.load(Ordering::Relaxed), 1);
        assert_eq!(explicit.slot.fitted.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn same_dimensions_with_distinct_crop_origins_do_not_share_pixels() {
        use multiview_config::{Anchor, OutputFitMode};
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        cam.publish(gradient(640, 480, canvas().color), tick(0).pts);
        let stores: StoreLookup = Arc::new(move |_| Some(Arc::clone(&cam)));
        let set = Arc::new(SwapCell::from_pointee(Vec::new()));
        let feed = |anchor| {
            AuxFeed::with_format(
                PictureBus::Source("cam".into()),
                Some(AuxFormat::new(
                    320,
                    180,
                    OutputFit::new(OutputFitMode::Cover, anchor),
                )),
            )
        };
        let (top, center) = (feed(Anchor::Top), feed(Anchor::Center));
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(rx, vec![top.clone(), center.clone()], stores, None, &set);
        let mut state = AuxState::default();
        state.tick(&inputs, tick(0));
        assert_eq!(state.fitted.len(), 2);
        assert_eq!(center.slot.fitted.load(Ordering::Relaxed), 1);
        assert_ne!(
            top.slot.latest.load().unwrap().frame.y_plane(),
            center.slot.latest.load().unwrap().frame.y_plane()
        );
    }

    #[test]
    fn preview_and_source_share_one_resize_until_publication_changes() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let store = Arc::clone(&cam);
        let stores: StoreLookup = Arc::new(move |_| Some(Arc::clone(&store)));
        let set = Arc::new(SwapCell::from_pointee(Vec::new()));
        let preview = Arc::new(SwapCell::new(Some(Arc::from("cam"))));
        let size = Some(AuxFormat::new(320, 180, OutputFit::default()));
        let source = AuxFeed::with_format(PictureBus::Source("cam".into()), size);
        let pvw = AuxFeed::with_format(PictureBus::Preview, size);
        let other = AuxFeed::with_format(
            PictureBus::Source("cam".into()),
            Some(AuxFormat::new(160, 90, OutputFit::default())),
        );
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(
            rx,
            vec![source.clone(), pvw.clone(), other.clone()],
            stores,
            Some(preview),
            &set,
        );
        let mut state = AuxState::default();
        cam.publish(gradient(640, 360, canvas().color), tick(0).pts);
        state.tick(&inputs, tick(0));
        let first = source.slot.latest.load().unwrap();
        assert!(Arc::ptr_eq(
            &first.frame,
            &pvw.slot.latest.load().unwrap().frame
        ));
        assert_eq!(other.slot.latest.load().unwrap().frame.width(), 160);
        state.tick(&inputs, tick(1));
        let held = source.slot.latest.load().unwrap();
        assert_eq!(held.tick, 1);
        assert!(Arc::ptr_eq(&first.frame, &held.frame));
        cam.publish(
            Nv12Image::solid(640, 360, 92, 128, 128, canvas().color).unwrap(),
            tick(2).pts,
        );
        state.tick(&inputs, tick(2));
        let next = source.slot.latest.load().unwrap();
        assert!(!Arc::ptr_eq(&first.frame, &next.frame));
        assert!(Arc::ptr_eq(
            &next.frame,
            &pvw.slot.latest.load().unwrap().frame
        ));
        assert_eq!(next.frame.y_plane().first(), Some(&92));
        assert_eq!(source.slot.reused.load(Ordering::Relaxed), 1);
        assert_eq!(pvw.slot.reused.load(Ordering::Relaxed), 3);
    }

    /// #307 review M2: a routed Preview feed whose M/E selection goes cam ->
    /// `layout:wall` -> cam publishes cam pixels, then the composed layout's
    /// pixels, then cam again (the lookup falls back to the M/E layout set).
    #[test]
    fn a_routed_preview_of_a_layout_publishes_the_composed_layout() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let lookup_store = Arc::clone(&cam);
        let stores: StoreLookup =
            Arc::new(move |id: &str| (id == "cam").then(|| Arc::clone(&lookup_store)));
        let wall = Arc::new(TileStore::<Nv12Image>::with_defaults("layout:wall"));
        let set: MeLayoutComposeSet = Arc::new(SwapCell::from_pointee(vec![MeLayoutCompose {
            key: Arc::from("layout:wall"),
            body: wall_body(1, vec![cell(0., 0., 0.5, 0.5, "cam")]),
            store: Arc::clone(&wall),
        }]));
        let preview: Arc<SwapCell<Option<Arc<str>>>> =
            Arc::new(SwapCell::new(Some(Arc::from("cam"))));
        let feed = AuxFeed::new(PictureBus::Preview);
        let slot = Arc::clone(&feed.slot);
        let (tx, rx) = aux_tick_channel();
        tx.active_flag().store(true, Ordering::Release);
        tx.me_layout_flag().store(true, Ordering::Release);
        let _handle = spawn_routing_aux(me_inputs(
            rx,
            vec![feed],
            stores,
            Some(Arc::clone(&preview)),
            &set,
        ))
        .unwrap();
        let cam_frame = gradient(1920, 1080, canvas().color);
        let cam_luma = cam_frame.y_plane().to_vec();
        let published = |i: u64| {
            cam.publish(cam_frame.clone(), tick(i).pts);
            tx.offer(tick(i));
            assert!(wait_for(
                || slot.latest.load().is_some_and(|f| f.tick == i) && wall.sequence() > i
            ));
            slot.latest.load().unwrap()
        };
        let first = published(0);
        assert_eq!(first.frame.y_plane(), cam_luma.as_slice(), "cam pixels");
        preview.store(Some(Arc::from("layout:wall")));
        let layout = published(1);
        assert_ne!(layout.frame.y_plane(), cam_luma.as_slice());
        assert!(layout.generation > first.generation);
        // The composed layout: the background outside the cell, the cam
        // inside it (top-left quarter).
        let y = layout.frame.y_plane();
        let w = 1920_usize;
        assert_eq!(y[1079 * w + 1919], 16, "background luma bottom-right");
        let (cell_y, cell_x) = (100_usize, 100_usize);
        assert_ne!(y[cell_y * w + cell_x], 16, "the cam is drawn in its cell");
        let composed = wall.read_at(
            OutputClock::new(Rational::new(30_000, 1001))
                .unwrap()
                .pts_at(1),
        );
        assert_eq!(
            composed.frame().unwrap().y_plane(),
            y,
            "exactly the layout store's composed picture"
        );
        preview.store(Some(Arc::from("cam")));
        let back = published(2);
        assert_eq!(back.frame.y_plane(), cam_luma.as_slice(), "cam again");
        assert!(back.generation > layout.generation);
    }

    #[test]
    fn independent_instances_share_clean_render_until_a_binding_diverges() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        cam.publish(gradient(1920, 1080, canvas().color), tick(0).pts);
        let stores: StoreLookup = Arc::new(move |id| (id == "cam").then(|| Arc::clone(&cam)));
        let instance = |id: &str, input: &str| {
            let mut body = wall_body(1, vec![cell(0., 0., 0.5, 0.5, input)]);
            Arc::make_mut(&mut body).id = id.into();
            AuxFeed::new(PictureBus::Layout(LayoutRef::new(body)))
        };
        let a = instance("studio", "cam");
        let b = instance("truck", "cam");
        let set = Arc::new(SwapCell::from_pointee(Vec::new()));
        let (_, rx) = aux_tick_channel();
        let inputs = me_inputs(rx, vec![a.clone(), b.clone()], stores, None, &set);
        let mut state = AuxState::default();
        let picture = |feed: &AuxFeed| Arc::clone(&feed.slot.latest.load().unwrap().frame);
        state.tick(&inputs, tick(0));
        assert!(Arc::ptr_eq(&picture(&a), &picture(&b)));
        assert_eq!(b.slot.work().unwrap().reused, 1);
        let changed = instance("truck", "missing");
        inputs
            .feeds
            .store(Arc::new(vec![changed.clone(), a.clone()]));
        state.tick(&inputs, tick(1));
        assert_ne!(picture(&a).y_plane(), picture(&changed).y_plane());
        assert_eq!(changed.slot.work().unwrap().reused, 0);
        inputs.feeds.store(Arc::new(vec![b.clone(), a.clone()]));
        state.tick(&inputs, tick(2));
        assert!(Arc::ptr_eq(&picture(&a), &picture(&b)));
        assert_eq!(a.slot.work().unwrap().reused, 1);
        assert_eq!(a.slot.work().unwrap().published, 3);
    }

    fn first_me_frame_ready(store: &TileStore<Nv12Image>) -> bool {
        // Single offered tick, no replacement or clear. Observe the ring we
        // will assert against, without advancing its latch while waiting.
        let clock = OutputClock::new(Rational::new(30_000, 1001)).unwrap();
        store.sequence() > 0 && store.peek_picture(clock.pts_at(1)).is_some()
    }

    #[test]
    fn latest_slot_alone_does_not_complete_me_ring_publication() {
        let store = TileStore::<Nv12Image>::with_defaults("layout:wall");
        let frame = Arc::new(gradient(32, 32, canvas().color));
        // Reproduce the intermediate state of publish_arc_with_source_time:
        // the slot has advanced but the media-time ring is still empty.
        store.slot().publish_arc(Arc::clone(&frame));
        assert_eq!(store.sequence(), 1);
        assert!(store.read_at(tick(0).pts).frame().is_none());
        assert!(!first_me_frame_ready(&store));
        let clock = OutputClock::new(Rational::new(30_000, 1001)).unwrap();
        store.publish_arc(Arc::clone(&frame), clock.pts_at(1));
        assert!(first_me_frame_ready(&store));
        assert!(Arc::ptr_eq(
            &frame,
            store.read_at(clock.pts_at(1)).frame().unwrap()
        ));
    }

    #[test]
    fn equal_render_body_shares_across_independent_revisions_and_arcs() {
        let body = wall_body(7, vec![cell(0., 0., 0.5, 0.5, "cam")]);
        let mut body2_value = (*body).clone();
        body2_value.revision = 42;
        let body2 = Arc::new(body2_value);
        assert!(!Arc::ptr_eq(&body, &body2));
        assert_ne!(body.revision, body2.revision);
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let lookup_store = Arc::clone(&cam);
        let stores: StoreLookup =
            Arc::new(move |id: &str| (id == "cam").then(|| Arc::clone(&lookup_store)));
        let layout_store = Arc::new(TileStore::<Nv12Image>::with_defaults("layout:wall"));
        let set: MeLayoutComposeSet = Arc::new(SwapCell::from_pointee(vec![MeLayoutCompose {
            key: Arc::from("layout:wall"),
            body: body2,
            store: Arc::clone(&layout_store),
        }]));
        let first = AuxFeed::new(PictureBus::Layout(LayoutRef::new(Arc::clone(&body))));
        let first_slot = Arc::clone(&first.slot);
        let (tx, rx) = aux_tick_channel();
        tx.active_flag().store(true, Ordering::Release);
        tx.me_layout_flag().store(true, Ordering::Release);
        let handle = spawn_routing_aux(me_inputs(rx, vec![first], stores, None, &set)).unwrap();
        let source = gradient(1920, 1080, canvas().color);
        cam.publish(source, tick(0).pts);
        tx.offer(tick(0));
        assert!(wait_for(
            || first_slot.latest.load().is_some() && first_me_frame_ready(&layout_store)
        ));
        let output = first_slot.latest.load().unwrap();
        let clock = OutputClock::new(Rational::new(30_000, 1001)).unwrap();
        let me_read = layout_store.read_at(clock.pts_at(1));
        let me = me_read.frame().unwrap();
        assert!(
            Arc::ptr_eq(&output.frame, me),
            "M/E and output independently resolved bodies share the immutable image"
        );
        drop(handle);
    }

    #[test]
    fn render_equivalence_ignores_revision_and_overlay_but_keeps_pixels_and_slates() {
        let base = wall_body(10, vec![cell(0., 0., 0.5, 0.5, "cam")]);
        let geometry = wall_body(11, vec![cell(0., 0., 0.75, 0.75, "cam")]);
        assert!(!same_layout_render(&base, &geometry));
        let mut overlay = (*base).clone();
        overlay.revision += 1;
        overlay.overlays.tally = !base.overlays.tally;
        assert!(same_layout_render(&base, &overlay));
        let changed_slate = crate::aux_layout::RoutedLayout {
            slates: vec![multiview_config::FailoverSlate::Bars],
            ..(*base).clone()
        };
        assert!(!same_layout_render(&base, &changed_slate));
        let another_revision = wall_body(99, base.layout.cells.clone());
        assert!(same_layout_render(&base, &another_revision));
    }

    #[test]
    fn probe_recovery_preserves_cell_order_and_releases_images_not_storage() {
        use multiview_core::traits::SourceState;
        let body = wall_body(
            1,
            vec![
                cell(0., 0., 0.5, 0.5, "cam"),
                cell(0.5, 0., 0.5, 0.5, "missing"),
                cell(0., 0.5, 0.5, 0.5, "cam"),
            ],
        );
        let probe = Arc::new(gradient(64, 64, canvas().color));
        let store = TileStore::with_defaults("cam");
        store.publish_arc(Arc::clone(&probe), tick(0).pts);
        let mut samples = TickSamples::default();
        samples
            .0
            .insert(Arc::from("cam"), store.read_at(tick(0).pts));
        let refs = Arc::strong_count(&probe);
        let mut slot = LayoutRenderSlot {
            active: Some(SharedLayoutRender {
                body,
                picture: Arc::new(gradient(64, 64, canvas().color)),
                states: vec![
                    (Arc::from("cam"), SourceState::Live),
                    (Arc::from("missing"), SourceState::NoSignal),
                    (Arc::from("cam"), SourceState::Live),
                ],
                frames: Vec::new(),
            }),
            ..Default::default()
        };
        assert!(slot.reuse(&samples, true).is_none());
        assert_eq!(Arc::strong_count(&probe), refs);
        samples.0.insert(
            Arc::from("missing"),
            multiview_framestore::TileRead::NoSignal,
        );
        let render = slot.reuse(&samples, true).unwrap();
        let [Some(first), None, Some(last)] = render.frames.as_slice() else {
            panic!("incorrect probe order")
        };
        assert!(Arc::ptr_eq(first, &probe) && Arc::ptr_eq(last, &probe));
        let storage = render.frames.as_ptr();
        slot.release();
        assert_eq!(Arc::strong_count(&probe), refs);
        assert_eq!(slot.frames.as_ptr(), storage);
        assert!(slot.reuse(&samples, true).is_none());
    }

    #[test]
    fn clean_first_render_cannot_supply_missing_frames_to_flags_bake() {
        let body = wall_body(1, vec![cell(0., 0., 0.5, 0.5, "cam")]);
        let clean = SharedLayoutRender {
            body: Arc::clone(&body),
            picture: Arc::new(gradient(1920, 1080, canvas().color)),
            states: vec![(Arc::from("cam"), multiview_core::traits::SourceState::Live)],
            frames: Vec::new(),
        };
        assert!(!shared_render_metadata_ok(&clean, true));
        assert!(shared_render_metadata_ok(&clean, false));

        // A flags consumer requires one frame slot for the one bound cell.
        // Do not synthesize it from an unrelated cache entry: fail closed and
        // let that canvas perform its own compose/read.
        let mut body_two_cells = (*body).clone();
        body_two_cells
            .layout
            .cells
            .push(cell(0.5, 0., 0.5, 0.5, "other"));
        let unrelated = SharedLayoutRender {
            body: Arc::new(body_two_cells),
            picture: Arc::clone(&clean.picture),
            states: vec![
                (Arc::from("cam"), multiview_core::traits::SourceState::Live),
                (
                    Arc::from("other"),
                    multiview_core::traits::SourceState::NoSignal,
                ),
            ],
            frames: vec![None, Some(Arc::clone(&clean.picture))],
        };
        assert!(!same_layout_render(
            clean.body.as_ref(),
            unrelated.body.as_ref()
        ));
        let partial = SharedLayoutRender {
            body: Arc::clone(&body),
            picture: Arc::clone(&clean.picture),
            states: clean.states.clone(),
            frames: vec![Some(Arc::clone(&clean.picture)), None],
        };
        assert!(!shared_render_metadata_ok(&partial, true));
    }

    /// #307 review M4: an edited body that changes geometry produces
    /// different composed pixels in the same store.
    #[test]
    fn an_edited_body_changes_the_composed_pixels() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let lookup_store = Arc::clone(&cam);
        let stores: StoreLookup =
            Arc::new(move |id: &str| (id == "cam").then(|| Arc::clone(&lookup_store)));
        let wall = Arc::new(TileStore::<Nv12Image>::with_defaults("layout:wall"));
        let set: MeLayoutComposeSet = Arc::new(SwapCell::from_pointee(vec![MeLayoutCompose {
            key: Arc::from("layout:wall"),
            body: wall_body(1, vec![cell(0., 0., 0.5, 0.5, "cam")]),
            store: Arc::clone(&wall),
        }]));
        let (tx, rx) = aux_tick_channel();
        tx.me_layout_flag().store(true, Ordering::Release);
        let _handle = spawn_routing_aux(me_inputs(rx, Vec::new(), stores, None, &set)).unwrap();
        let cam_frame = gradient(1920, 1080, canvas().color);
        cam.publish(cam_frame.clone(), tick(0).pts);
        tx.offer(tick(0));
        assert!(wait_for(|| wall.read_at(tick(1).pts).frame().is_some()));
        let before = wall
            .read_at(tick(1).pts)
            .frame()
            .unwrap()
            .y_plane()
            .to_vec();
        let w = 1920_usize;
        // Top-left drawn, bottom-right background.
        assert_ne!(before[100 * w + 100], 16);
        assert_eq!(before[1000 * w + 1800], 16);
        // The edit moves the cell to the bottom-right quarter.
        set.store(Arc::new(vec![MeLayoutCompose {
            key: Arc::from("layout:wall"),
            body: wall_body(2, vec![cell(0.5, 0.5, 0.5, 0.5, "cam")]),
            store: Arc::clone(&wall),
        }]));
        cam.publish(cam_frame, tick(1).pts);
        tx.offer(tick(1));
        // The ring append follows the sequence bump: wait for the frame.
        assert!(wait_for(|| wall.sequence() == 2
            && wall
                .read_at(tick(2).pts)
                .frame()
                .is_some_and(|f| f.y_plane()[1000 * 1920 + 1800] != 16)));
        let after = wall
            .read_at(tick(2).pts)
            .frame()
            .unwrap()
            .y_plane()
            .to_vec();
        assert_ne!(before, after, "the edit changed the composed pixels");
        assert_eq!(after[100 * w + 100], 16, "top-left is background now");
        assert_ne!(after[1000 * w + 1800], 16, "the cam is drawn bottom-right");
    }

    /// Join the aux thread, which must be ending. Its exit raises `failed`, so
    /// the flag is settled afterwards. A panic prints its backtrace first, which
    /// can take many seconds on a loaded host.
    fn join_ended(handle: &mut RoutingAuxHandle) {
        let join = handle.join.take().unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        while !join.is_finished() {
            assert!(Instant::now() < deadline, "the aux thread did not end");
            std::thread::sleep(Duration::from_millis(2));
        }
        join.join().unwrap();
    }

    fn wait_for(cond: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        false
    }

    fn tick(i: u64) -> AuxTick {
        let clock = OutputClock::new(Rational::new(30_000, 1001)).unwrap();
        AuxTick {
            index: i,
            pts: clock.pts_at(i),
        }
    }

    /// #745: after a slow pass the thread composes the newest waiting tick. It
    /// does not work off the older ones first: with more than one tick of work
    /// per pass that keeps every routed picture a full queue behind.
    #[test]
    fn a_slow_pass_is_followed_by_the_newest_tick() {
        let cam = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        cam.publish(gradient(640, 480, canvas().color), tick(0).pts);
        let (entered_tx, entered) = std::sync::mpsc::channel::<()>();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new((entered_tx, gate));
        let first = AtomicBool::new(true);
        let stores: StoreLookup = Arc::new(move |id: &str| {
            if first.swap(false, Ordering::SeqCst) {
                let gate = gate.lock().unwrap();
                let _ = gate.0.send(());
                let _ = gate.1.recv();
            }
            (id == "cam").then(|| Arc::clone(&cam))
        });
        let feed = AuxFeed::new(PictureBus::Source("cam".to_owned()));
        let slot = Arc::clone(&feed.slot);
        let (tx, _handle) = spawn_with(stores, vec![feed]);
        tx.offer(tick(0));
        entered.recv_timeout(Duration::from_secs(60)).unwrap();
        for i in 1..=4 {
            tx.offer(tick(i));
        }
        assert_eq!(tx.dropped_counter().load(Ordering::Relaxed), 0);
        release.send(()).unwrap();
        assert!(wait_for(|| slot.latest.load().is_some_and(|f| f.tick == 4)));
        assert_eq!(
            slot.composed.load(Ordering::Relaxed),
            2,
            "ticks 1 to 3 are skipped, not worked off"
        );
    }

    #[test]
    fn the_newest_waiting_tick_is_taken_and_the_skipped_ones_count() {
        let pick = |halved: bool, first: u64, waiting: &[u64]| {
            let mut backoff = BackOff::new(1);
            backoff.halved = halved;
            let dropped = AtomicU64::new(0);
            let (picked, next) = newest_tick(
                tick(first),
                waiting.iter().map(|i| tick(*i)),
                || false,
                &backoff,
                &dropped,
            );
            assert_eq!(next, None);
            (picked.index, dropped.into_inner())
        };
        assert_eq!(pick(false, 1, &[]), (1, 0));
        assert_eq!(pick(false, 1, &[2, 3, 4]), (4, 3));
        // Halved: the newest even tick wins, and an odd one is never a loss.
        assert_eq!(pick(true, 1, &[2, 3, 4, 5]), (4, 1));
        assert_eq!(pick(true, 4, &[5]), (4, 0));
        assert_eq!(pick(true, 5, &[]), (5, 0));
    }

    /// A layout that reads its own earlier pictures gets every tick, also those
    /// that already wait when the thread first sees it.
    #[test]
    fn a_history_layout_first_seen_behind_a_slow_pass_gets_every_waiting_tick() {
        let mut empty = cell(0., 0., 1., 1., "unused");
        empty.source = None;
        let mut body = (*wall_body(1, vec![empty])).clone();
        body.cell_indices.insert("back".to_owned(), 0);
        let history = LayoutRef::new(Arc::new(body))
            .with_clean_feedback([("back", 1)], MAX_HISTORY_BYTES)
            .unwrap();
        let (entered_tx, entered) = std::sync::mpsc::channel::<()>();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new((entered_tx, gate));
        let first = AtomicBool::new(true);
        let stores: StoreLookup = Arc::new(move |_: &str| {
            if first.swap(false, Ordering::SeqCst) {
                let gate = gate.lock().unwrap();
                let _ = gate.0.send(());
                let _ = gate.1.recv();
            }
            None
        });
        let (tx, rx) = aux_tick_channel();
        tx.active_flag().store(true, Ordering::Release);
        let set: MeLayoutComposeSet = Arc::new(SwapCell::from_pointee(Vec::new()));
        let source = AuxFeed::new(PictureBus::Source("cam".to_owned()));
        let inputs = me_inputs(rx, vec![source.clone()], stores, None, &set);
        let feeds = Arc::clone(&inputs.feeds);
        let _handle = spawn_routing_aux(inputs).unwrap();
        tx.offer(tick(0));
        entered.recv_timeout(Duration::from_secs(60)).unwrap();
        for i in 1..=4 {
            tx.offer(tick(i));
        }
        let wall = AuxFeed::new(PictureBus::Layout(history));
        let slot = Arc::clone(&wall.slot);
        feeds.store(Arc::new(vec![source, wall]));
        release.send(()).unwrap();
        assert!(wait_for(|| slot.latest.load().is_some_and(|f| f.tick == 4)));
        assert_eq!(slot.composed.load(Ordering::Relaxed), 4, "ticks 1 to 4");
        let work = slot.work().unwrap().history.unwrap();
        assert_eq!(work.missing_reads, 1, "only the first pass has no past");
    }

    /// The pass in which the cadence halves still composes: the back-off is
    /// decided first, then the newest tick that this cadence keeps is taken.
    #[test]
    fn a_burst_in_which_the_cadence_halves_still_gives_a_picture() {
        let tick_ns = 33_366_667;
        let lateness = multiview_engine::lateness::TickLateness::shared();
        let (tx, rx) = aux_tick_channel();
        tx.active_flag().store(true, Ordering::Release);
        let set: MeLayoutComposeSet = Arc::new(SwapCell::from_pointee(Vec::new()));
        let mut inputs = me_inputs(rx, Vec::new(), Arc::new(|_: &str| None), None, &set);
        inputs.tick_ns = tick_ns;
        inputs.program_lateness = Some(Arc::new(SwapCell::new(Some(Arc::clone(&lateness)))));
        let halved = AtomicBool::new(false);
        let mut pacer = Pacer::new(tick_ns);
        let t0 = Instant::now();
        let first = pacer.next(&inputs, &halved, t0, tick(99));
        assert_eq!(first.map(|t| t.index), Some(99));
        for _ in 0..300 {
            lateness.record(20_000_000, 0);
        }
        for i in 101..=103 {
            tx.offer(tick(i));
        }
        let next = pacer.next(&inputs, &halved, t0 + BACKOFF_WINDOW, tick(100));
        assert!(halved.load(Ordering::Relaxed));
        assert_eq!(next.map(|t| t.index), Some(102));
        assert_eq!(inputs.dropped.load(Ordering::Relaxed), 1, "tick 100");
    }

    #[test]
    fn a_panicking_compose_sets_failed_and_ends_the_thread() {
        let stores: StoreLookup = Arc::new(|_id: &str| panic!("injected compose panic"));
        let feed = AuxFeed::new(PictureBus::Source("cam".to_owned()));
        let (tx, mut handle) = spawn_with(stores, vec![feed]);
        tx.offer(tick(0));
        join_ended(&mut handle);
        assert!(handle.failed.load(Ordering::Acquire));
    }

    struct AuxWorkerCleanup {
        release: Arc<(Mutex<bool>, std::sync::Condvar)>,
        join: Mutex<Option<JoinHandle<()>>>,
    }

    impl Drop for AuxWorkerCleanup {
        fn drop(&mut self) {
            let (lock, wake) = &*self.release;
            *lock.lock().unwrap() = true;
            wake.notify_all();
            if let Some(join) = self.join.get_mut().unwrap().take() {
                let _ = join.join();
            }
        }
    }

    struct AuxScenario {
        tx: multiview_engine::AuxTickSender,
        failed: Arc<AtomicBool>,
        release: Arc<(Mutex<bool>, std::sync::Condvar)>,
        slot: Arc<PictureBusSlot>,
        cleanup: AuxWorkerCleanup,
    }

    fn spawn_aux_scenario(panic_worker: bool) -> AuxScenario {
        let (tx, rx) = aux_tick_channel();
        tx.active_flag().store(true, Ordering::Release);
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let worker_release = Arc::clone(&release);
        let entered = Arc::new(AtomicBool::new(false));
        let worker_entered = Arc::clone(&entered);
        let stores: StoreLookup = Arc::new(move |_id: &str| {
            assert!(!panic_worker, "injected routing aux panic");
            worker_entered.store(true, Ordering::Release);
            let (lock, wake) = &*worker_release;
            let released = lock.lock().unwrap();
            let _released = wake.wait_while(released, |done| !*done).unwrap();
            None
        });
        let feed = AuxFeed::new(PictureBus::Source("cam".to_owned()));
        let slot = Arc::clone(&feed.slot);
        let inputs = AuxInputs {
            rx,
            dropped: tx.dropped_counter(),
            feeds: Arc::new(SwapCell::from_pointee(vec![feed])),
            stores,
            preview_selection: None,
            canvas: canvas(),
            layout_canvas: crate::aux_layout::LayoutCanvasSpec {
                width: 1920,
                height: 1080,
                color: CanvasColor::default(),
                background: [16, 128, 128],
            },
            program_lateness: None,
            cadence: Rational::new(25, 1),
            output_clock: OutputClock::new(Rational::new(25, 1)).unwrap(),
            tick_ns: 0,
            me_layouts: None,
            #[cfg(feature = "overlay")]
            overlays: None,
            #[cfg(test)]
            me_publish_gate: None,
        };
        let mut handle = spawn_routing_aux(inputs).unwrap();
        let failed = Arc::clone(&handle.failed);
        let cleanup = AuxWorkerCleanup {
            release: Arc::clone(&release),
            join: Mutex::new(handle.join.take()),
        };
        tx.offer(tick(0));
        if panic_worker {
            assert!(
                wait_for(|| failed.load(Ordering::Acquire)),
                "worker panic not observed"
            );
        } else {
            // Wait until the actual worker enters the store lookup and
            // remains wedged there before we send more clock ticks.
            assert!(
                wait_for(|| entered.load(Ordering::Acquire)),
                "worker did not enter store lookup"
            );
        }
        AuxScenario {
            tx,
            failed,
            release,
            slot,
            cleanup,
        }
    }

    fn assert_program_ticks_while_aux_stalls(scenario: AuxScenario, panic_worker: bool) {
        // Run the actual Program runtime and publish its frames while the
        // real aux worker is blocked or has panicked.
        let cadence = Rational::new(25, 1);
        let period = Duration::from_millis(40);
        let time_source = Arc::new(multiview_engine::clock::ManualTimeSource::new());
        let time: Arc<dyn multiview_engine::TimeSource> = time_source.clone();
        let publisher = multiview_engine::EnginePublisher::<u64, i64>::new(512);
        let mut subscription = publisher.subscribe();
        let mut runtime = multiview_engine::EngineRuntime::new(
            multiview_engine::OutputClock::new(cadence).unwrap(),
            test_program_drive(cadence),
            time,
            multiview_engine::CooperativePacer,
        );
        let stop = multiview_engine::StopSignal::new();
        let worker_stop = stop.clone();
        let time_control = Arc::clone(&time_source);
        let control = multiview_engine::WithAuxTick {
            inner: multiview_engine::ClosureControl(
                move |_drive: &mut multiview_engine::CompositorDrive<Nv12Image>| {
                    time_control.advance(period);
                },
            ),
            aux: scenario.tx.clone(),
        };
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let program_thread = std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(runtime.run_for_with_frame_control(
                    &publisher,
                    &worker_stop,
                    300,
                    |frame| frame.tick.index,
                    |frame| Some(frame.pts().as_nanos()),
                    control,
                ))
                .unwrap();
            result_tx
                .send((result.ticks, runtime.frames_repeated()))
                .unwrap();
        });
        let (ticks, repeats) = match result_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(result) => result,
            Err(error) => {
                stop.stop();
                program_thread.join().unwrap();
                panic!("Program runtime stalled while offering aux ticks: {error}");
            }
        };
        program_thread.join().unwrap();
        assert_eq!(ticks, 300);
        assert_eq!(repeats, 0);
        let mut frames = Vec::with_capacity(300);
        for _ in 0..300 {
            frames.push(subscription.try_recv().unwrap());
        }
        for (index, frame) in frames.iter().enumerate() {
            let index = u64::try_from(index).unwrap();
            assert_eq!(frame.seq, index + 1, "Program sequence at {index}");
            assert_eq!(*frame.event, i64::try_from(index).unwrap() * 40_000_000);
        }
        let sent = scenario.tx.sent_counter().load(Ordering::Relaxed);
        let dropped = scenario.tx.dropped_counter().load(Ordering::Relaxed);
        assert_eq!(sent + dropped, 301, "every offered tick is accounted");
        assert_eq!(sent, if panic_worker { 1 } else { 5 });
        assert_eq!(dropped, if panic_worker { 300 } else { 296 });
        assert_eq!(scenario.failed.load(Ordering::Acquire), panic_worker);

        {
            let (lock, wake) = &*scenario.release;
            *lock.lock().unwrap() = true;
            wake.notify_all();
        }
        drop(scenario.tx);
        if !panic_worker {
            assert!(
                wait_for(|| scenario.failed.load(Ordering::Acquire)),
                "worker did not finish after release"
            );
            scenario
                .cleanup
                .join
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .join()
                .unwrap();
            assert!(scenario.failed.load(Ordering::Acquire));
        }
        assert!(
            scenario.slot.latest.load().is_none(),
            "worker publishes no picture"
        );
    }

    #[test]
    fn actual_aux_worker_wedge_and_panic_preserve_program_tick_isolation() {
        // Exercise the real routing worker and the real Program clock. This
        // proves tick isolation only; it does not inspect output pixels.
        for panic_worker in [false, true] {
            let scenario = spawn_aux_scenario(panic_worker);
            assert_program_ticks_while_aux_stalls(scenario, panic_worker);
        }
    }

    #[test]
    fn program_watchdog_stop_wakes_cooperative_pacer_and_joins() {
        let cadence = Rational::new(25, 1);
        let time: Arc<dyn multiview_engine::TimeSource> =
            Arc::new(multiview_engine::clock::ManualTimeSource::new());
        let mut runtime = multiview_engine::EngineRuntime::new(
            multiview_engine::OutputClock::new(cadence).unwrap(),
            test_program_drive(cadence),
            time,
            multiview_engine::CooperativePacer,
        );
        let publisher = multiview_engine::EnginePublisher::<u64, u64>::new(8);
        let stop = multiview_engine::StopSignal::new();
        let worker_stop = stop.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(runtime.run_for_with_frame_control(
                    &publisher,
                    &worker_stop,
                    300,
                    |frame| frame.tick.index,
                    |_frame| None::<u64>,
                    multiview_engine::ClosureControl(
                        |_: &mut multiview_engine::CompositorDrive<Nv12Image>| {},
                    ),
                ));
            done_tx.send(result.map(|outcome| outcome.stop)).unwrap();
        });
        let completion = done_rx.recv_timeout(Duration::from_millis(50));
        assert!(
            completion.is_err(),
            "runtime unexpectedly completed before stop"
        );
        stop.stop();
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap(),
            multiview_engine::RunStop::Stopped
        );
        worker.join().unwrap();
    }

    fn test_program_drive(cadence: Rational) -> multiview_engine::CompositorDrive<Nv12Image> {
        use multiview_compositor::blend::LinearRgba;
        use multiview_core::layout::{Canvas, Layout};
        let color = CanvasColor::default().output_tag();
        multiview_engine::CompositorDrive::new(
            Arc::new(Layout {
                name: "aux-test-program".to_owned(),
                canvas: Canvas {
                    width: 16,
                    height: 16,
                    fps_num: cadence.num,
                    fps_den: cadence.den,
                },
                cells: Vec::new(),
            }),
            std::collections::HashMap::new(),
            Nv12Image::solid(16, 16, 16, 128, 128, color).unwrap(),
            CanvasColor::default(),
            LinearRgba::TRANSPARENT,
        )
        .unwrap()
    }

    #[test]
    fn a_never_live_store_publishes_nothing() {
        let store = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let lookup_store = Arc::clone(&store);
        let reads = Arc::new(AtomicU64::new(0));
        let lookups = Arc::clone(&reads);
        let stores: StoreLookup = Arc::new(move |id: &str| {
            (id == "cam").then(|| {
                let sample = Arc::clone(&lookup_store);
                lookups.fetch_add(1, Ordering::Release);
                sample
            })
        });
        let feed = AuxFeed::new(PictureBus::Source("cam".to_owned()));
        let slot = Arc::clone(&feed.slot);
        let missing = AuxFeed::new(PictureBus::Source("absent".to_owned()));
        let missing_slot = Arc::clone(&missing.slot);
        let (tx, handle) = spawn_with(stores, vec![feed, missing]);
        for i in 0..3 {
            tx.offer(tick(i));
            // The channel drops on full. Wait for this lookup and for read_at
            // to release its temporary store (only fixture + lookup own it).
            assert!(wait_for(
                || reads.load(Ordering::Acquire) == i + 1 && Arc::strong_count(&store) == 2
            ));
            assert_eq!(slot.composed.load(Ordering::Relaxed), 0);
            assert!(slot.latest.load().is_none());
        }
        // Then a live frame lands: the thread really is running and publishing.
        store.publish(gradient(1920, 1080, canvas().color), tick(3).pts);
        tx.offer(tick(3));
        assert_eq!(tx.dropped_counter().load(Ordering::Relaxed), 0);
        assert_eq!(tx.sent_counter().load(Ordering::Relaxed), 4);
        assert!(wait_for(|| slot.composed.load(Ordering::Relaxed) == 1));
        assert_eq!(slot.latest.load().unwrap().tick, 3);
        assert_eq!(missing_slot.composed.load(Ordering::Relaxed), 0);
        assert!(missing_slot.latest.load().is_none());
        assert!(!handle.failed.load(Ordering::Acquire));
        drop(tx);
        assert!(
            wait_for(|| handle.failed.load(Ordering::Acquire)),
            "exit raises failed"
        );
    }

    fn vertical() -> AuxFormat {
        AuxFormat::new(
            1080,
            1920,
            OutputFit::new(
                multiview_config::OutputFitMode::Cover,
                multiview_config::Anchor::Center,
            ),
        )
    }

    #[test]
    fn a_vertical_cover_feed_composes_at_its_format_with_the_cover_crop() {
        let c = canvas();
        let tile = Arc::new(gradient(1920, 1080, c.color));
        let mut state = FeedState::default();
        let out = state.compose_at(&tile, c, Some(vertical())).unwrap();
        assert_eq!((out.width(), out.height()), (1080, 1920));
        assert_eq!(out.color(), c.color);
        let (crop, dst) = fit_rects(
            1920,
            1080,
            1080,
            1920,
            multiview_config::OutputFitMode::Cover,
            multiview_config::Anchor::Center,
        )
        .unwrap();
        assert_eq!(crop, Rect::new(656, 0, 608, 1080));
        let mut y = vec![0u8; 1080 * 1920];
        let mut uv = vec![0u8; 1080 * 1920 / 2];
        blit_region(&tile, crop, 1080, &mut y, &mut uv, dst);
        assert!(out.y_plane().eq(y.as_slice()), "luma parity");
        assert!(out.uv_plane().eq(uv.as_slice()), "chroma parity");
    }

    #[test]
    fn a_tile_already_at_the_format_passes_the_same_arc() {
        let c = canvas();
        let tile = Arc::new(gradient(1080, 1920, c.color));
        let mut state = FeedState::default();
        let out = state.compose_at(&tile, c, Some(vertical())).unwrap();
        assert!(
            Arc::ptr_eq(&out, &tile),
            "identity at the format allocates nothing"
        );
        // A tile with another colour tag is still held, at any format.
        let other = ColorInfo::default().resolve_defaults(640, 480);
        let odd = Arc::new(gradient(640, 480, other));
        assert!(state.compose_at(&odd, c, Some(vertical())).is_none());
    }

    #[test]
    fn a_formatted_feed_cannot_alias_a_literal_source_name() {
        let f = vertical();
        let literal = format!(
            "cam@{}x{}/{:?}/{:?}",
            f.width, f.height, f.fit.mode, f.fit.anchor
        );
        let named = AuxFeed::new(PictureBus::Source(literal));
        let resized = AuxFeed::with_format(PictureBus::Source("cam".into()), Some(f));
        assert_ne!(named.key, resized.key);
    }

    #[test]
    fn the_aux_thread_publishes_a_formatted_feed_at_its_size() {
        let store = Arc::new(TileStore::<Nv12Image>::with_defaults("cam"));
        let lookup_store = Arc::clone(&store);
        let stores: StoreLookup =
            Arc::new(move |id: &str| (id == "cam").then(|| Arc::clone(&lookup_store)));
        let plain = AuxFeed::new(PictureBus::Source("cam".to_owned()));
        let tall = AuxFeed::with_format(PictureBus::Source("cam".to_owned()), Some(vertical()));
        assert_ne!(plain.key, tall.key, "per-feed state is per (bus, format)");
        let (plain_slot, tall_slot) = (Arc::clone(&plain.slot), Arc::clone(&tall.slot));
        let (tx, _handle) = spawn_with(stores, vec![plain, tall]);
        store.publish(gradient(1920, 1080, canvas().color), tick(0).pts);
        tx.offer(tick(0));
        assert!(wait_for(|| tall_slot.composed.load(Ordering::Relaxed) == 1
            && plain_slot.composed.load(Ordering::Relaxed) == 1));
        let frame = tall_slot.latest.load().unwrap();
        assert_eq!((frame.frame.width(), frame.frame.height()), (1080, 1920));
        let canvas_frame = plain_slot.latest.load().unwrap();
        assert_eq!(
            (canvas_frame.frame.width(), canvas_frame.frame.height()),
            (1920, 1080)
        );
    }

    #[test]
    fn base_formats_collapse_at_canvas_size_and_feed_formats_keep_the_fit() {
        let cfg = multiview_config::MultiviewConfig::load_from_toml(
            r##"
schema_version = 1
[canvas]
width = 1920
height = 1080
fps = "30000/1001"
pixel_format = "nv12"
background = "#101014"
[canvas.color]
profile = "sdr-bt709-limited"
[layout]
kind = "preset"
preset = "2x2"
[[sources]]
id = "a"
kind = "test"
[[outputs]]
kind = "hls"
id = "same"
path = "/x"
codec = "h264"
[outputs.format]
width = 1920
height = 1080
[[outputs]]
kind = "hls"
id = "tall"
path = "/y"
codec = "h264"
[outputs.format]
width = 1080
height = 1920
fit = { mode = "cover" }
[[outputs]]
kind = "hls"
id = "same-cover"
path = "/w"
codec = "h264"
[outputs.format]
width = 1920
height = 1080
fit = { mode = "cover", anchor = "top" }
[[outputs]]
kind = "hls"
id = "none"
path = "/z"
codec = "h264"
"##,
        )
        .unwrap();
        let base: Vec<_> = cfg
            .outputs
            .iter()
            .map(|o| AuxFormat::base_of_output(o, canvas()))
            .collect();
        assert_eq!(base, vec![None, Some(vertical()), None, None]);
        // A routed feed honours a canvas-sized non-default fit (#342 M3).
        let feeds: Vec<_> = cfg
            .outputs
            .iter()
            .map(|o| AuxFormat::feed_of_output(o, canvas()))
            .collect();
        let canvas_cover_top = AuxFormat::new(
            1920,
            1080,
            OutputFit::new(
                multiview_config::OutputFitMode::Cover,
                multiview_config::Anchor::Top,
            ),
        );
        assert_eq!(
            feeds,
            vec![None, Some(vertical()), Some(canvas_cover_top), None]
        );
    }

    #[test]
    fn a_canvas_sized_cover_feed_fills_the_canvas_instead_of_letterboxing() {
        let c = canvas();
        let tile = Arc::new(gradient(640, 480, c.color));
        let cover = AuxFormat::new(
            1920,
            1080,
            OutputFit::new(
                multiview_config::OutputFitMode::Cover,
                multiview_config::Anchor::Center,
            ),
        );
        let out = FeedState::default()
            .compose_at(&tile, c, Some(cover))
            .unwrap();
        let (crop, dst) = fit_rects(
            640,
            480,
            1920,
            1080,
            multiview_config::OutputFitMode::Cover,
            multiview_config::Anchor::Center,
        )
        .unwrap();
        assert_eq!(dst, Rect::full(1920, 1080), "no letterbox bars");
        let mut y = vec![0u8; 1920 * 1080];
        let mut uv = vec![0u8; 1920 * 1080 / 2];
        blit_region(&tile, crop, 1920, &mut y, &mut uv, dst);
        assert!(out.y_plane().eq(y.as_slice()), "luma parity");
        assert!(out.uv_plane().eq(uv.as_slice()), "chroma parity");
    }

    /// PR 2 (#306, §7): Program's p99 lateness over a 10 s window above half
    /// the tick halves the aux cadence (odd ticks skipped); a window under
    /// half restores it. A window shorter than 10 s never decides.
    #[test]
    fn the_back_off_halves_on_late_program_windows_and_recovers() {
        let tick_ns = 33_366_667; // 29.97
        let lateness = multiview_engine::lateness::TickLateness::shared();
        let mut backoff = BackOff::new(tick_ns);
        lateness.watch_over_ns(backoff.threshold_ns()); // as `run` does every tick
        let t0 = Instant::now();
        assert!(!backoff.observe(t0, lateness.snapshot()));
        // 100 ticks at 20 ms late (> 16.7 ms = half the tick), 5 s in: too
        // early to decide.
        for _ in 0..100 {
            lateness.record(20_000_000, 0);
        }
        assert!(!backoff.observe(t0 + Duration::from_secs(5), lateness.snapshot()));
        assert!(backoff.observe(t0 + Duration::from_secs(10), lateness.snapshot()));
        assert!(backoff.skips(1) && !backoff.skips(2));
        // A window on time recovers.
        for _ in 0..300 {
            lateness.record(1_000_000, 0);
        }
        assert!(!backoff.observe(t0 + Duration::from_secs(20), lateness.snapshot()));
        assert!(!backoff.skips(1));
        // A disabled back-off (no tick) never halves.
        let mut off = BackOff::new(0);
        off.observe(t0, multiview_engine::lateness::LatenessSnapshot::default());
        for _ in 0..100 {
            lateness.record(60_000_000, 0);
        }
        assert!(!off.observe(t0 + Duration::from_secs(11), lateness.snapshot()));
    }

    /// mda001 (Dec 2026): ticks at 9 ms land in the 8..16.7 ms bucket, so the
    /// bucketed p99 reads 16.7 ms — above half a 29.97 tick (16.683 ms) —
    /// although no tick is anywhere near half a tick late. The back-off must
    /// not halve the routed pictures on that; a real over-half-tick p99 does.
    #[test]
    fn the_back_off_ignores_a_bucket_edge_above_half_a_tick() {
        let tick_ns = 33_366_667; // 29.97
        let lateness = multiview_engine::lateness::TickLateness::shared();
        let mut backoff = BackOff::new(tick_ns);
        lateness.watch_over_ns(backoff.threshold_ns());
        let t0 = Instant::now();
        backoff.observe(t0, lateness.snapshot());
        for _ in 0..290 {
            lateness.record(5_000_000, 0);
        }
        for _ in 0..10 {
            lateness.record(9_000_000, 0);
        }
        let window = lateness.snapshot();
        assert_eq!(window.fine_quantile_upper_ns(990), Some(16_700_000));
        assert!(!backoff.observe(t0 + Duration::from_secs(10), window));
        // 1 % + 1 tick over half a tick: p99 is over, the cadence halves.
        for _ in 0..296 {
            lateness.record(5_000_000, 0);
        }
        for _ in 0..4 {
            lateness.record(16_700_000, 0);
        }
        assert!(backoff.observe(t0 + Duration::from_secs(20), lateness.snapshot()));
    }

    /// A 1 ns tick still backs off: its threshold is never the "disabled" 0.
    #[test]
    fn a_one_nanosecond_tick_still_backs_off() {
        let lateness = multiview_engine::lateness::TickLateness::shared();
        let mut backoff = BackOff::new(1);
        assert_eq!(backoff.threshold_ns(), 1);
        assert!(lateness.watch_over_ns(backoff.threshold_ns()));
        let t0 = Instant::now();
        backoff.observe(t0, lateness.snapshot());
        for _ in 0..10 {
            lateness.record(1, 0); // 1 ns > half a 1 ns tick
        }
        assert!(backoff.observe(t0 + Duration::from_secs(10), lateness.snapshot()));
        for _ in 0..10 {
            lateness.record(0, 0);
        }
        assert!(!backoff.observe(t0 + Duration::from_secs(20), lateness.snapshot()));
        assert_eq!(BackOff::new(0).threshold_ns(), 0);
        // Exactly half an even tick is not over it; one ns more is.
        assert_eq!(BackOff::new(40_000_000).threshold_ns(), 20_000_001);
        assert_eq!(BackOff::new(33_366_667).threshold_ns(), 16_683_334);
    }

    /// A replaced Program histogram (fewer over ticks than the old one) is
    /// rebased: a genuinely late new Program halves within one window.
    #[test]
    fn the_back_off_rebases_on_a_replaced_program_histogram() {
        let tick_ns = 33_366_667;
        let old = multiview_engine::lateness::TickLateness::shared();
        let mut backoff = BackOff::new(tick_ns);
        let half = backoff.threshold_ns();
        old.watch_over_ns(half);
        let t0 = Instant::now();
        backoff.observe(t0, old.snapshot());
        for _ in 0..300 {
            old.record(20_000_000, 0);
        }
        assert!(backoff.observe(t0 + Duration::from_secs(10), old.snapshot()));
        for _ in 0..300 {
            old.record(1_000_000, 0);
        }
        assert!(!backoff.observe(t0 + Duration::from_secs(20), old.snapshot()));
        // Program replaced; the new one is late from its first tick.
        let new = multiview_engine::lateness::TickLateness::shared();
        new.watch_over_ns(half);
        backoff.rebase();
        backoff.observe(t0 + Duration::from_secs(21), new.snapshot());
        for _ in 0..30 {
            new.record(20_000_000, 0);
        }
        assert!(backoff.observe(t0 + Duration::from_secs(31), new.snapshot()));
    }

    /// Chaos (overlay builds): a routed layout with overlays on whose source
    /// dies mid-run. Its store stops publishing and ages to NO SIGNAL; the
    /// aux thread keeps publishing one baked frame per tick, the dead cell
    /// reads NO SIGNAL (from the store state compose saw), `failed` stays
    /// false; `wanted` is raised while the layout bakes. A missing store is
    /// NO SIGNAL too.
    #[cfg(feature = "overlay")]
    #[test]
    #[allow(clippy::too_many_lines, clippy::many_single_char_names)] // One chaos scenario.
    fn a_layout_with_overlays_keeps_publishing_while_a_source_dies() {
        const TICKS: u64 = 300;
        use multiview_core::layout::{Canvas, Cell, Layout};
        use multiview_core::traits::SourceState;
        let (w, h) = (640u32, 360u32);
        let color = CanvasColor::default();
        let live = Arc::new(TileStore::<Nv12Image>::with_defaults("live"));
        let dying = Arc::new(TileStore::<Nv12Image>::with_defaults("dying"));
        let (l, d) = (Arc::clone(&live), Arc::clone(&dying));
        let stores: StoreLookup = Arc::new(move |id: &str| match id {
            "live" => Some(Arc::clone(&l)),
            "dying" => Some(Arc::clone(&d)),
            _ => None,
        });
        let cell = |x: f32, source: &str| Cell {
            x,
            w: 1.0 / 3.0,
            h: 1.0,
            source: Some(source.to_owned()),
            ..Cell::default()
        };
        let body = Arc::new(crate::aux_layout::RoutedLayout {
            cell_indices: std::collections::HashMap::new(),
            feedback: None,
            sampling: multiview_config::layout_doc::RoutedSampling::Reference,
            id: "news".to_owned(),
            layout: Layout {
                name: "news".to_owned(),
                canvas: Canvas {
                    width: w,
                    height: h,
                    fps_num: 25,
                    fps_den: 1,
                },
                cells: vec![
                    cell(0.0, "live"),
                    cell(1.0 / 3.0, "dying"),
                    cell(2.0 / 3.0, "gone"),
                ],
            },
            slates: vec![multiview_config::FailoverSlate::Black; 3],
            audio: multiview_config::LayoutAudio::default(),
            overlays: multiview_config::LayoutOverlays::default(),
            revision: 0,
        });
        let feed = AuxFeed::new(PictureBus::Layout(LayoutRef::new(Arc::clone(&body))));
        let slot = Arc::clone(&feed.slot);
        let wanted = Arc::new(AtomicBool::new(false));
        let signals = crate::aux_overlays::signals_slot();
        let mut published = crate::aux_overlays::AuxOverlaySignals::default();
        published.program.insert("live".to_owned());
        signals.store(Arc::new(published));
        let (tx, rx) = aux_tick_channel();
        tx.active_flag().store(true, Ordering::Release);
        let mut handle = spawn_routing_aux(AuxInputs {
            rx,
            dropped: Arc::default(),
            feeds: Arc::new(SwapCell::from_pointee(vec![feed])),
            stores,
            preview_selection: None,
            canvas: AuxCanvas {
                width: w,
                height: h,
                color: color.output_tag(),
            },
            layout_canvas: crate::aux_layout::LayoutCanvasSpec {
                width: w,
                height: h,
                color,
                background: [16, 128, 128],
            },
            program_lateness: None,
            cadence,
            output_clock: OutputClock::new(cadence).unwrap(),
            tick_ns: 0,
            me_layouts: None,
            overlays: Some(crate::aux_overlays::AuxOverlayInputs {
                signals,
                wanted: Arc::clone(&wanted),
                wanted_sources: crate::aux_overlays::wanted_sources(),
                labels: Arc::new(|id: &str| Some(id.to_uppercase())),
                watermark: None,
                wall_clock: crate::wallclock::WallClockSource::system(),
                canvas_color: color,
                source_probes: Arc::default(),
            }),
            #[cfg(test)]
            me_publish_gate: None,
        })
        .unwrap();
        let frame = |luma: u8| {
            Nv12Image::solid((w / 3) & !1, h, luma, 128, 128, color.output_tag()).unwrap()
        };
        // 25 fps ticks: 40 ms apart. The dying source stops at tick 10; the
        // store's no-signal threshold is 10 s = 250 ticks after that.
        let tick25 = |i: u64| AuxTick {
            index: i,
            pts: MediaTime::from_nanos(i64::try_from(i).unwrap() * 40_000_000),
        };
        for i in 0..TICKS {
            live.publish(frame(200), tick25(i).pts);
            if i < 10 {
                dying.publish(frame(60), tick25(i).pts);
            }
            tx.offer(tick25(i));
            // Deliver every tick (count-based: no frame may be skipped).
            assert!(
                wait_for(|| slot.composed.load(Ordering::Relaxed) == i + 1),
                "tick {i} published"
            );
        }
        assert!(
            wanted.load(Ordering::Relaxed),
            "a baking layout wants signals"
        );
        assert!(!handle.failed.load(Ordering::Acquire));
        let last = slot.latest.load().unwrap();
        assert_eq!(last.tick, TICKS - 1);
        // The dead cell (middle third) shows its black slate under the chip;
        // the live cell keeps its picture. Sample below the top chip band and
        // above the bottom label band, left of the meter column.
        let (wu, x_mid, x_live) = (
            usize::try_from(w).unwrap(),
            usize::try_from(w / 2).unwrap(),
            40,
        );
        let row = usize::try_from(h / 2).unwrap();
        let y = last.frame.y_plane();
        assert!(y[row * wu + x_live] > 150, "live cell keeps its picture");
        assert!(y[row * wu + x_mid] < 40, "dead cell shows its black slate");

        // The cell states the bake read, by store state (re-derived the same
        // way the aux compose reads them).
        assert_eq!(
            dying.read_at(tick25(TICKS - 1).pts).state(),
            SourceState::NoSignal
        );
        assert_eq!(
            live.read_at(tick25(TICKS - 1).pts).state(),
            SourceState::Live
        );
        drop(tx);
        join_ended(&mut handle);
        assert!(handle.failed.load(Ordering::Acquire));
    }

    /// Spawn the aux thread over `feeds` at 1920x1080 with overlays wired
    /// (signals published once), on the `aux_overlays` test fixtures.
    #[cfg(feature = "overlay")]
    fn spawn_baking(
        feeds: Vec<AuxFeed>,
        stores: StoreLookup,
        wall_clock: crate::wallclock::WallClockSource,
    ) -> (multiview_engine::AuxTickSender, RoutingAuxHandle) {
        use crate::aux_overlays::tests as fx;
        let signals = crate::aux_overlays::signals_slot();
        signals.store(Arc::new(fx::signals()));
        let (tx, rx) = aux_tick_channel();
        tx.active_flag().store(true, Ordering::Release);
        let handle = spawn_routing_aux(AuxInputs {
            rx,
            dropped: Arc::default(),
            feeds: Arc::new(SwapCell::from_pointee(feeds)),
            stores,
            preview_selection: None,
            canvas: canvas(),
            layout_canvas: fx::spec(1920, 1080),
            program_lateness: None,
            cadence,
            output_clock: OutputClock::new(cadence).unwrap(),
            tick_ns: 0,
            me_layouts: None,
            overlays: Some(crate::aux_overlays::AuxOverlayInputs {
                signals,
                wanted: Arc::new(AtomicBool::new(false)),
                wanted_sources: crate::aux_overlays::wanted_sources(),
                labels: fx::labels(),
                watermark: None,
                wall_clock,
                canvas_color: CanvasColor::default(),
                source_probes: Arc::default(),
            }),
            #[cfg(test)]
            me_publish_gate: None,
        })
        .unwrap();
        (tx, handle)
    }

    /// Two `NewsOne` layouts (ids `news-0`, `news-1`) with every default layer.
    #[cfg(feature = "overlay")]
    fn two_layout_feeds() -> Vec<AuxFeed> {
        (0..2)
            .map(|i| {
                let mut body = Arc::unwrap_or_clone(crate::aux_overlays::tests::newsone(
                    multiview_config::LayoutOverlays::default(),
                    1920,
                    1080,
                ));
                body.id = format!("news-{i}");
                AuxFeed::new(PictureBus::Layout(LayoutRef::new(Arc::new(body))))
            })
            .collect()
    }

    #[cfg(feature = "overlay")]
    #[test]
    fn clean_first_sibling_supplies_one_render_to_a_flags_bake() {
        use crate::aux_overlays::tests as fx;
        let (stores, _keep) = fx::stores(&[], 1920, 1080);
        let feed = |id: &str, layers| {
            let mut body = fx::newsone(layers, 1920, 1080);
            Arc::make_mut(&mut body).id = id.into();
            AuxFeed::new(PictureBus::Layout(LayoutRef::new(body)))
        };
        let clean = feed("clean", multiview_config::LayoutOverlays::none());
        let flagged = feed(
            "flags",
            multiview_config::LayoutOverlays {
                flags: true,
                tally: true,
                ..multiview_config::LayoutOverlays::none()
            },
        );
        let (tx, handle) = spawn_baking(
            vec![clean.clone(), flagged.clone()],
            stores,
            crate::wallclock::WallClockSource::system(),
        );
        for i in 0..3 {
            tx.offer(tick(i));
            assert!(wait_for(|| flagged
                .slot
                .latest
                .load()
                .is_some_and(|f| f.tick == i)));
            let work = flagged.slot.work().unwrap();
            assert_eq!(work.reused, i + 1);
            assert_eq!(work.baked, i + 1);
            assert_ne!(
                clean.slot.latest.load().unwrap().frame.y_plane(),
                flagged.slot.latest.load().unwrap().frame.y_plane()
            );
        }
        assert!(!handle.failed.load(Ordering::Acquire));
    }

    /// Parallel bakes (overlay builds): two routed layouts with overlays,
    /// baked on the aux thread and one scoped thread, each get exactly one
    /// baked frame per tick over N ticks, at that tick; `failed` stays false.
    #[cfg(feature = "overlay")]
    #[test]
    fn two_baking_layouts_each_get_one_frame_per_tick() {
        const TICKS: u64 = 12;
        let (stores, _keep) = crate::aux_overlays::tests::stores(&[], 1920, 1080);
        let feeds = two_layout_feeds();
        let slots: Vec<_> = feeds.iter().map(|f| Arc::clone(&f.slot)).collect();
        let (tx, handle) = spawn_baking(feeds, stores, crate::wallclock::WallClockSource::system());
        for i in 0..TICKS {
            tx.offer(tick(i));
            assert!(
                wait_for(|| slots
                    .iter()
                    .all(|s| s.composed.load(Ordering::Relaxed) == i + 1)),
                "tick {i}: both layouts published"
            );
            for slot in &slots {
                let frame = slot.latest.load().unwrap();
                assert_eq!(frame.tick, i);
                assert_eq!((frame.frame.width(), frame.frame.height()), (1920, 1080));
            }
        }
        assert!(!handle.failed.load(Ordering::Acquire));
        for slot in &slots {
            assert_eq!(
                slot.composed.load(Ordering::Relaxed),
                TICKS,
                "exactly one per tick"
            );
        }
    }

    /// A wall clock that panics when read on a scoped bake thread (the test
    /// seam for a panicking parallel bake); fine on the aux thread itself.
    #[cfg(feature = "overlay")]
    struct PanicOnBakeThread;

    #[cfg(feature = "overlay")]
    impl crate::wallclock::WallClock for PanicOnBakeThread {
        fn unix_seconds(&self) -> i64 {
            assert_ne!(
                std::thread::current().name(),
                Some(BAKE_THREAD_NAME),
                "injected scoped-bake panic"
            );
            0
        }

        fn reference(&self) -> multiview_overlay::clock::TimeRef {
            multiview_overlay::clock::TimeRef::new(
                multiview_overlay::clock::RefSource::System,
                multiview_overlay::clock::RefStatus::Locked,
            )
        }
    }

    /// §4.4 with parallel bakes: a panic inside a scoped bake thread
    /// propagates out of the scope, so `run`'s `catch_unwind` raises `failed`
    /// and the thread ends (routed feeds then fall back to Program).
    #[cfg(feature = "overlay")]
    #[test]
    fn a_panicking_scoped_bake_raises_failed() {
        let (stores, _keep) = crate::aux_overlays::tests::stores(&[], 1920, 1080);
        let feeds = two_layout_feeds();
        let clock = crate::wallclock::WallClockSource::new(Arc::new(PanicOnBakeThread));
        let (tx, mut handle) = spawn_baking(feeds, stores, clock);
        tx.offer(tick(0));
        join_ended(&mut handle);
        assert!(handle.failed.load(Ordering::Acquire));
    }

    /// A single baking layout never spawns: its bake runs on the aux thread
    /// (the same panicking clock is harmless there).
    #[cfg(feature = "overlay")]
    #[test]
    fn a_single_baking_layout_bakes_on_the_aux_thread() {
        let (stores, _keep) = crate::aux_overlays::tests::stores(&[], 1920, 1080);
        let mut feeds = two_layout_feeds();
        feeds.truncate(1);
        let slot = Arc::clone(&feeds[0].slot);
        let clock = crate::wallclock::WallClockSource::new(Arc::new(PanicOnBakeThread));
        let (tx, handle) = spawn_baking(feeds, stores, clock);
        for i in 0..3 {
            tx.offer(tick(i));
            assert!(wait_for(|| slot.composed.load(Ordering::Relaxed) == i + 1));
        }
        assert!(
            !handle.failed.load(Ordering::Acquire),
            "no scoped thread ran"
        );
    }

    /// M/E layout sources with overlays wired: the aux thread over no routed
    /// feed and the M/E set `set`, at 1920x1080 on the `aux_overlays`
    /// fixtures. Returns the overlay inputs too (for `wanted`).
    #[cfg(feature = "overlay")]
    fn spawn_me_baking(
        set: &MeLayoutComposeSet,
        stores: StoreLookup,
    ) -> (
        multiview_engine::AuxTickSender,
        RoutingAuxHandle,
        crate::aux_overlays::AuxOverlayInputs,
    ) {
        use crate::aux_overlays::tests as fx;
        let signals = crate::aux_overlays::signals_slot();
        signals.store(Arc::new(fx::signals()));
        let overlays = crate::aux_overlays::AuxOverlayInputs {
            signals,
            wanted: Arc::new(AtomicBool::new(false)),
            wanted_sources: crate::aux_overlays::wanted_sources(),
            labels: fx::labels(),
            watermark: None,
            wall_clock: crate::wallclock::WallClockSource::system(),
            canvas_color: CanvasColor::default(),
            source_probes: Arc::default(),
        };
        let (tx, rx) = aux_tick_channel();
        tx.me_layout_flag().store(true, Ordering::Release);
        let mut inputs = me_inputs(rx, Vec::new(), stores, None, set);
        inputs.layout_canvas = fx::spec(1920, 1080);
        inputs.overlays = Some(overlays.clone());
        let handle = spawn_routing_aux(inputs).unwrap();
        (tx, handle, overlays)
    }

    /// A `NewsOne` M/E layout source `layout:<id>` with `overlays`.
    #[cfg(feature = "overlay")]
    fn me_newsone(id: &str, overlays: multiview_config::LayoutOverlays) -> MeLayoutCompose {
        let mut body =
            Arc::unwrap_or_clone(crate::aux_overlays::tests::newsone(overlays, 1920, 1080));
        body.id = id.to_owned();
        let key: Arc<str> = Arc::from(format!("layout:{id}"));
        MeLayoutCompose {
            store: Arc::new(TileStore::<Nv12Image>::with_defaults(Arc::clone(&key))),
            key,
            body: Arc::new(body),
        }
    }

    /// The clean compose of `body` at `pts` from `stores` (what an M/E
    /// layout without overlays publishes).
    #[cfg(feature = "overlay")]
    fn clean_compose(
        body: &Arc<crate::aux_layout::RoutedLayout>,
        stores: &StoreLookup,
        pts: MediaTime,
    ) -> Vec<u8> {
        let mut canvas = crate::aux_layout::LayoutCanvas::new(
            Arc::clone(body),
            crate::aux_overlays::tests::spec(1920, 1080),
        )
        .unwrap();
        canvas.compose(stores, pts).unwrap().y_plane().to_vec()
    }

    /// LEAD-NOTE (overlay builds): an M/E layout source carries the same
    /// overlay bake as a routed layout. With its layers on, the picture
    /// published into its `layout:<id>` store at `OutputClock::pts_at(T + 1)` carries the
    /// per-cell chrome (it differs from the clean compose); with every layer
    /// off the store gets exactly the clean compose, as before.
    #[cfg(feature = "overlay")]
    #[test]
    fn an_me_layout_with_overlays_publishes_its_baked_picture() {
        let (stores, _keep) = crate::aux_overlays::tests::stores(&[], 1920, 1080);
        let baked = me_newsone("news", multiview_config::LayoutOverlays::default());
        let clean = me_newsone("plain", multiview_config::LayoutOverlays::none());
        let (baked_store, clean_store) = (Arc::clone(&baked.store), Arc::clone(&clean.store));
        let (baked_body, clean_body) = (Arc::clone(&baked.body), Arc::clone(&clean.body));
        let set: MeLayoutComposeSet = Arc::new(SwapCell::from_pointee(vec![baked, clean]));
        let lookup = with_me_layouts(Arc::clone(&stores), Some(Arc::clone(&set)));
        let (tx, handle, overlays) = spawn_me_baking(&set, Arc::clone(&stores));
        for i in 0..3 {
            tx.offer(tick(i));
            let next = OutputClock::new(Rational::new(30_000, 1001))
                .unwrap()
                .pts_at(i + 1);
            assert!(
                wait_for(|| baked_store.read_at(next).frame().is_some()
                    && clean_store.read_at(next).frame().is_some()
                    && baked_store.sequence() == i + 1
                    && clean_store.sequence() == i + 1),
                "tick {i}: both M/E layouts published"
            );
        }
        assert!(!handle.failed.load(Ordering::Acquire));
        let pts = OutputClock::new(Rational::new(30_000, 1001))
            .unwrap()
            .pts_at(3);
        assert!(baked_store.state_at(pts).is_live());
        let expected_baked = clean_compose(&baked_body, &lookup, pts);
        let got_baked = baked_store.read_at(pts).frame().unwrap().y_plane().to_vec();
        assert_ne!(
            got_baked, expected_baked,
            "the overlay chrome is baked into the M/E layout's picture"
        );
        let expected_clean = clean_compose(&clean_body, &lookup, pts);
        let got_clean = clean_store.read_at(pts).frame().unwrap().y_plane().to_vec();
        assert_eq!(
            got_clean, expected_clean,
            "overlays off: exactly the clean compose"
        );
        assert!(
            overlays.wanted.load(Ordering::Relaxed),
            "a baking M/E layout wants signals"
        );
    }

    /// The baking M/E layout's bound sources are in `wanted_sources` (the
    /// bake consumer publishes their meters/faults/tally); unregistered, the
    /// set empties and `wanted` drops.
    #[cfg(feature = "overlay")]
    #[test]
    fn an_me_layout_bake_wants_its_sources_until_unregistered() {
        let (stores, _keep) = crate::aux_overlays::tests::stores(&[], 1920, 1080);
        let entry = me_newsone("news", multiview_config::LayoutOverlays::default());
        let store = Arc::clone(&entry.store);
        let set: MeLayoutComposeSet = Arc::new(SwapCell::from_pointee(vec![entry]));
        let (tx, handle, overlays) = spawn_me_baking(&set, stores);
        tx.offer(tick(0));
        assert!(wait_for(
            || store.sequence() == 1 && overlays.wanted_sources.load().len() == 10
        ));
        let wanted = overlays.wanted_sources.load();
        for i in 0..9 {
            assert!(wanted.contains(&format!("s{i}")), "s{i} is wanted");
        }
        assert!(
            wanted.contains("layout:news"),
            "the M/E key is wanted (its Program tally)"
        );
        assert!(overlays.wanted.load(Ordering::Relaxed));
        // Unregistered: nothing bakes, nothing is wanted.
        set.store(Arc::new(Vec::new()));
        tx.offer(tick(1));
        assert!(wait_for(|| overlays.wanted_sources.load().is_empty()
            && !overlays.wanted.load(Ordering::Relaxed)));
        assert_eq!(store.sequence(), 1, "a removed key is not fed");
        assert!(!handle.failed.load(Ordering::Acquire));
    }

    /// Bake `body` once at t=0 with the aux thread's tally over `me` and
    /// return each tile's tally by source id.
    #[cfg(feature = "overlay")]
    fn tallies(
        body: &Arc<crate::aux_layout::RoutedLayout>,
        program: &[&str],
        preview: Option<&str>,
        me: &MeBound,
    ) -> HashMap<String, crate::overlays::TileTally> {
        use crate::aux_overlays::tests as fx;
        let (stores, _keep) = fx::stores(&[], 1920, 1080);
        let mut canvas =
            crate::aux_layout::LayoutCanvas::new(Arc::clone(body), fx::spec(1920, 1080)).unwrap();
        let inputs = crate::aux_overlays::AuxOverlayInputs {
            signals: crate::aux_overlays::signals_slot(),
            wanted: Arc::new(AtomicBool::new(false)),
            wanted_sources: crate::aux_overlays::wanted_sources(),
            labels: fx::labels(),
            watermark: None,
            wall_clock: crate::wallclock::WallClockSource::system(),
            canvas_color: CanvasColor::default(),
            source_probes: Arc::default(),
        };
        let mut bake = crate::aux_overlays::LayoutOverlayBake::new(body, &inputs).unwrap();
        let pts = MediaTime::from_nanos(0);
        let picture = canvas.compose(&stores, pts).unwrap();
        let signals = crate::aux_overlays::AuxOverlaySignals {
            program: program.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        };
        let tally = MeTally {
            signals: &signals,
            preview,
            me,
        };
        let _ = bake.bake_with_tally(
            &picture,
            pts,
            canvas.cell_states(),
            canvas.cell_frames(),
            &signals,
            &tally,
        );
        bake.last_dynamics()
            .iter()
            .map(|(id, d)| (id.clone(), d.tally))
            .collect()
    }

    /// M/E key `layout:wall` binding `sources`.
    #[cfg(feature = "overlay")]
    fn wall_binding(sources: &[&str]) -> MeBound {
        vec![(
            Arc::from("layout:wall"),
            sources.iter().map(|s| (*s).to_owned()).collect(),
        )]
    }

    /// Review M1: a source inside an M/E layout source on PGM is on Program
    /// (red), on PVW on Preview (green), in every bake — a routed layout or
    /// another M/E layout showing it too; a direct selection still works and
    /// a source the layout does not bind stays off.
    #[cfg(feature = "overlay")]
    #[test]
    fn a_source_inside_a_layout_on_a_bus_carries_that_bus_tally() {
        use crate::overlays::TileTally;
        let body = crate::aux_overlays::tests::newsone(
            multiview_config::LayoutOverlays::default(),
            1920,
            1080,
        );
        // `layout:wall` binds s0 and s1 (this bake is another layout showing them).
        let me = wall_binding(&["s0", "s1"]);
        let on_pgm = tallies(&body, &["layout:wall"], None, &me);
        assert_eq!(on_pgm["s0"], TileTally::Program);
        assert_eq!(on_pgm["s1"], TileTally::Program);
        assert_eq!(on_pgm["s2"], TileTally::Off, "not bound by the layout");
        let on_pvw = tallies(&body, &[], Some("layout:wall"), &me);
        assert_eq!(on_pvw["s0"], TileTally::Preview);
        assert_eq!(on_pvw["s2"], TileTally::Off);
        // Program wins over Preview for the same source.
        let both = tallies(&body, &["layout:wall"], Some("s0"), &me);
        assert_eq!(both["s0"], TileTally::Program);
        // Direct selections, unchanged.
        let direct = tallies(&body, &["s3"], Some("s4"), &me);
        assert_eq!(direct["s3"], TileTally::Program);
        assert_eq!(direct["s4"], TileTally::Preview);
        assert_eq!(direct["s0"], TileTally::Off, "the layout is on no bus");
    }

    /// Review M2: the wanted set fits every routed and M/E bake at full
    /// cells plus the M/E keys, and duplicates never consume the cap.
    #[cfg(feature = "overlay")]
    #[test]
    fn the_wanted_set_fits_routed_and_me_bakes_and_dedupes_before_the_cap() {
        use crate::aux_overlays::{MAX_BAKED_CELLS, MAX_WANTED_SOURCES};
        use multiview_engine::switcher_layouts::MAX_ME_LAYOUT_SOURCES;
        let bakes = MAX_PARALLEL_BAKES + MAX_ME_LAYOUT_SOURCES;
        let ids: Vec<Vec<String>> = (0..bakes)
            .map(|b| (0..MAX_BAKED_CELLS).map(|c| format!("b{b}c{c}")).collect())
            .collect();
        let keys: Vec<String> = (0..MAX_ME_LAYOUT_SOURCES)
            .map(|i| format!("layout:l{i}"))
            .collect();
        let set = wanted_set(
            keys.iter().map(String::as_str),
            ids.iter().map(|b| b.iter().map(String::as_str)),
        );
        assert_eq!(set.len(), bakes * MAX_BAKED_CELLS + MAX_ME_LAYOUT_SOURCES);
        assert_eq!(set.len(), MAX_WANTED_SOURCES, "the bound is exact");
        assert!(keys.iter().all(|k| set.contains(k)));
        assert!(ids.iter().flatten().all(|id| set.contains(id)));
        // Every bake binding the same source first: duplicates do not
        // consume the cap, so the distinct ids after them still fit.
        let dup: Vec<Vec<String>> = (0..bakes)
            .map(|b| {
                std::iter::repeat_n("shared".to_owned(), MAX_BAKED_CELLS / 2)
                    .chain((0..MAX_BAKED_CELLS / 2).map(|c| format!("b{b}c{c}")))
                    .collect()
            })
            .collect();
        let set = wanted_set(
            std::iter::empty(),
            dup.iter().map(|b| b.iter().map(String::as_str)),
        );
        assert_eq!(set.len(), 1 + bakes * MAX_BAKED_CELLS / 2);
        // A bake beyond the per-bake cell bound is truncated per bake.
        let big: Vec<String> = (0..MAX_BAKED_CELLS * 2).map(|c| format!("x{c}")).collect();
        let set = wanted_set(
            std::iter::empty(),
            std::iter::once(big.iter().map(String::as_str)),
        );
        assert_eq!(set.len(), MAX_BAKED_CELLS);
    }

    /// Cost (no timing assert): two 1+8 `NewsOne` layouts at 1920x1080 with
    /// every default layer, through the real aux thread with parallel bakes —
    /// the wall time from offering a tick to both layouts being published.
    /// Run with `--nocapture`.
    #[cfg(feature = "overlay")]
    #[test]
    fn measure_two_layout_aux_tick_wall_time() {
        const TICKS: u64 = 21;
        let (stores, _keep) = crate::aux_overlays::tests::stores(&[], 1920, 1080);
        let feeds = two_layout_feeds();
        let slots: Vec<_> = feeds.iter().map(|f| Arc::clone(&f.slot)).collect();
        let (tx, handle) = spawn_baking(feeds, stores, crate::wallclock::WallClockSource::system());
        let mut total = Duration::ZERO;
        let mut worst = Duration::ZERO;
        for i in 0..TICKS {
            let started = Instant::now();
            tx.offer(tick(i));
            // Bounded, yielding wait: a wedged or failed aux thread ends the
            // measurement with its counters instead of hanging the suite.
            let deadline = started + Duration::from_secs(30);
            while !slots
                .iter()
                .all(|s| s.composed.load(Ordering::Relaxed) == i + 1)
            {
                let counts: Vec<u64> = slots
                    .iter()
                    .map(|s| s.composed.load(Ordering::Relaxed))
                    .collect();
                assert!(
                    !handle.failed.load(Ordering::Acquire),
                    "tick {i}: the aux thread failed (composed {counts:?})"
                );
                assert!(
                    Instant::now() < deadline,
                    "tick {i}: timed out waiting for both layouts (composed {counts:?}, \
                     failed {})",
                    handle.failed.load(Ordering::Acquire)
                );
                std::thread::yield_now();
            }
            let elapsed = started.elapsed();
            if i > 0 {
                // The first tick builds the canvases and warms the atlases.
                total += elapsed;
                worst = worst.max(elapsed);
            }
        }
        println!(
            "aux tick, 2 x 1920x1080 NewsOne 1+8 layouts with overlays (parallel bakes): \
             {:.2} ms/tick mean, {:.2} ms worst over {} ticks",
            total.as_secs_f64() * 1000.0 / 20.0,
            worst.as_secs_f64() * 1000.0,
            TICKS - 1,
        );
    }
}
