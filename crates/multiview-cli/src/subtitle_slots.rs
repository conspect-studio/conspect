//! Subtitle slots on outputs (slice F #345, ADR-0110 §12.3): the off-clock
//! cue sampler that fills an HLS output's `WebVTT` renditions.
//!
//! Each subtitle slot of a running HLS output is patched to a source through
//! a per-output **route table** ([`SubtitleRoutes`], one lock-free
//! `SwapCell` load per tick; initialised from the slot's configured `source`,
//! re-pointed live by the patch API in part F2). Once per output tick, on the
//! **bake consumer** (never the output clock: invariant #1), every slot asks a
//! resolver for the source's active caption lines at the picture the
//! compositor selects for that tick, and [`SubtitleSlotSampler`] turns the
//! per-tick samples into cue *changes* on the output timeline
//! (`MediaTime::from_tick`): an **open** cue when text appears and the
//! **closed** cue when it changes or disappears. Cues go to the sink over the
//! bounded [`SubtitleFeed`] (`try_send`, never blocks: invariant #10).
//!
//! **Bounded text before retention (ABU-1/INV-1).** The resolver projects the
//! active cue through [`bound_cue_lines`] while *borrowing* it from the cue
//! store's snapshot ([`text_cue_lines`]): bitmap cues are skipped without a
//! copy and text is cut to 4 lines / 512 bytes in fresh, exact-size
//! allocations, so the sampler only ever retains, compares, clones and
//! enqueues bounded text, whatever the source sends.
//!
//! **No lost close (MED-1/INV-2).** A cue change the full feed refuses is kept
//! in a small per-slot pending queue and retried (non-blocking `try_offer`) on
//! every later tick until accepted, so a close is never lost to a transient
//! overload, even when silence follows. The queue is bounded
//! ([`MAX_PENDING_PER_SLOT`]): an open cue superseded by its own close is
//! dropped (the close carries it), then the oldest closed cue whose open never
//! reached the sink (counted as a feed drop); the close of a cue the sink
//! holds open is never dropped.
//!
//! A re-point ([`repoint`], part F2) replaces the whole table (RCU) and never
//! waits on the sampler. It lands on one tick, the first SAMPLED tick that
//! reads the new route (the bake consumer may shed ticks, so not
//! necessarily the next tick index): that tick
//! closes the old source's cue and may open the new source's
//! cue at the same tick.
//!
//! Pure Rust: the resolver (frame-store latch + caption cue store) is
//! supplied by the pipeline, so this module builds in every configuration.

use std::collections::VecDeque;
use std::sync::Arc;

use multiview_core::{
    presentation::PresentationWindow,
    time::{MediaTime, Rational},
};
use multiview_ffmpeg::caption::CaptionCue;
use multiview_framestore::{tile::SourceFrameTime, SwapCell};
use multiview_input::caption_store::CaptionCueStore;
use multiview_output::hls::{bound_cue_lines, BoundedLines, SubtitleCue, SubtitleFeed};

/// Most unsent cue changes a slot keeps for retry.
pub const MAX_PENDING_PER_SLOT: usize = 4;

/// One output's subtitle route table: slot index → patched source id
/// (`None` = unpatched). Replaced whole (RCU) by a re-patch.
pub type SubtitleRoutes = Arc<SwapCell<Arc<[Option<String>]>>>;

/// A route table initialised from the configured slot sources.
#[must_use]
pub fn subtitle_routes(sources: Vec<Option<String>>) -> SubtitleRoutes {
    Arc::new(SwapCell::new(Arc::from(sources)))
}

/// Re-point slots of `routes` (part F2): a copy of the current table with
/// each `(slot, source)` applied, stored whole (wait-free for the sampler,
/// which reads either the old or the new table, never a mix). `Err(slot)`
/// for a slot the table does not have; nothing is stored then. Concurrent
/// re-points of ONE table must be serialized by the caller (the adapter
/// holds a control-plane mutex; the sampler never takes it).
///
/// # Errors
/// The first slot beyond the table.
pub fn repoint(routes: &SubtitleRoutes, slots: &[(usize, Option<String>)]) -> Result<(), usize> {
    let mut next: Vec<Option<String>> = routes.load().to_vec();
    for (slot, source) in slots {
        let entry = next.get_mut(*slot).ok_or(*slot)?;
        entry.clone_from(source);
    }
    routes.store(Arc::from(next));
    Ok(())
}

/// The resolver the pipeline supplies: the active caption lines of source
/// `id` at output instant `now` (the picture the compositor latches for that
/// tick), already bounded ([`bound_cue_lines`]), or `None` (no caption store,
/// no selected picture, no active text cue).
pub type CueResolver = Box<dyn FnMut(&str, MediaTime) -> Option<BoundedLines> + Send>;

// A replacement store may reuse the same numeric generation. A weak identity
// prevents address reuse without keeping the old caption window alive.
#[derive(Debug, Clone)]
struct CueEpoch {
    store: std::sync::Weak<CaptionCueStore<CaptionCue>>,
    generation: u64,
}

impl PartialEq for CueEpoch {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation && self.store.ptr_eq(&other.store)
    }
}
impl Eq for CueEpoch {}

pub(crate) struct CueSample {
    pub(crate) lines: BoundedLines,
    epoch: Option<CueEpoch>,
}

impl From<BoundedLines> for CueSample {
    fn from(lines: BoundedLines) -> Self {
        Self { lines, epoch: None }
    }
}

pub(crate) type SampleResolver =
    Box<dyn FnMut(&str, MediaTime, Option<SourceFrameTime>) -> Option<CueSample> + Send>;

#[cfg(all(feature = "ffmpeg", feature = "overlay"))]
impl CueSample {
    pub(crate) fn projected(
        store: &Arc<CaptionCueStore<CaptionCue>>,
        generation: u64,
        lines: BoundedLines,
    ) -> Self {
        Self {
            lines,
            epoch: Some(CueEpoch {
                store: Arc::downgrade(store),
                generation,
            }),
        }
    }
}

#[cfg(any(all(feature = "ffmpeg", feature = "overlay"), test))]
pub(crate) fn text_cue_sample(
    store: &Arc<CaptionCueStore<CaptionCue>>,
    pts: MediaTime,
    generation: u64,
) -> Option<CueSample> {
    Some(CueSample {
        lines: text_cue_lines(store, pts, generation)?,
        epoch: Some(CueEpoch {
            store: Arc::downgrade(store),
            generation,
        }),
    })
}

/// The bounded text of the cue `store` holds for `generation` at `pts`,
/// projected while borrowing it from the store's snapshot: a bitmap cue (or
/// no cue) is `None` without copying its pixels, and only the bounded text
/// prefix of a text cue is copied (never the whole cue).
#[must_use]
pub fn text_cue_lines(
    store: &CaptionCueStore<CaptionCue>,
    pts: MediaTime,
    generation: u64,
) -> Option<BoundedLines> {
    store
        .with_active_at_generation(pts, generation, |cue| match cue {
            CaptionCue::Text { text, .. } => Some(bound_cue_lines(&text.lines)),
            _ => None,
        })
        .flatten()
        .filter(|lines| !lines.is_empty())
}

/// The cue currently shown on one slot.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shown {
    source: String,
    epoch: Option<CueEpoch>,
    lines: Vec<String>,
    start: MediaTime,
}

/// Turns one slot's per-tick samples into cue changes.
#[derive(Debug, Clone)]
pub struct SubtitleSlotSampler {
    slot: u8,
    shown: Option<Shown>,
}

impl SubtitleSlotSampler {
    /// A sampler for subtitle slot `slot`, showing nothing.
    #[must_use]
    pub const fn new(slot: u8) -> Self {
        Self { slot, shown: None }
    }

    /// Feed the sample of one tick at output instant `now`: the slot's
    /// current source (`None` = unpatched) and that source's active lines
    /// (bounded, so the state this keeps is bounded). Returns the cue changes
    /// in order: the closed previous cue (`start .. now`) when the text or the
    /// source changed, then the newly opened cue (`now ..`
    /// [`SubtitleCue::OPEN_END`]). Unchanged ⇒ nothing.
    pub fn sample(
        &mut self,
        now: MediaTime,
        source: Option<&str>,
        lines: Option<BoundedLines>,
    ) -> Vec<SubtitleCue> {
        self.sample_lines(
            now,
            source,
            lines.map(|l| std::borrow::Cow::Owned(l.into_lines())),
            None,
        )
    }

    fn sample_lines(
        &mut self,
        now: MediaTime,
        source: Option<&str>,
        lines: Option<std::borrow::Cow<'_, [String]>>,
        epoch: Option<&CueEpoch>,
    ) -> Vec<SubtitleCue> {
        let next = match (source, lines) {
            (Some(source), Some(lines)) if !lines.is_empty() => Some((source, lines)),
            _ => None,
        };
        let unchanged = match (&self.shown, &next) {
            (Some(shown), Some((source, lines))) => {
                shown.source == *source
                    && shown.epoch.as_ref() == epoch
                    && shown.lines == lines.as_ref()
            }
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(2);
        if let Some(shown) = self.shown.take() {
            if now > shown.start {
                out.push(SubtitleCue {
                    slot: self.slot,
                    start: shown.start,
                    end: now,
                    lines: shown.lines,
                });
            }
        }
        if let Some((source, lines)) = next {
            let lines = lines.into_owned();
            out.push(SubtitleCue {
                slot: self.slot,
                start: now,
                end: SubtitleCue::OPEN_END,
                lines: lines.clone(),
            });
            self.shown = Some(Shown {
                source: source.to_owned(),
                epoch: epoch.cloned(),
                lines,
                start: now,
            });
        }
        out
    }
}

/// One slot's unsent cue changes, retried on later ticks (MED-1/INV-2).
#[derive(Debug, Default)]
struct Pending {
    cues: VecDeque<SubtitleCue>,
    /// Start of the open cue the sink holds (delivered, its close not yet).
    delivered_open: Option<MediaTime>,
}

impl Pending {
    /// Queue `cue` behind the unsent ones, keeping at most
    /// [`MAX_PENDING_PER_SLOT`].
    fn push(&mut self, cue: SubtitleCue, feed: &SubtitleFeed) {
        if !cue.is_open() {
            // An unsent open cue superseded by its own close: the close
            // carries it.
            self.cues.retain(|c| !(c.is_open() && c.start == cue.start));
        }
        self.cues.push_back(cue);
        while self.cues.len() > MAX_PENDING_PER_SLOT {
            let protected = self.delivered_open;
            let victim = self
                .cues
                .iter()
                .position(|c| !c.is_open() && Some(c.start) != protected)
                .or_else(|| self.cues.iter().position(|c| Some(c.start) != protected));
            let Some(i) = victim else { break };
            self.cues.remove(i);
            feed.note_dropped();
        }
    }

    /// Offer the unsent cues in order until the feed refuses one (kept for
    /// the next tick). Never blocks.
    fn flush(&mut self, feed: &SubtitleFeed) -> bool {
        let before = self.cues.len();
        while let Some(cue) = self.cues.pop_front() {
            let (start, open) = (cue.start, cue.is_open());
            match feed.try_offer(cue) {
                Ok(()) => {
                    if open {
                        self.delivered_open = Some(start);
                    } else if self.delivered_open == Some(start) {
                        self.delivered_open = None;
                    }
                }
                Err(cue) => {
                    self.cues.push_front(cue);
                    break;
                }
            }
        }
        self.cues.len() < before
    }
}

// A table may feed more than one consumer. Latch each distinct table exactly
// once before resolving any media, including when the resolver races a patch.
struct RouteSnapshot {
    routes: SubtitleRoutes,
    current: Arc<[Option<String>]>,
}

/// Dense fan-out indices are rebuilt on route changes only, on the bake
/// consumer. Neither source names nor cue lines are copied for lookup per tick.
#[derive(Default)]
struct CuePlan {
    tables: Vec<RouteSnapshot>,
    sources: Vec<String>,
    samples: Vec<Option<CueSample>>,
}

impl CuePlan {
    fn new(outputs: &mut [SubtitleOutputSampler]) -> Self {
        let mut plan = Self::default();
        for output in outputs.iter_mut() {
            output.table = plan
                .tables
                .iter()
                .position(|t| Arc::ptr_eq(&t.routes, &output.routes))
                .unwrap_or_else(|| {
                    let index = plan.tables.len();
                    plan.tables.push(RouteSnapshot {
                        routes: Arc::clone(&output.routes),
                        current: output.routes.load(),
                    });
                    index
                });
        }
        plan.bind(outputs);
        plan
    }

    fn bind(&mut self, outputs: &mut [SubtitleOutputSampler]) {
        self.sources.clear();
        let mut indices = std::collections::HashMap::new();
        for output in outputs {
            output.bindings.clear();
            let Some(table) = self.tables.get(output.table) else {
                continue;
            };
            for route in table.current.iter().take(output.slots.len()) {
                let index = route.as_deref().map(|id| {
                    *indices.entry(id).or_insert_with(|| {
                        let next = self.sources.len();
                        self.sources.push(id.to_owned());
                        next
                    })
                });
                output.bindings.push(index);
            }
        }
        self.samples.reserve(self.sources.len());
    }

    fn observe(
        &mut self,
        outputs: &mut [SubtitleOutputSampler],
        now: MediaTime,
        resolve: &mut dyn FnMut(&str, MediaTime) -> Option<CueSample>,
    ) {
        let mut changed = false;
        for table in &mut self.tables {
            let current = table.routes.load();
            if !Arc::ptr_eq(&current, &table.current) {
                table.current = current;
                changed = true;
            }
        }
        if changed {
            self.bind(outputs);
        }
        self.samples
            .extend(self.sources.iter().map(|id| resolve(id, now)));
    }
}

/// One HLS output's subtitle slots: its route table, its cue feed and a
/// sampler (plus its unsent changes) per slot.
pub struct SubtitleOutputSampler {
    routes: SubtitleRoutes,
    // Only used outside a run. A run owns one shared plan instead.
    standalone: Option<Box<CuePlan>>,
    table: usize,
    bindings: Vec<Option<usize>>,
    feed: SubtitleFeed,
    slots: Vec<(SubtitleSlotSampler, Pending)>,
    // Rotate on service, not time: a periodic drain can alias tick indices.
    retry_from: usize,
}

impl SubtitleOutputSampler {
    /// A sampler for `slot_count` slots routed by `routes`, feeding `feed`.
    #[must_use]
    pub fn new(routes: SubtitleRoutes, feed: SubtitleFeed, slot_count: usize) -> Self {
        let slots = (0..slot_count)
            .filter_map(|i| u8::try_from(i).ok())
            .map(|slot| (SubtitleSlotSampler::new(slot), Pending::default()))
            .collect();
        Self {
            routes,
            standalone: None,
            table: 0,
            bindings: Vec::new(),
            feed,
            slots,
            retry_from: 0,
        }
    }

    /// Close every active cue at a generation boundary.
    fn reset_generation(&mut self, now: MediaTime) {
        let mut first = None;
        for (i, (sampler, pending)) in retry_order(&mut self.slots, self.retry_from) {
            for cue in sampler.sample(now, None, None) {
                pending.push(cue, &self.feed);
            }
            if pending.flush(&self.feed) {
                first.get_or_insert(i);
            }
        }
        self.advance_retry(first);
        // The new epoch's samples still belong to this instant. Only the
        // complete sampling pass below may publish a watermark.
    }

    /// Sample every slot at output instant `now` and offer its unsent cue
    /// changes, then this tick's, to the feed in order (never blocks; what a
    /// full feed refuses is retried on the next tick).
    pub fn tick(&mut self, now: MediaTime, resolve: &mut CueResolver) {
        let cached = self.standalone.take();
        let outputs = std::slice::from_mut(self);
        let mut plan = cached.unwrap_or_else(|| Box::new(CuePlan::new(outputs)));
        plan.observe(outputs, now, &mut |id, pts| {
            resolve(id, pts).map(Into::into)
        });
        self.tick_shared(now, &plan);
        plan.samples.clear();
        self.standalone = Some(plan);
    }

    // Advance after the first success, even when several slots sent cues:
    // jumping past the last one could repeatedly skip a refused slot.
    fn advance_retry(&mut self, first: Option<usize>) -> bool {
        if self.slots.iter().all(|(_, p)| p.cues.is_empty()) {
            self.retry_from = 0;
            return true;
        }
        if let Some(i) = first {
            self.retry_from = (i + 1) % self.slots.len();
        }
        false
    }

    fn tick_shared(&mut self, now: MediaTime, plan: &CuePlan) {
        let mut first = None;
        for (i, (sampler, pending)) in retry_order(&mut self.slots, self.retry_from) {
            if pending.flush(&self.feed) {
                first.get_or_insert(i);
            }
            let binding = self.bindings.get(i).copied().flatten();
            let source = binding
                .and_then(|index| plan.sources.get(index))
                .map(String::as_str);
            let sample = binding
                .and_then(|index| plan.samples.get(index))
                .and_then(Option::as_ref);
            let epoch = sample.and_then(|s| s.epoch.as_ref());
            let lines = sample.map(|s| &s.lines);
            let truncated = lines.is_some_and(BoundedLines::truncated);
            let text = lines.map(|l| std::borrow::Cow::Borrowed(l.lines()));
            for cue in sampler.sample_lines(now, source, text, epoch) {
                if truncated && cue.is_open() {
                    self.feed.note_truncated();
                }
                pending.push(cue, &self.feed);
            }
            if pending.flush(&self.feed) {
                first.get_or_insert(i);
            }
        }
        // MED3-1: every change observed through `now` is in the feed only
        // when no slot still holds an unsent one; while any does, the
        // watermark stays put (the sink then holds back open-cue pieces).
        if self.advance_retry(first) {
            self.feed.mark_accepted_through(now);
        }
    }
}

fn retry_order<T>(slots: &mut [T], start: usize) -> impl Iterator<Item = (usize, &mut T)> {
    let (prefix, suffix) = slots.split_at_mut(start);
    (start..).zip(suffix).chain(prefix.iter_mut().enumerate())
}

/// Every HLS output's subtitle sampler for one run, plus the resolver. Built
/// once per run; ticked by the bake consumer.
pub struct SubtitleRun {
    plan: CuePlan,
    sampled: Option<u64>,
    outputs: Vec<SubtitleOutputSampler>,
    resolve: SampleResolver,
    cadence: Rational,
    /// Current output window generation; a seek fences pending cue state.
    generation: u64,
    /// The last FINISHED sampled tick, published for the patch API (F2: a
    /// re-point reports it; the re-point lands on a later sampled tick, not
    /// necessarily the next index: the consumer may shed ticks). One store
    /// per tick.
    last_tick: Option<Arc<std::sync::atomic::AtomicU64>>,
}

impl SubtitleRun {
    /// A run sampling `outputs` through `resolve` at `cadence`.
    #[must_use]
    pub fn new(
        outputs: Vec<SubtitleOutputSampler>,
        mut resolve: CueResolver,
        cadence: Rational,
    ) -> Self {
        Self::with_samples(
            outputs,
            Box::new(move |id, pts, _| resolve(id, pts).map(Into::into)),
            cadence,
        )
    }

    pub(crate) fn with_samples(
        mut outputs: Vec<SubtitleOutputSampler>,
        resolve: SampleResolver,
        cadence: Rational,
    ) -> Self {
        for output in &mut outputs {
            output.standalone = None;
        }
        Self {
            plan: CuePlan::new(&mut outputs),
            sampled: None,
            outputs,
            resolve,
            cadence,
            generation: 0,
            last_tick: None,
        }
    }

    /// Publish every sampled tick into `cell` (part F2).
    #[must_use]
    pub fn with_tick_cell(mut self, cell: Arc<std::sync::atomic::AtomicU64>) -> Self {
        self.last_tick = Some(cell);
        self
    }

    /// A run with no subtitle slot (one `is_empty` check per tick).
    #[must_use]
    pub fn none(cadence: Rational) -> Self {
        Self::new(Vec::new(), Box::new(|_, _| None), cadence)
    }

    /// Sample output tick `tick_index` (output time from the tick counter,
    /// never a float rate).
    pub fn tick(&mut self, tick_index: u64) {
        let Some(window) = PresentationWindow::new(tick_index, self.cadence, self.generation)
        else {
            return;
        };
        self.tick_window(window);
    }

    /// Sample one common presentation window. A generation change closes local
    /// subtitle state at the new window boundary before sampling its new route.
    pub fn tick_window(&mut self, window: PresentationWindow) {
        self.tick_presented(window, &std::collections::HashMap::new(), |_| false);
    }

    /// The baker may lag the output clock. Never select a newer picture for
    /// a composited source, even if the clock selected a slate (no time).
    /// Only independent subtitle sources may use the resolver's store latch.
    pub(crate) fn tick_presented(
        &mut self,
        window: PresentationWindow,
        times: &std::collections::HashMap<String, SourceFrameTime>,
        on_canvas: impl Fn(&str) -> bool,
    ) {
        self.tick_observed(window, times, on_canvas, std::collections::HashMap::new());
    }

    pub(crate) fn tick_observed(
        &mut self,
        window: PresentationWindow,
        times: &std::collections::HashMap<String, SourceFrameTime>,
        on_canvas: impl Fn(&str) -> bool,
        mut observed: std::collections::HashMap<String, Option<CueSample>>,
    ) {
        // A source may seek backwards; the output epoch never does. Reject
        // late delivery before it can close a cue or regress the patch clock.
        if self.outputs.is_empty()
            || window.generation < self.generation
            || self.sampled.is_some_and(|last| window.tick <= last)
            || PresentationWindow::new(window.tick, self.cadence, window.generation) != Some(window)
        {
            return;
        }
        self.sampled = Some(window.tick);
        if window.generation != self.generation {
            for output in &mut self.outputs {
                output.reset_generation(window.start);
            }
            self.generation = window.generation;
        }
        self.plan
            .observe(&mut self.outputs, window.start, &mut |id, now| {
                let selected = times.get(id).copied();
                if selected.is_none() && on_canvas(id) {
                    return None;
                }
                // A captured absence is final too. The shared plan visits each
                // source only once, so it can take ownership without cloning.
                if selected.is_some() {
                    if let Some(sample) = observed.remove(id) {
                        return sample;
                    }
                }
                (self.resolve)(id, now, selected)
            });
        for output in &mut self.outputs {
            output.tick_shared(window.start, &self.plan);
        }
        self.plan.samples.clear();
        let tick_index = window.tick;
        // Published only once every table of this tick was read (review
        // INV-2): a re-point that reads `T` here swapped after tick T used
        // its tables, so it lands on a later sampled tick.
        if let Some(cell) = &self.last_tick {
            cell.store(tick_index, std::sync::atomic::Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multiview_output::hls::subtitle::subtitle_feed_with_capacity;

    #[allow(clippy::unnecessary_wraps)]
    // reason: the sampler and the resolver both take `Option<BoundedLines>`.
    fn lines(text: &str) -> Option<BoundedLines> {
        Some(bound_cue_lines(&[text]))
    }

    fn at(tick: i64) -> MediaTime {
        MediaTime::from_tick(tick, Rational::new(25, 1))
    }

    #[test]
    fn a_cue_opens_on_appearance_and_closes_on_change() {
        let mut s = SubtitleSlotSampler::new(2);
        assert_eq!(s.sample(at(0), Some("a"), None), Vec::new());
        let opened = s.sample(at(1), Some("a"), lines("hello"));
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].start, at(1));
        assert!(opened[0].is_open());
        assert_eq!(opened[0].slot, 2);
        assert!(
            s.sample(at(2), Some("a"), lines("hello")).is_empty(),
            "unchanged"
        );
        let changed = s.sample(at(5), Some("a"), lines("world"));
        assert_eq!(changed.len(), 2);
        assert_eq!((changed[0].start, changed[0].end), (at(1), at(5)));
        assert_eq!(changed[0].lines, vec!["hello".to_owned()]);
        assert_eq!(changed[1].start, at(5));
        let cleared = s.sample(at(7), Some("a"), None);
        assert_eq!(cleared.len(), 1);
        assert_eq!((cleared[0].start, cleared[0].end), (at(5), at(7)));
        assert!(
            s.sample(at(8), Some("a"), Some(bound_cue_lines::<&str>(&[])))
                .is_empty(),
            "empty is none"
        );
    }

    #[test]
    fn a_repoint_lands_on_one_tick() {
        let (feed, rx) = subtitle_feed_with_capacity(16);
        let routes = subtitle_routes(vec![Some("cam_a".to_owned())]);
        let mut output = SubtitleOutputSampler::new(Arc::clone(&routes), feed, 1);
        let mut resolve: CueResolver = Box::new(|id, _| match id {
            "cam_a" => lines("from a"),
            "cam_b" => lines("from b"),
            _ => None,
        });
        output.tick(at(10), &mut resolve);
        output.tick(at(11), &mut resolve);
        // Re-point between ticks 11 and 12 (F2 swaps the table live).
        routes.store(Arc::from(vec![Some("cam_b".to_owned())]));
        output.tick(at(12), &mut resolve);
        let cues = rx.drain();
        assert_eq!(cues.len(), 3, "{cues:?}");
        assert_eq!(
            (cues[0].start, cues[0].lines[0].as_str()),
            (at(10), "from a")
        );
        assert!(cues[0].is_open());
        // Old cue ends at T, new one starts at T: the same tick.
        assert_eq!((cues[1].start, cues[1].end), (at(10), at(12)));
        assert_eq!(cues[1].lines[0], "from a");
        assert_eq!(
            (cues[2].start, cues[2].lines[0].as_str()),
            (at(12), "from b")
        );
        assert!(cues[2].is_open());
        // Un-patching closes at the next tick.
        routes.store(Arc::from(vec![None]));
        output.tick(at(13), &mut resolve);
        let cues = rx.drain();
        assert_eq!(cues.len(), 1);
        assert_eq!((cues[0].start, cues[0].end), (at(12), at(13)));
    }

    #[test]
    fn identical_text_on_a_new_source_is_a_new_cue() {
        let mut s = SubtitleSlotSampler::new(0);
        s.sample(at(0), Some("a"), lines("same"));
        let cues = s.sample(at(3), Some("b"), lines("same"));
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].end, at(3));
        assert_eq!(cues[1].start, at(3));
    }

    #[test]
    fn a_source_without_captions_yields_no_cues_and_run_uses_the_tick_clock() {
        let (feed, rx) = subtitle_feed_with_capacity(16);
        let routes = subtitle_routes(vec![Some("no_captions".to_owned()), None]);
        let output = SubtitleOutputSampler::new(routes, feed, 2);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let mut run = SubtitleRun::new(
            vec![output],
            Box::new(move |id, now| {
                log.lock().unwrap().push((id.to_owned(), now));
                None
            }),
            Rational::new(30_000, 1001),
        );
        run.tick(0);
        run.tick(30_000);
        assert_eq!(rx.drain(), Vec::new());
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the unpatched slot asks nothing");
        assert_eq!(seen[1].1, MediaTime::from_nanos(1_001_000_000_000));
        SubtitleRun::none(Rational::new(25, 1)).tick(5);
    }

    #[test]
    fn delayed_windows_cannot_regress_subtitles_or_the_patch_clock() {
        let fps = Rational::new(25, 1);
        let (feed, rx) = subtitle_feed_with_capacity(16);
        let output = SubtitleOutputSampler::new(subtitle_routes(vec![Some("cam".into())]), feed, 1);
        let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut run = SubtitleRun::new(
            vec![output],
            Box::new(|_, now| lines(&now.as_nanos().to_string())),
            fps,
        )
        .with_tick_cell(clock.clone());
        run.tick_window(PresentationWindow::new(20, fps, 2).unwrap());
        assert_eq!(rx.drain().len(), 1);
        for (tick, generation) in [(21, 1), (20, 2), (19, 2), (5, 3)] {
            run.tick_window(PresentationWindow::new(tick, fps, generation).unwrap());
            assert_eq!(clock.load(std::sync::atomic::Ordering::Acquire), 20);
            assert_eq!(rx.drain(), Vec::new());
        }
        run.tick_window(PresentationWindow::new(22, fps, 2).unwrap());
        let cues = rx.drain();
        assert_eq!((cues[0].start, cues[0].end), (at(20), at(22)));
    }

    #[test]
    fn a_generation_change_does_not_confirm_a_backpressured_close_or_reopen() {
        let fps = Rational::new(25, 1);
        let (feed, rx) = subtitle_feed_with_capacity(1);
        let output = SubtitleOutputSampler::new(subtitle_routes(vec![Some("cam".into())]), feed, 1);
        let mut run = SubtitleRun::new(vec![output], Box::new(|_, _| lines("same")), fps);
        run.tick(1);
        run.tick_window(PresentationWindow::new(4, fps, 1).unwrap());
        let first = rx.drain_confirmed();
        assert_eq!(first.confirmed_through, Some(at(1)));
        run.tick(5);
        let close = rx.drain_confirmed();
        assert_eq!(close.cues[0].end, at(4));
        assert_eq!(close.confirmed_through, Some(at(1)));
        run.tick(6);
        let reopen = rx.drain_confirmed();
        assert_eq!(reopen.cues[0].start, at(4));
        assert_eq!(reopen.confirmed_through, Some(at(6)));
    }

    #[test]
    fn periodic_subtitle_drain_serves_every_slot_without_delaying_other_outputs() {
        use multiview_config::MAX_SUBTITLE_SLOTS as SLOTS;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let routes = subtitle_routes(vec![Some("cam".into()); SLOTS]);
        let mut outputs = Vec::new();
        let mut readers = Vec::new();
        for capacity in [1, 2 * SLOTS, 2 * SLOTS, 2 * SLOTS] {
            let (feed, rx) = subtitle_feed_with_capacity(capacity);
            outputs.push(SubtitleOutputSampler::new(Arc::clone(&routes), feed, SLOTS));
            readers.push(rx);
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let fps = Rational::new(25, 1);
        let mut run = SubtitleRun::new(
            outputs,
            Box::new(move |_, now| {
                observed.fetch_add(1, Ordering::Relaxed);
                (now < at(4096)).then(|| bound_cue_lines(&[now.as_nanos().to_string()]))
            }),
            fps,
        );
        let mut served = [0; SLOTS];
        let mut open = [None; SLOTS];
        let mut generation = 0;
        for tick in 0..4096 {
            // A tick-based rotation would alias this reader. Exercise both
            // normal retries and the generation fence on a freed position.
            if tick >= 2048 && tick % 8 == 0 {
                generation += 1;
            }
            run.tick_window(PresentationWindow::new(tick, fps, generation).unwrap());
            let now = at(i64::try_from(tick).unwrap());
            for rx in &readers[1..] {
                let fast = rx.drain_confirmed();
                assert_eq!(fast.confirmed_through, Some(now));
                assert_eq!(fast.cues.len(), if tick == 0 { SLOTS } else { 2 * SLOTS });
                for slot in 0..SLOTS {
                    let mut events = fast.cues.iter().filter(|cue| usize::from(cue.slot) == slot);
                    if tick > 0 {
                        let close = events.next().unwrap();
                        assert_eq!(
                            (close.start, close.end),
                            (at(i64::try_from(tick).unwrap() - 1), now)
                        );
                    }
                    let start = events.next().unwrap();
                    assert!(start.is_open());
                    assert_eq!(start.start, now);
                    assert_eq!(start.lines, [now.as_nanos().to_string()]);
                }
            }
            assert!(run.outputs[0]
                .slots
                .iter()
                .all(|(_, p)| p.cues.len() <= MAX_PENDING_PER_SLOT));
            if tick % 8 == 7 {
                let batch = readers[0].drain_confirmed();
                assert_eq!(batch.confirmed_through, None);
                assert_eq!(batch.cues.len(), 1);
                let cue = &batch.cues[0];
                let i = usize::from(cue.slot);
                served[i] += 1;
                if let Some(start) = open[i].take() {
                    assert!(!cue.is_open());
                    assert_eq!(cue.start, start);
                }
                if cue.is_open() {
                    open[i] = Some(cue.start);
                }
                if tick % 64 == 63 {
                    assert_eq!(served, [1; SLOTS]);
                    served.fill(0);
                }
            }
        }
        assert_eq!(calls.load(Ordering::Relaxed), 4096);
        assert!(run.outputs[0].feed.stats().feed_dropped() > 0);
        for tick in 4096..=4136 {
            run.tick(tick);
            let batch = readers[0].drain_confirmed();
            for cue in batch.cues {
                assert!(!cue.is_open());
                assert!(cue.end <= at(4096));
                if let Some(start) = open[usize::from(cue.slot)].take() {
                    assert_eq!(cue.start, start);
                }
            }
            if tick == 4136 {
                assert_eq!(batch.confirmed_through, Some(at(4136)));
            }
        }
        assert_eq!(open, [None; SLOTS]);
    }

    #[test]
    fn rebinding_one_table_renumbers_shared_sources_without_reopening_other_slots() {
        let (a, ar) = subtitle_feed_with_capacity(8);
        let (b, br) = subtitle_feed_with_capacity(8);
        let first = subtitle_routes(vec![Some("a".into()), Some("b".into())]);
        let second = subtitle_routes(vec![Some("b".into()), Some("c".into())]);
        let mut run = SubtitleRun::new(
            vec![
                SubtitleOutputSampler::new(Arc::clone(&first), a, 2),
                SubtitleOutputSampler::new(second, b, 2),
            ],
            Box::new(|id, _| lines(id)),
            Rational::new(25, 1),
        );
        run.tick(0);
        assert_eq!(ar.drain().len(), 2);
        assert_eq!(br.drain().len(), 2);
        repoint(&first, &[(0, None), (1, Some("c".into()))]).unwrap();
        run.tick(1);
        assert_eq!(run.plan.sources, ["c", "b"]);
        assert_eq!(br.drain(), Vec::<SubtitleCue>::new());
        let changes = ar.drain();
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[2].lines, ["c"]);
        assert_eq!(changes[2].slot, 1);
        assert!(run.plan.samples.is_empty());
    }

    #[test]
    fn a_repatch_during_resolution_cannot_split_the_current_window() {
        let (a, ar) = subtitle_feed_with_capacity(8);
        let (b, br) = subtitle_feed_with_capacity(8);
        let routes = subtitle_routes(vec![Some("before".into())]);
        let output = |feed| SubtitleOutputSampler::new(Arc::clone(&routes), feed, 1);
        let patch = Arc::clone(&routes);
        let mut run = SubtitleRun::new(
            vec![output(a), output(b)],
            Box::new(move |id, now| {
                if now == at(0) {
                    repoint(&patch, &[(0, Some("after".into()))]).unwrap();
                }
                lines(id)
            }),
            Rational::new(25, 1),
        );
        run.tick(0);
        let first = ar.drain();
        assert_eq!(first, br.drain());
        assert_eq!(first[0].lines, ["before"]);
        run.tick(1);
        let next = ar.drain();
        assert_eq!(next, br.drain());
        assert_eq!(next.len(), 2);
        assert_eq!(next[1].lines, ["after"]);
        assert_eq!(next[1].start, at(1));
    }

    #[test]
    fn every_output_shares_one_caption_observation_per_source_per_window_including_absence() {
        let (a, ar) = subtitle_feed_with_capacity(8);
        let (b, br) = subtitle_feed_with_capacity(8);
        let output = |feed| {
            SubtitleOutputSampler::new(
                subtitle_routes(vec![
                    Some("cam".into()),
                    Some("silent".into()),
                    Some("cam".into()),
                ]),
                feed,
                3,
            )
        };
        let mut calls = 0;
        let mut run = SubtitleRun::new(
            vec![output(a), output(b)],
            Box::new(move |id, now| {
                calls += 1;
                assert_eq!(
                    now,
                    at((calls - 1) / 2),
                    "resolve each source once per tick"
                );
                (id == "cam").then(|| bound_cue_lines(&[calls.to_string()]))
            }),
            Rational::new(25, 1),
        );
        for tick in 0..1000 {
            run.tick(tick);
            let cues = ar.drain();
            assert_eq!(cues, br.drain());
            assert_eq!(cues.iter().filter(|c| c.is_open()).count(), 2);
        }
    }

    #[test]
    fn sparse_cue_closes_at_seek_generation_boundary_without_reusing_source_epoch() {
        let (feed, rx) = subtitle_feed_with_capacity(16);
        let routes = subtitle_routes(vec![Some("cam".to_owned())]);
        let output = SubtitleOutputSampler::new(routes, feed, 1);
        let mut run = SubtitleRun::new(
            vec![output],
            Box::new(|_, _| lines("sparse")),
            Rational::new(30_000, 1001),
        );
        run.tick(0);
        let first = rx.drain();
        assert_eq!(first.len(), 1);
        assert!(first[0].is_open());
        let seek =
            PresentationWindow::new(10, Rational::new(30_000, 1001), 1).expect("valid seek window");
        run.tick_window(seek);
        let cues = rx.drain();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].end, seek.start);
        assert_eq!(cues[1].start, seek.start);
        assert!(cues[1].is_open());
    }

    #[test]
    fn a_close_refused_by_a_full_feed_is_retried_until_the_held_cue_ends() {
        use multiview_output::hls::subtitle::SlotCues;
        use multiview_output::hls::SubtitleStats;
        let (feed, rx) = subtitle_feed_with_capacity(1);
        let routes = subtitle_routes(vec![Some("cam".to_owned())]);
        let mut output = SubtitleOutputSampler::new(routes, feed, 1);
        let showing = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = Arc::clone(&showing);
        let mut resolve: CueResolver = Box::new(move |_, _| {
            flag.load(std::sync::atomic::Ordering::Relaxed)
                .then(|| bound_cue_lines(&["hello"]))
        });
        let stats = SubtitleStats::default();
        let mut held = SlotCues::default();
        // The open cue is delivered and reaches the sink.
        output.tick(at(1), &mut resolve);
        for cue in rx.drain() {
            held.push(cue, &stats);
        }
        assert!(held.overlapping(at(1), at(2))[0].is_open());
        // The sink stalls: something fills the one-cue feed.
        assert!(output.feed.offer(SubtitleCue {
            slot: 1,
            start: at(0),
            end: at(1),
            lines: vec!["filler".to_owned()],
        }));
        // The cue disappears while the feed is full: its close is refused.
        showing.store(false, std::sync::atomic::Ordering::Relaxed);
        output.tick(at(5), &mut resolve);
        // The sink recovers and drains (only the filler).
        assert_eq!(rx.drain().len(), 1);
        // Silence follows: the pending close is retried and delivered.
        output.tick(at(6), &mut resolve);
        output.tick(at(7), &mut resolve);
        for cue in rx.drain() {
            held.push(cue, &stats);
        }
        let cues = held.overlapping(at(0), at(1_000));
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!(
            (cues[0].start, cues[0].end),
            (at(1), at(5)),
            "the held cue ends at its real end"
        );
        assert_eq!(
            held.overlapping(at(5), at(1_000)).len(),
            0,
            "nothing after the close"
        );
        assert_eq!(output.feed.stats().feed_dropped(), 0, "nothing was lost");
    }

    #[test]
    fn pending_changes_stay_bounded_and_keep_the_delivered_cues_close() {
        let (feed, rx) = subtitle_feed_with_capacity(1);
        let routes = subtitle_routes(vec![Some("cam".to_owned())]);
        let mut output = SubtitleOutputSampler::new(routes, feed, 1);
        let text = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let current = Arc::clone(&text);
        let mut resolve: CueResolver = Box::new(move |_, _| {
            let n = current.load(std::sync::atomic::Ordering::Relaxed);
            Some(bound_cue_lines(&[format!("caption {n}")]))
        });
        output.tick(at(0), &mut resolve);
        let first = rx.drain();
        assert_eq!(first.len(), 1);
        assert!(first[0].is_open());
        // Fill the feed, then change the text on 50 ticks while it stays full.
        assert!(output.feed.offer(first[0].clone()));
        for tick in 1..=50 {
            text.store(tick, std::sync::atomic::Ordering::Relaxed);
            output.tick(at(i64::try_from(tick).unwrap()), &mut resolve);
            assert!(output.slots[0].1.cues.len() <= MAX_PENDING_PER_SLOT);
        }
        assert!(
            output.feed.stats().feed_dropped() > 0,
            "overflow is counted"
        );
        // Recovery: the delivered cue's close (start at(0), end at(1)) is
        // still delivered, and the latest open cue reaches the sink.
        let mut seen = rx.drain();
        for tick in 51..60 {
            output.tick(at(tick), &mut resolve);
            seen.extend(rx.drain());
        }
        assert!(
            seen.iter().any(|c| c.start == at(0) && c.end == at(1)),
            "{seen:?}"
        );
        let last = seen.last().unwrap();
        assert!(last.is_open() && last.start == at(50), "{seen:?}");
    }

    #[test]
    fn held_program_picture_wins_over_late_arrival_and_a_slate_never_reselects() {
        let store = Arc::new(CaptionCueStore::<CaptionCue>::new());
        store.begin_generation(7);
        for (start, end, text) in [(0, 2, "held"), (2, 9, "newer")] {
            store.publish(
                at(start),
                at(end),
                CaptionCue::try_text(at(start), at(end), vec![text.into()], None).unwrap(),
            );
        }
        let (feed, rx) = subtitle_feed_with_capacity(16);
        let routes = subtitle_routes(vec![Some("cam".into()), Some("off-wall".into())]);
        let fps = Rational::new(30000, 1001);
        let mut run = SubtitleRun::with_samples(
            vec![SubtitleOutputSampler::new(routes, feed, 2)],
            Box::new(move |id, _, selected: Option<SourceFrameTime>| {
                let frame = selected.unwrap_or_else(|| {
                    assert_eq!(id, "off-wall", "must not re-read the program tile");
                    SourceFrameTime {
                        pts: at(5),
                        generation: 7,
                        event_clock: None,
                    }
                });
                text_cue_sample(&store, frame.pts, frame.generation)
            }),
            fps,
        );
        let held = SourceFrameTime {
            pts: at(1),
            generation: 7,
            event_clock: None,
        };
        let window = |tick| PresentationWindow::new(tick, fps, 0).unwrap();
        for tick in [20, 21] {
            run.tick_presented(
                window(tick),
                &std::collections::HashMap::from([("cam".into(), held)]),
                |id| id == "cam",
            );
        }
        let cues = rx.drain();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].lines, ["held"]);
        assert_eq!(cues[1].lines, ["newer"]);
        run.tick_presented(window(22), &std::collections::HashMap::new(), |id| {
            id == "cam"
        });
        let closed = rx.drain();
        assert_eq!(closed.len(), 1);
        assert_eq!(
            (closed[0].slot, closed[0].start, closed[0].end),
            (0, window(20).start, window(22).start)
        );
    }

    #[cfg(all(feature = "overlay", feature = "ffmpeg"))]
    #[test]
    fn thirty_two_slots_follow_burn_observation_despite_late_cue_changes() {
        let cam = Arc::new(CaptionCueStore::<CaptionCue>::new());
        let other = Arc::new(CaptionCueStore::<CaptionCue>::new());
        let mut burn = crate::captions::SubtitleRouter::from_stores([
            ("cam".into(), Arc::clone(&cam)),
            ("tile".into(), other),
        ]);
        let slots = subtitle_routes(vec![Some("cam".into()); 8]);
        let mut outputs = Vec::new();
        let mut readers = Vec::new();
        for _ in 0..4 {
            let (feed, rx) = subtitle_feed_with_capacity(16);
            outputs.push(SubtitleOutputSampler::new(Arc::clone(&slots), feed, 8));
            readers.push(rx);
        }
        let fps = Rational::new(30000, 1001);
        let mut run = SubtitleRun::with_samples(
            outputs,
            Box::new(|_, _, _| panic!("second resolution")),
            fps,
        );
        let publish = || {
            cam.publish(
                at(0),
                at(10),
                CaptionCue::try_text(at(0), at(10), vec!["shown".into()], None).unwrap(),
            );
        };
        let window = |t| PresentationWindow::new(t, fps, 0).unwrap();
        for n in 0..1024 {
            let generation = 2 * n + 1;
            cam.begin_generation(generation);
            if n % 2 == 0 {
                publish();
            }
            let times = std::collections::HashMap::from([(
                "cam".into(),
                SourceFrameTime {
                    pts: at(1),
                    generation,
                    event_clock: None,
                },
            )]);
            burn.repoint("tile", "cam");
            let frame = burn.sample_frame(&times);
            burn.repoint("tile", "tile");
            assert_eq!(
                frame.lines("tile").map(|v| v[0].as_str()),
                (n % 2 == 0).then_some("shown")
            );
            if n % 2 == 0 {
                cam.begin_generation(generation + 1);
            } else {
                publish();
            }
            let current = window(n * 3);
            run.tick_observed(current, &times, |_| true, frame.observed);
            for rx in &readers {
                let batch = rx.drain_confirmed();
                assert_eq!(batch.confirmed_through, Some(current.start));
                assert_eq!(batch.cues.len(), 8);
                for (slot, cue) in batch.cues.iter().enumerate() {
                    assert_eq!(usize::from(cue.slot), slot);
                    assert_eq!(cue.lines, ["shown"]);
                    if n % 2 == 0 {
                        assert!(cue.is_open());
                        assert_eq!(cue.start, current.start);
                    } else {
                        assert_eq!(
                            (cue.start, cue.end),
                            (window((n - 1) * 3).start, current.start)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn identical_text_splits_only_the_reconnected_source_on_the_output_grid() {
        let make_store = || Arc::new(CaptionCueStore::<CaptionCue>::new());
        let publish = |store: &CaptionCueStore<CaptionCue>| {
            store.publish(
                at(0),
                at(100),
                CaptionCue::try_text(at(0), at(100), vec!["same".into()], None).unwrap(),
            );
        };
        let cam = make_store();
        let fixed = make_store();
        publish(&cam);
        publish(&fixed);
        // Use a weak reader so the fixture itself cannot retain a retired
        // store in a previous RCU publication slot.
        let old = Arc::downgrade(&cam);
        let reader = old.clone();
        let replacement = make_store();
        replacement.begin_generation(2);
        publish(&replacement);
        let (feed, rx) = subtitle_feed_with_capacity(8);
        let routes = subtitle_routes(vec![Some("cam".into()), Some("fixed".into())]);
        let output = SubtitleOutputSampler::new(routes, feed, 2);
        let mut run = SubtitleRun::with_samples(
            vec![output],
            Box::new(move |id, _, _| {
                let store = if id == "cam" {
                    reader.upgrade().unwrap_or_else(|| Arc::clone(&replacement))
                } else {
                    Arc::clone(&fixed)
                };
                text_cue_sample(&store, at(1), store.generation())
            }),
            Rational::new(25, 1),
        );
        run.tick(0);
        assert_eq!(rx.drain().len(), 2);
        run.tick(1);
        assert_eq!(rx.drain(), Vec::new());
        cam.begin_generation(2);
        publish(&cam);
        let check = |from, to| {
            let cues = rx.drain();
            assert_eq!(cues.len(), 2, "{cues:?}");
            assert!(cues
                .iter()
                .all(|cue| cue.slot == 0 && cue.lines == ["same"]));
            assert_eq!((cues[0].start, cues[0].end), (at(from), at(to)));
            assert!(cues[1].is_open() && cues[1].start == at(to));
        };
        run.tick(3);
        check(0, 3);
        drop(cam);
        assert!(old.upgrade().is_none());
        run.tick(4);
        check(3, 4);
    }

    #[test]
    fn oversized_text_is_bounded_in_sampler_state_and_queued_payloads() {
        use multiview_output::hls::subtitle::{MAX_CUE_LINES, MAX_CUE_TEXT_BYTES};
        let store = CaptionCueStore::<CaptionCue>::new();
        // ~256 KiB of text over 100 lines.
        let huge: Vec<String> = (0..100)
            .map(|i| format!("{i} {}", "x".repeat(2_600)))
            .collect();
        store.publish(
            at(0),
            at(100),
            CaptionCue::try_text(at(0), at(100), huge, None).unwrap(),
        );
        let projected = text_cue_lines(&store, at(1), store.generation()).unwrap();
        assert!(projected.truncated());
        let (feed, rx) = subtitle_feed_with_capacity(4);
        let routes = subtitle_routes(vec![Some("cam".to_owned())]);
        let mut output = SubtitleOutputSampler::new(routes, feed, 1);
        let shared = Arc::new(store);
        let reader = Arc::clone(&shared);
        let mut resolve: CueResolver =
            Box::new(move |_, now| text_cue_lines(&reader, now, reader.generation()));
        output.tick(at(1), &mut resolve);
        output.tick(at(2), &mut resolve);
        assert_eq!(output.feed.stats().truncated(), 1, "counted once per cue");
        let bounded = |lines: &Vec<String>| {
            lines.len() <= MAX_CUE_LINES
                && lines.capacity() <= MAX_CUE_LINES
                && lines.iter().map(|l| l.len() + 1).sum::<usize>() <= MAX_CUE_TEXT_BYTES + 1
                && lines.iter().all(|l| l.capacity() <= MAX_CUE_TEXT_BYTES)
        };
        let shown = output.slots[0].0.shown.as_ref().unwrap();
        assert!(bounded(&shown.lines), "sampler state");
        let queued = rx.drain();
        assert_eq!(queued.len(), 1);
        assert!(bounded(&queued[0].lines), "queued payload");
    }

    #[test]
    fn a_bitmap_cue_yields_no_text_cue() {
        let store = CaptionCueStore::<CaptionCue>::new();
        let rect = multiview_ffmpeg::caption::CueRect::new(0, 0, 64, 64);
        store.publish(
            at(0),
            at(100),
            CaptionCue::try_bitmap(at(0), at(100), vec![0; 64 * 64 * 4], rect).unwrap(),
        );
        assert_eq!(text_cue_lines(&store, at(1), store.generation()), None);
        assert_eq!(text_cue_lines(&store, at(1), store.generation() + 1), None);
        assert_eq!(text_cue_lines(&store, at(200), store.generation()), None);
    }

    /// Chaos (invariant #10: the engine never waits on a client; bounded
    /// queues drop, never grow): a wedged sink that NEVER drains the feed,
    /// 3 slots and a hostile resolver (256 KiB whitespace-padded text that
    /// changes every tick, alternating with nothing) for 10 000 ticks. Every
    /// tick completes, the feed never holds more than its capacity, pending
    /// stays bounded per slot, drops are counted, and the per-tick projection
    /// work stays within its budget. Once the sink recovers, silence still
    /// delivers the held cue's close (no open cue is left behind).
    #[test]
    #[allow(clippy::too_many_lines)]
    // reason: one chaos scenario (wedge, recovery) checked end to end.
    fn a_wedged_sink_never_blocks_or_grows_the_sampler() {
        use multiview_output::hls::subtitle::{SlotCues, MAX_INSPECTED_BYTES};
        use multiview_output::hls::SubtitleStats;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        const CAPACITY: usize = 8;
        const TICKS: u64 = 10_000;
        let (feed, rx) = subtitle_feed_with_capacity(CAPACITY);
        let stats = feed.stats();
        let routes = subtitle_routes(vec![
            Some("a".to_owned()),
            Some("b".to_owned()),
            Some("c".to_owned()),
        ]);
        let show = Arc::new(AtomicBool::new(false));
        let max_inspected = Arc::new(AtomicUsize::new(0));
        let pad = " ".repeat(256 * 1024);
        let resolve: CueResolver = {
            let (show, max_inspected) = (Arc::clone(&show), Arc::clone(&max_inspected));
            Box::new(move |id, now| {
                if !show.load(Ordering::Relaxed) {
                    return None;
                }
                // Changing text, then two 256 KiB whitespace-only lines and
                // more text: ~512 KiB of hostile source per sample.
                let head = format!("{id} {}", now.as_nanos());
                let source = [head.as_str(), pad.as_str(), pad.as_str(), "tail"];
                let bounded = bound_cue_lines(&source);
                max_inspected.fetch_max(bounded.inspected_bytes(), Ordering::Relaxed);
                Some(bounded)
            })
        };
        let run = SubtitleRun::new(
            vec![SubtitleOutputSampler::new(routes, feed, 3)],
            resolve,
            Rational::new(25, 1),
        );
        // Drive the wedged run on its own thread: a blocked tick would never
        // report back, so a bounded wait proves no tick blocks.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_show = Arc::clone(&show);
        std::thread::spawn(move || {
            let mut run = run;
            for tick in 0..TICKS {
                // Text on odd ticks (the last tick shows text), none on even.
                worker_show.store(tick % 2 == 1, Ordering::Relaxed);
                run.tick(tick);
                let pending_ok = run.outputs[0]
                    .slots
                    .iter()
                    .all(|(_, p)| p.cues.len() <= MAX_PENDING_PER_SLOT);
                if !pending_ok {
                    let _ = done_tx.send(Err(format!("pending grew at tick {tick}")));
                    return;
                }
            }
            let _ = done_tx.send(Ok(run));
        });
        let mut run = done_rx
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("every tick completes: the sampler never blocks on a wedged sink")
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            max_inspected.load(Ordering::Relaxed) <= MAX_INSPECTED_BYTES,
            "per-tick projection work within budget"
        );
        assert!(stats.feed_dropped() > 0, "the wedge drops and counts");
        // The sink recovers: the feed never held more than its capacity.
        let sink_stats = SubtitleStats::default();
        let mut held: Vec<SlotCues> = (0..3).map(|_| SlotCues::default()).collect();
        let mut deliver = |cues: Vec<SubtitleCue>| {
            for cue in cues {
                held[usize::from(cue.slot)].push(cue, &sink_stats);
            }
        };
        let wedged = rx.drain();
        assert!(wedged.len() <= CAPACITY, "{}", wedged.len());
        assert!(wedged.iter().all(|c| c.lines.len() <= 4));
        deliver(wedged);
        // Silence follows: the pending changes and the held cues' closes
        // arrive within a few ticks.
        show.store(false, Ordering::Relaxed);
        for tick in TICKS..TICKS + 8 {
            run.tick(tick);
            deliver(rx.drain());
        }
        assert!(run.outputs[0].slots.iter().all(|(_, p)| p.cues.is_empty()));
        for (slot, cues) in held.iter().enumerate() {
            let open = cues
                .overlapping(MediaTime::ZERO, SubtitleCue::OPEN_END)
                .into_iter()
                .filter(|c| c.is_open())
                .count();
            assert_eq!(open, 0, "slot {slot} keeps no OPEN_END cue");
        }
    }

    /// The client-equivalent union of everything the sink publishes for slot
    /// 0 while the sampler runs `text_at(ms)` on a 25 fps clock with a
    /// one-cue feed, 1 s segments closed after the boundary tick is sampled,
    /// and the feed jammed by a filler cue (slot 1) right after the 1 s close.
    /// Returns the de-duplicated cues (as hls.js merges loaded segments).
    fn published_union(
        text_at: fn(i64) -> Option<&'static str>,
        seconds: i64,
    ) -> Vec<(MediaTime, MediaTime, Vec<String>)> {
        published_union_with(text_at, seconds, 2, None).0
    }

    /// [`published_union`] with the jam re-applied after every segment close
    /// before second `jam_until` (so the sampler's retries keep failing and
    /// its watermark stays frozen), and the sampler dead (no more ticks) from
    /// second `dead_from` on. Also returns the sink's `watermark_stale`.
    fn published_union_with(
        text_at: fn(i64) -> Option<&'static str>,
        seconds: i64,
        jam_until: i64,
        dead_from: Option<i64>,
    ) -> (Vec<(MediaTime, MediaTime, Vec<String>)>, u64) {
        use multiview_output::hls::subtitle::SlotCues;
        use multiview_output::hls::SubtitleStats;
        let (feed, rx) = subtitle_feed_with_capacity(1);
        let routes = subtitle_routes(vec![Some("cam".to_owned()), None]);
        let mut output = SubtitleOutputSampler::new(routes, feed, 2);
        let mut resolve: CueResolver = Box::new(move |_, now: MediaTime| {
            text_at(now.as_nanos() / 1_000_000).map(|t| bound_cue_lines(&[t]))
        });
        let stats = SubtitleStats::default();
        let mut held = SlotCues::default();
        let mut union: Vec<(MediaTime, MediaTime, Vec<String>)> = Vec::new();
        for tick in 0..=seconds * 25 {
            let now = at(tick);
            if dead_from.is_none_or(|d| tick < d * 25) {
                output.tick(now, &mut resolve);
            }
            if tick > 0 && tick % 25 == 0 {
                let batch = rx.drain_confirmed();
                for cue in batch.cues {
                    if cue.slot == 0 {
                        held.push(cue, &stats);
                    }
                }
                let start = at(tick - 25);
                for piece in held.publish(start, now, batch.confirmed_through, &stats) {
                    let key = (piece.start, piece.end, piece.lines);
                    if !union.contains(&key) {
                        union.push(key);
                    }
                }
                held.retire_before(now);
                if tick >= 25 && tick < jam_until * 25 {
                    // The sink stalls: a filler jams the one-cue feed until
                    // the next segment close drains it.
                    assert!(output.feed.offer(SubtitleCue {
                        slot: 1,
                        start: now,
                        end: at(tick + 1),
                        lines: vec!["filler".to_owned()],
                    }));
                }
            }
        }
        (union, stats.watermark_stale())
    }

    /// How many published copies are active at each 10 ms instant.
    fn copies(union: &[(MediaTime, MediaTime, Vec<String>)], at_ms: i64, text: &str) -> usize {
        let t = MediaTime::from_nanos(at_ms * 1_000_000);
        union
            .iter()
            .filter(|(a, b, l)| *a <= t && t < *b && l.first().is_some_and(|x| x == text))
            .count()
    }

    #[test]
    fn a_delayed_close_and_successor_never_overlap_published_pieces() {
        // MED3-1 counterexample: A opens at 0.48 s; at 1.2 s A becomes B; B
        // ends at 2.4 s. A's close and B sit refused in the sampler while
        // segments [1, 2) and [2, 3) are published, then retry delivers them.
        fn text_at(ms: i64) -> Option<&'static str> {
            match ms {
                480..1_200 => Some("A"),
                1_200..2_400 => Some("B"),
                _ => None,
            }
        }
        let union = published_union(text_at, 6);
        for t in (0..6_000).step_by(10) {
            let (a, b) = (copies(&union, t, "A"), copies(&union, t, "B"));
            assert_eq!(
                a,
                usize::from((480..1_200).contains(&t)),
                "A at {t} ms: {union:?}"
            );
            assert_eq!(
                b,
                usize::from((1_200..2_400).contains(&t)),
                "B at {t} ms: {union:?}"
            );
        }
    }

    #[test]
    fn a_delayed_close_followed_by_silence_never_overruns() {
        fn text_at(ms: i64) -> Option<&'static str> {
            (480..1_200).contains(&ms).then_some("A")
        }
        let union = published_union(text_at, 6);
        for t in (0..6_000).step_by(10) {
            let a = copies(&union, t, "A");
            assert_eq!(
                a,
                usize::from((480..1_200).contains(&t)),
                "A at {t} ms: {union:?}"
            );
        }
    }

    #[test]
    fn a_close_delayed_past_the_stale_bound_never_overlaps_its_successor() {
        // MED4-1: the feed stays jammed for four segment closes (beyond the
        // two-segment stale bound) while A's close at 1.2 s and B [1.2, 2.4)
        // wait in the sampler; then retry delivers them.
        fn text_at(ms: i64) -> Option<&'static str> {
            match ms {
                480..1_200 => Some("A"),
                1_200..2_400 => Some("B"),
                _ => None,
            }
        }
        let (union, stale) = published_union_with(text_at, 9, 5, None);
        assert!(stale > 0, "the jam outlasted the stale bound: {union:?}");
        for t in (0..9_000).step_by(10) {
            let (a, b) = (copies(&union, t, "A"), copies(&union, t, "B"));
            assert!(
                a <= 1 && b <= 1 && a + b <= 1,
                "overlap at {t} ms: {union:?}"
            );
            assert_eq!(
                a,
                usize::from((480..1_200).contains(&t)),
                "A at {t} ms: {union:?}"
            );
            assert_eq!(
                b,
                usize::from((1_200..2_400).contains(&t)),
                "B at {t} ms: {union:?}"
            );
        }
    }

    #[test]
    fn a_close_delayed_past_the_stale_bound_then_silence_never_overruns() {
        fn text_at(ms: i64) -> Option<&'static str> {
            (480..1_200).contains(&ms).then_some("A")
        }
        let (union, stale) = published_union_with(text_at, 9, 5, None);
        assert!(stale > 0);
        for t in (0..9_000).step_by(10) {
            let a = copies(&union, t, "A");
            assert_eq!(
                a,
                usize::from((480..1_200).contains(&t)),
                "A at {t} ms: {union:?}"
            );
        }
    }

    #[test]
    fn a_permanently_dead_sampler_never_extends_stale_text() {
        // The sampler dies at 2 s with A still showing (its close never
        // comes); segments keep closing for 8 s. A is published only through
        // the last confirmed instant (< 2 s), never beyond.
        fn text_at(ms: i64) -> Option<&'static str> {
            (480..5_000).contains(&ms).then_some("A")
        }
        let (union, stale) = published_union_with(text_at, 8, 0, Some(2));
        assert!(stale > 0, "withheld closes are counted");
        let last = union
            .iter()
            .filter(|(_, _, l)| l[0] == "A")
            .map(|(_, e, _)| *e)
            .max()
            .expect("A was shown");
        assert!(last <= at(50), "A published through {last:?}: {union:?}");
        for t in (0..8_000).step_by(10) {
            assert!(copies(&union, t, "A") <= 1, "at {t} ms: {union:?}");
        }
    }
}
