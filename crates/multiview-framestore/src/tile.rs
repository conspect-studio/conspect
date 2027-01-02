//! The per-tile last-good-frame store: non-blocking slot + failure-ladder state.
//!
//! [`TileStore<T>`] ties together the non-blocking [`LatestSlot`] (the
//! last-good-frame cell) and the [`classify`] failure-ladder policy. It is the
//! concrete realization of invariant #2 for a single tile:
//!
//! * **Writers** (a decoder) call [`TileStore::publish`] with the frame and the
//!   timeline instant it arrived. This is non-blocking and newest-wins.
//! * **Readers** (the compositor, on each output tick) call [`TileStore::read`]
//!   with the current instant. They never block and always get a definite
//!   answer: a fresh frame, the *held* last-good frame, or an explicit
//!   `NoSignal` indicator — never a stall.
//!
//! Time is **injected**: every method that needs "now" takes a [`MediaTime`],
//! so the whole state ladder is deterministically testable with no real clock
//! and no sleeps.
use core::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use multiview_core::time::MediaTime;
use multiview_core::traits::SourceState;

use crate::latest::LatestSlot;
use crate::state::{classify, TileThresholds};
use crate::swap::SwapCell;

/// Select the entry whose `at` is nearest-but-not-after `now`, falling back to
/// the earliest retained entry when every entry is still ahead of `now`.
/// Returns `None` only for an empty ring. The ring is ascending in `at`, so this
/// is a binary search for the rightmost entry `<= now`.
fn select_nearest_not_after<T>(ring: &[RingEntry<T>], now: MediaTime) -> Option<&RingEntry<T>> {
    let first = ring.first()?;
    // Partition point: count of entries with `at <= now`. The last such entry is
    // the latch; if there are none, every entry is ahead of `now` → earliest.
    let idx = ring.partition_point(|e| e.at <= now);
    if idx == 0 {
        Some(first)
    } else {
        ring.get(idx.saturating_sub(1)).or(Some(first))
    }
}

/// The latched read of a ring at `now`: the entry nearest-but-not-after `now`
/// (see [`select_nearest_not_after`]) paired with the failure-ladder state of
/// that **latched** entry — its lag behind output time (`now - entry.at`)
/// classified against `thresholds`.
///
/// This is the single source of truth shared by
/// [`read_at`](TileStore::read_at) and [`state_at`](TileStore::state_at) so the
/// two can never drift: a tile's reported state always describes the frame the
/// compositor actually draws, not the producer's newest decode.
fn latch_and_classify<T>(
    ring: &[RingEntry<T>],
    now: MediaTime,
    thresholds: TileThresholds,
) -> Option<(&RingEntry<T>, SourceState)> {
    let selected = select_nearest_not_after(ring, now)?;
    // The latched frame's lag behind output time drives the failure ladder: a
    // frame at-or-after `now` is fresh (lag 0); a frame falling behind (the
    // producer stalled / the clip ended) ages exactly as the ladder expects.
    let lag = now.saturating_sub(selected.at);
    Some((selected, classify(lag, thresholds)))
}

/// One retained frame in the media-time ring: the source-relative media instant
/// it represents and the globally-monotonic publish `seq` it was stamped with,
/// paired with the frame. Ordered by `at` for selection (publishes are monotonic
/// in media time on the normal path; an out-of-order or backwards stamp
/// re-anchors the ring, see [`TileStore::publish_arc`]); `seq` gives a total,
/// never-reset order across source generations that the prune watermark keys on.
#[derive(Debug)]
struct RingEntry<T> {
    // Independent of caption generation. The epoch travels with this exact picture.
    timeline: u64,
    /// The source-relative media instant this frame represents — the selection
    /// key for [`select_nearest_not_after`].
    at: MediaTime,
    /// The tile-global publish sequence (from [`LatestSlot`]): strictly
    /// increasing across every publish and never reset, so a newer source
    /// generation always outranks an older one. The prune watermark is keyed on
    /// `seq`, not `at`, precisely so a reader holding a superseded
    /// (old-generation) snapshot can never advance it past a newer generation's
    /// frames.
    seq: u64,
    frame: Arc<T>,
    /// Source clock and lifecycle of the actual picture, not its output stamp.
    source_time: Option<SourceFrameTime>,
}

/// Source media time of the picture selected by the output compositor.
///
/// A held picture retains this metadata even while output ticks advance. The
/// generation prevents a replacement source with the same id from showing cues
/// from the previous connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceFrameTime {
    /// Original source-media timestamp of the selected picture.
    pub pts: MediaTime,
    /// Lifecycle token of the source connection (not the output tick).
    /// Captions use this identity; event mapping changes must not advance it.
    pub generation: u64,
    /// Event-clock identity captured when this exact picture was published.
    /// `None` explicitly means event-clock projection is unsupported for this
    /// picture. Never substitute the latest ingest mapping for missing context.
    pub event_clock: Option<EventClockContext>,
}

/// Event timing identity of a single source picture, independent of captions.
///
/// Together with [`SourceFrameTime::pts`], this identifies the mapping to use
/// for source-event projection. Buffered and held pictures retain their own
/// context even after the producer advances to another mapping or reconnects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventClockContext {
    /// Monotonic event-service connection epoch, not the caption lifecycle token.
    pub connection_epoch: u64,
    /// Raw-to-media normalizer mapping generation within that connection.
    pub mapping_generation: u64,
}

#[cfg(test)]
std::thread_local! {
    static ENTRY_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<T> Clone for RingEntry<T> {
    fn clone(&self) -> Self {
        #[cfg(test)]
        ENTRY_CLONES.set(ENTRY_CLONES.get() + 1);
        Self {
            timeline: self.timeline,
            at: self.at,
            seq: self.seq,
            frame: Arc::clone(&self.frame),
            source_time: self.source_time,
        }
    }
}

/// Sentinel stored in [`TileStore::last_frame_at_ns`] meaning "no frame has
/// ever been published". `i64::MIN` can never be a real publish instant
/// (timelines are non-negative and bounded well away from the `i64` extremes),
/// so it unambiguously encodes the not-yet-published state without a separate
/// flag or an `Option` allocation.
const NEVER_PUBLISHED: i64 = i64::MIN;

/// Watermark value meaning "no reader has latched a ring frame yet". `0` is below
/// every real publish sequence (the first publish is `seq` `1`; see
/// [`LatestSlot::publish_arc`]), so `retain(|e| e.seq >= NO_LATCH_SEQ)` keeps the
/// whole ring until a reader has actually selected a frame — nothing is pruned
/// before it has been consumed.
const NO_LATCH_SEQ: u64 = 0;

/// The outcome of reading a tile on an output tick.
///
/// A reader always receives one of these — the compositor never blocks waiting
/// for a tile (invariant #2 / #1). `#[non_exhaustive]` so new render hints can
/// be added without breaking downstream `match`es.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum TileRead<T> {
    /// A fresh frame within the `hold` window — composite it directly.
    ///
    /// Carries the tile's current [`SourceState`] (always [`SourceState::Live`]
    /// for this variant) for uniform telemetry.
    Fresh {
        /// The frame to composite.
        frame: Arc<T>,
    },
    /// No fresh frame, but a last-good frame is held — composite it (the tile
    /// is `STALE` or `RECONNECTING`), letting the rest of the canvas continue.
    Held {
        /// The held last-good frame.
        frame: Arc<T>,
        /// The degraded state the tile is now in (`Stale`/`Reconnecting`, or
        /// `NoSignal` if a frame was ever seen but the no-signal threshold has
        /// elapsed).
        state: SourceState,
    },
    /// No usable signal: the tile has either never received a frame, or has
    /// been starved past the `nosignal` threshold and the policy is to stop
    /// holding. The compositor should render a placeholder/slate card.
    NoSignal,
}

impl<T> TileRead<T> {
    /// The [`SourceState`] this read corresponds to.
    #[must_use]
    pub fn state(&self) -> SourceState {
        match self {
            Self::Fresh { .. } => SourceState::Live,
            Self::Held { state, .. } => *state,
            Self::NoSignal => SourceState::NoSignal,
        }
    }

    /// The held/fresh frame, if any (`None` for [`TileRead::NoSignal`]).
    #[must_use]
    pub fn frame(&self) -> Option<&Arc<T>> {
        match self {
            Self::Fresh { frame } | Self::Held { frame, .. } => Some(frame),
            Self::NoSignal => None,
        }
    }
}

/// Whether a tile should keep holding its last-good frame once it crosses the
/// `nosignal` threshold, or hand back a `NoSignal` indicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum NoSignalPolicy {
    /// Stop holding once `NO_SIGNAL` is reached: [`TileStore::read`] returns
    /// [`TileRead::NoSignal`] so the compositor draws a slate card. This is the
    /// broadcast-correct default (a frozen frame for minutes is misleading).
    #[default]
    Slate,
    /// Keep holding the last-good frame even in `NO_SIGNAL` (still reports the
    /// `NoSignal` *state* via [`TileRead::Held`]). Useful for tiles where a
    /// frozen last frame is preferable to a slate.
    HoldForever,
}

/// A per-tile last-good-frame store with an attached failure-ladder state
/// machine.
///
/// Generic over the stored payload `T` (a backend frame handle, a decoded
/// surface wrapper, …). The store itself only ever holds `Arc<T>`, so cloning a
/// read is cheap and tear-free.
#[derive(Debug)]
pub struct TileStore<T> {
    timeline: AtomicU64,
    id: Arc<str>,
    slot: LatestSlot<T>,
    thresholds: TileThresholds,
    policy: NoSignalPolicy,
    /// Timeline instant of the most recent published frame, as raw nanoseconds,
    /// or [`NEVER_PUBLISHED`] until the first frame arrives. A plain atomic
    /// (not an `Arc` cell) so a reader observes it lock-free with no allocation
    /// and no extra reclamation machinery alongside the frame slot.
    last_frame_at_ns: AtomicI64,
    /// The **publish sequence** of the frame the output clock last **latched**
    /// onto (via [`read_at`](TileStore::read_at) / [`state_at`](TileStore::state_at)),
    /// or [`NO_LATCH_SEQ`] until the first latch. [`publish_arc`] prunes every
    /// ring entry whose `seq` is *strictly below* this watermark: those frames
    /// sit before the frame the compositor is showing and — output `now` being
    /// monotonic (invariant #1/#3) — can never be selected again, so dropping
    /// them collapses the ring to the latched frame plus any decode-ahead future
    /// instead of a full [`RING_CAPACITY`] backlog of dead frames (invariant #9).
    ///
    /// **Keyed on `seq`, not media time, for cross-generation safety.** The
    /// sequence is tile-global and never reset, so a newer source generation
    /// (after a reconnect re-anchors the ring to a lower media time) always
    /// carries strictly higher `seq`s than any frame an older snapshot holds. A
    /// reader still holding a superseded snapshot can therefore only ever
    /// `fetch_max` this watermark to an *old, lower* sequence — one already below
    /// the new generation's frames — so it can never make the next publish prune
    /// the reconnected generation (the cross-generation race a media-time
    /// watermark admitted). Advanced with a monotonic `fetch_max`: it never
    /// regresses, and `read_at`/`state_at` running on the single output-clock
    /// thread only push it forward.
    ///
    /// [`RING_CAPACITY`]: TileStore::RING_CAPACITY
    /// [`publish_arc`]: TileStore::publish_arc
    latch_watermark_seq: AtomicU64,
    /// A bounded, media-time-ordered ring of recently-published frames, used by
    /// [`read_at`](TileStore::read_at) to latch the frame nearest-but-not-after
    /// the output clock's instant (streaming-gotchas §1). Stored as a snapshot
    /// in a [`SwapCell`], whose publish never waits on a reader and whose
    /// load never blocks, so neither side waits on the other or on the
    /// writer's copy (invariant #1; the copy runs outside any lock, see #133):
    /// the writer copies the (≤ [`RING_CAPACITY`]) ring,
    /// appends, drops the oldest beyond capacity, and atomically swaps it in.
    ///
    /// The publish is O(capacity) copy-on-write **by design** (ADR-T009): that is
    /// what gives the binary-search read a stable, fully-ordered, torn-read-free
    /// snapshot. An in-place O(1) ring would either move O(capacity) onto this hot
    /// read path or require a seqlock that adds retry to it — the wrong trade,
    /// since the copy runs on the *sampled input thread* (never the output clock).
    ///
    /// [`RING_CAPACITY`]: TileStore::RING_CAPACITY
    ring: SwapCell<Arc<Vec<RingEntry<T>>>>,
}

fn next_timeline() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl<T> TileStore<T> {
    /// Start a separate observation timeline before an input open or seek.
    /// Does not alter the output latch or invalidate caption ownership.
    pub fn begin_timeline(&self) {
        self.timeline.store(next_timeline(), Ordering::Release);
    }

    /// Capacity of the bounded media-time ring used by
    /// [`read_at`](TileStore::read_at). Sized to absorb a producer running well
    /// ahead of a temporarily-slow output loop (drop-oldest beyond this), while
    /// staying small and bounded (invariant: queues drop, never grow).
    pub const RING_CAPACITY: usize = 256;

    /// Create an empty tile store with the given id, thresholds, and no-signal
    /// policy. Until the first [`publish`](TileStore::publish), the tile is in
    /// [`SourceState::NoSignal`].
    #[must_use]
    pub fn new(
        id: impl Into<Arc<str>>,
        thresholds: TileThresholds,
        policy: NoSignalPolicy,
    ) -> Self {
        Self {
            id: id.into(),
            timeline: AtomicU64::new(next_timeline()),
            slot: LatestSlot::new(),
            thresholds,
            policy,
            last_frame_at_ns: AtomicI64::new(NEVER_PUBLISHED),
            latch_watermark_seq: AtomicU64::new(NO_LATCH_SEQ),
            ring: SwapCell::new(Arc::new(Vec::new())),
        }
    }

    /// Create a tile store with default thresholds and the [`NoSignalPolicy::Slate`]
    /// default.
    #[must_use]
    pub fn with_defaults(id: impl Into<Arc<str>>) -> Self {
        Self::new(id, TileThresholds::default(), NoSignalPolicy::default())
    }

    /// The stable tile/source identifier.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The configured thresholds.
    #[must_use]
    pub fn thresholds(&self) -> TileThresholds {
        self.thresholds
    }

    /// Publish a fresh frame that arrived at timeline instant `at`.
    ///
    /// Non-blocking, newest-wins: any previously held frame is dropped. Records
    /// `at` as the last-fresh-frame instant, which resets the failure ladder to
    /// [`SourceState::Live`] (as observed by a subsequent [`read`](TileStore::read)
    /// at `now >= at` with `now - at < hold`).
    ///
    /// Returns the slot sequence number assigned to this frame.
    pub fn publish(&self, frame: T, at: MediaTime) -> u64 {
        self.publish_arc(Arc::new(frame), at)
    }

    /// As [`publish`](TileStore::publish), for a frame already wrapped in an
    /// [`Arc`].
    pub fn publish_arc(&self, frame: Arc<T>, at: MediaTime) -> u64 {
        self.publish_arc_with_source_time(frame, at, None)
    }

    /// Publish a frame with the media time of its actual picture. A repeated
    /// frame must retain its original source time, even at a newer output stamp.
    pub fn publish_arc_with_source_time(
        &self,
        frame: Arc<T>,
        at: MediaTime,
        source_time: Option<SourceFrameTime>,
    ) -> u64 {
        let seq = self.slot.publish_arc(Arc::clone(&frame));
        // Append to the media-time ring (drop-oldest, bounded — invariant: queues
        // drop, never grow). The ring backs the latch-on-tick `read_at`. A frame
        // whose stamp goes backwards (a discontinuity / new source generation
        // after reconnect) re-anchors the ring on itself rather than leaving a
        // stale future-stamped frame ahead of it, so sampling cannot get stuck
        // pointing past the new content.
        //
        // Publishes are single-writer per tile (one actor per source), so the
        // tail observed here is stable against other writers; only the
        // readers touch the ring concurrently, and they never mutate it.
        //
        // Frames the output clock has already advanced past are dead weight
        // (invariant #9): output `now` is monotone, so nothing whose publish `seq`
        // is strictly below the latch watermark is ever selected again. Pruning
        // them holds the ring at the latched frame + any decode-ahead future
        // rather than a full RING_CAPACITY backlog. This runs inside the existing
        // O(capacity) copy-on-write on the sampled input thread — never on the
        // output clock.
        //
        // The watermark is a publish `seq`, not a media time, so a reconnect
        // needs no special-casing here: the re-anchored generation's frames carry
        // strictly higher `seq`s than anything an old snapshot holds, so a stale
        // cross-generation `fetch_max` can only leave the watermark *below* them
        // and the filter keeps them (see the `latch_watermark_seq` field).
        let watermark_seq = self.latch_watermark_seq.load(Ordering::Relaxed);
        let entry = RingEntry {
            timeline: self.timeline.load(Ordering::Acquire),
            at,
            seq,
            frame,
            source_time,
        };
        self.ring.rcu(|current| {
            // Retain the latched boundary itself. Count before cloning so even
            // a full snapshot has space for the incoming picture without
            // cloning the evictee or growing beyond the hard ceiling.
            let history = if current.last().is_some_and(|tail| at < tail.at) {
                &[][..] // Reanchor: discard the superseded future.
            } else {
                current.as_slice()
            };
            let retained = history.iter().filter(|e| e.seq >= watermark_seq);
            let count = if watermark_seq == 0 {
                history.len()
            } else {
                retained.clone().count()
            };
            let keep = count.min(Self::RING_CAPACITY - 1);
            let mut next = Vec::with_capacity(keep + 1);
            if count == history.len() {
                next.extend_from_slice(history.get(count - keep..).unwrap_or_default());
            } else {
                next.extend(retained.skip(count - keep).cloned());
            }
            let mut new_entry = entry.clone();
            if current.last().is_some_and(|tail| {
                tail.timeline == entry.timeline
                    && (at < tail.at
                        || match (tail.source_time, source_time) {
                            (Some(a), Some(b)) => {
                                a.generation != b.generation
                                    || a.event_clock != b.event_clock
                                    || b.pts < a.pts
                            }
                            (None, None) => false,
                            _ => true,
                        })
            }) {
                self.begin_timeline();
                new_entry.timeline = self.timeline.load(Ordering::Acquire);
            }
            next.push(new_entry);
            next
        });
        // Record the arrival instant after the frame is visible in the slot, so
        // a reader that observes a fresh `last_frame_at_ns` is guaranteed to
        // also see (at least) this frame in the slot — never a newer timestamp
        // with an older/missing frame.
        self.last_frame_at_ns
            .store(at.as_nanos(), Ordering::Release);
        seq
    }

    /// The elapsed time since the last fresh frame as of `now`, or [`None`] if
    /// no frame has ever been published.
    ///
    /// Saturating: a `now` earlier than the last frame yields `0` (the
    /// monotonic-guard case), never a negative duration.
    #[must_use]
    pub fn elapsed_since_frame(&self, now: MediaTime) -> Option<MediaTime> {
        let last_ns = self.last_frame_at_ns.load(Ordering::Acquire);
        if last_ns == NEVER_PUBLISHED {
            return None;
        }
        Some(now.saturating_sub(MediaTime::from_nanos(last_ns)))
    }

    /// Whether at least one frame has ever been published into this tile.
    ///
    /// A cheap, lock-free, wait-free read of the last-frame atomic — no ring
    /// snapshot, no allocation. `false` until the first
    /// [`publish`](TileStore::publish)/[`publish_arc`](TileStore::publish_arc),
    /// `true` until [`clear`](Self::clear). The startup *prime-wait* uses this
    /// to tell a tile that has decoded its first frame from one that is still cold, so the output clock can hold
    /// its very first tick until inputs are primed-or-timed-out (without ever
    /// blocking on a dead source — the caller bounds the wait).
    #[must_use]
    pub fn is_primed(&self) -> bool {
        self.last_frame_at_ns.load(Ordering::Acquire) != NEVER_PUBLISHED
    }

    /// Return to the never-published state, dropping every retained frame. For
    /// a producer that has stopped for good: an idle source must not keep up to
    /// [`RING_CAPACITY`](Self::RING_CAPACITY) frames alive. The sequence stays
    /// monotonic, so a later producer's frames are never pruned by the old latch.
    pub fn clear(&self) {
        self.begin_timeline();
        drop(self.slot.take());
        self.ring.store(Arc::new(Vec::new()));
        self.last_frame_at_ns
            .store(NEVER_PUBLISHED, Ordering::Release);
    }

    /// The tile's **producer-liveness** [`SourceState`] as of `now`.
    ///
    /// Pure function of `now`, the *newest* published frame's instant, and the
    /// thresholds. A tile that has never received a frame is
    /// [`SourceState::NoSignal`].
    ///
    /// This measures how long since the producer *last published*, regardless of
    /// which frame the output clock is latched onto. It is the right signal for
    /// **input/decoder health** (is the source still delivering?), but it is
    /// **not** the state of the picture on screen: a producer decoding ahead can
    /// publish a frame whose source-media stamp sits in the future relative to
    /// `now`, which makes this report [`SourceState::Live`] while the *latched*
    /// frame the compositor actually draws has aged to `NO_SIGNAL`. For the
    /// state of the drawn picture — the one the compositor and telemetry should
    /// surface — use [`state_at`](TileStore::state_at) / [`read_at`](TileStore::read_at).
    #[must_use]
    pub fn state(&self, now: MediaTime) -> SourceState {
        match self.elapsed_since_frame(now) {
            Some(elapsed) => classify(elapsed, self.thresholds),
            None => SourceState::NoSignal,
        }
    }

    /// Latch onto the ring frame nearest-but-not-after `now` and advance the
    /// prune watermark to that frame's publish `seq`. **The single point at which
    /// any reader selects a frame from the ring** — [`read_at`](TileStore::read_at)
    /// and [`state_at`](TileStore::state_at) both route through it, and any future
    /// reader (e.g. a wired-up degradation sampler) MUST too.
    ///
    /// Fusing selection with the watermark advance is what makes
    /// [`publish_arc`](TileStore::publish_arc)'s prune correct *by construction*:
    /// the producer drops only entries whose `seq` is **strictly below** the
    /// watermark, so the frame this method selects — whose `seq` is written into
    /// the watermark by the `fetch_max` before it is returned — can never be
    /// pruned out from under the caller. A reader physically cannot obtain a ring
    /// frame without first protecting it.
    ///
    /// Keying on `seq` (a tile-global, never-reset order) rather than media time
    /// is what makes this safe across a reconnect: a reader holding a superseded
    /// snapshot advances the watermark only to an *old* `seq`, always below the
    /// re-anchored generation's frames, so it can never prune the new generation
    /// (see the `latch_watermark_seq` field). `fetch_max` is monotone: the
    /// watermark only ever moves forward and never regresses.
    fn latch_and_advance<'r>(
        &self,
        ring: &'r [RingEntry<T>],
        now: MediaTime,
    ) -> Option<(&'r RingEntry<T>, SourceState)> {
        let (selected, state) = latch_and_classify(ring, now, self.thresholds)?;
        self.latch_watermark_seq
            .fetch_max(selected.seq, Ordering::Relaxed);
        Some((selected, state))
    }

    /// Advance retention through an emitted output instant without returning or
    /// latching a picture. Unlike [`read_at`](TileStore::read_at), this never
    /// falls back to a future-stamped earliest entry: if no frame exists at or
    /// before `emitted`, the watermark is unchanged.
    ///
    /// Intended for a single writer that owns a bounded output history but may
    /// have no compositor reader (for example an M/E source not selected by
    /// Program). Calling this before publishing the T+1 picture at tick T lets
    /// the next publication prune frames older than the existing picture
    /// Program could select at T; it does not make that new T+1 publication
    /// visible at T. It is monotonic and lock-free, and performs only one
    /// bounded ring snapshot/search.
    pub fn prune_through(&self, emitted: MediaTime) -> bool {
        let ring = self.ring.load();
        let Some(selected) = ring.iter().rev().find(|entry| {
            entry.timeline == self.timeline.load(Ordering::Acquire) && entry.at <= emitted
        }) else {
            return false;
        };
        self.latch_watermark_seq
            .fetch_max(selected.seq, Ordering::Relaxed);
        true
    }

    /// The tile's [`SourceState`] for the frame the output clock is **latched
    /// onto** at output media time `now` (streaming-gotchas §1).
    ///
    /// Classifies on the *latched* frame's lag behind output time
    /// (`now - latched.at`), the identical rule [`read_at`](TileStore::read_at)
    /// applies to the frame it returns — they share one helper so the reported
    /// state always describes the picture actually drawn. A tile that has never
    /// received a frame (empty ring) is [`SourceState::NoSignal`].
    ///
    /// Prefer this over [`state`](TileStore::state) for telemetry and the
    /// degradation signal: an ahead-decoding source whose newest frame is
    /// future-stamped reports `LIVE` from [`state`](TileStore::state) (producer
    /// liveness) even as its on-screen picture freezes and ages — `state_at`
    /// follows the on-screen picture, so a frozen/exhausted source correctly
    /// rides `LIVE` → `STALE` → `NO_SIGNAL` as output time runs past its last
    /// frame.
    #[must_use]
    pub fn state_at(&self, now: MediaTime) -> SourceState {
        let ring = self.ring.load();
        // Route through `latch_and_advance` so a monitored-but-not-composited
        // tile (state sampled, never `read_at`) still advances the watermark and
        // bounds its ring — and so selection can never skip the watermark.
        match self.latch_and_advance(&ring, now) {
            Some((_selected, state)) => state,
            None => SourceState::NoSignal,
        }
    }

    /// Read the tile on an output tick at instant `now`.
    ///
    /// Never blocks. Returns:
    /// * [`TileRead::Fresh`] when a frame is held and the tile is `LIVE`;
    /// * [`TileRead::Held`] when a frame is held but the tile is degraded
    ///   (`STALE`/`RECONNECTING`, or `NO_SIGNAL` under
    ///   [`NoSignalPolicy::HoldForever`]);
    /// * [`TileRead::NoSignal`] when no frame is held, or the tile is
    ///   `NO_SIGNAL` under [`NoSignalPolicy::Slate`].
    #[must_use]
    pub fn read(&self, now: MediaTime) -> TileRead<T> {
        let Some(frame) = self.slot.load() else {
            // Nothing ever published (or explicitly cleared).
            return TileRead::NoSignal;
        };
        match self.state(now) {
            SourceState::Live => TileRead::Fresh { frame },
            state @ (SourceState::Stale | SourceState::Reconnecting) => {
                TileRead::Held { frame, state }
            }
            SourceState::NoSignal => match self.policy {
                NoSignalPolicy::HoldForever => TileRead::Held {
                    frame,
                    state: SourceState::NoSignal,
                },
                NoSignalPolicy::Slate => TileRead::NoSignal,
            },
            // `SourceState` is `#[non_exhaustive]`; treat any future state
            // conservatively as "no usable fresh signal".
            _ => match self.policy {
                NoSignalPolicy::HoldForever => TileRead::Held {
                    frame,
                    state: self.state(now),
                },
                NoSignalPolicy::Slate => TileRead::NoSignal,
            },
        }
    }

    /// Read the tile latched to **output media time** `now` (streaming-gotchas
    /// §1, "latch-on-tick"): selects the retained frame whose source-relative
    /// `media_time` is *nearest-but-not-after* `now`, so the tile advances exactly
    /// in step with the output clock regardless of how fast the producer decoded
    /// (a producer that ran far ahead does not race the tile; a stalled producer
    /// holds; a finite source past its end freezes on its last frame).
    ///
    /// Selection rule:
    /// * the latest entry with `entry.at <= now` (the latched frame), else
    /// * the earliest *retained* entry (the first frame's stamp may sit a touch
    ///   after the very first tick, or old entries were evicted — show content,
    ///   not a slate), else
    /// * [`TileRead::NoSignal`] when nothing has ever been published.
    ///
    /// The freshness ladder is evaluated on the *latched* frame's lag behind
    /// `now` (`now - entry.at`), so a frozen / exhausted source correctly ages
    /// into `STALE` → `NO_SIGNAL` as output time runs on past its last frame,
    /// while a source tracking output time stays `LIVE`.
    ///
    /// Never blocks: it reads an atomic snapshot of the bounded ring.
    #[must_use]
    pub fn read_at(&self, now: MediaTime) -> TileRead<T> {
        self.read_at_with_source_time(now).0
    }

    /// Select the picture and its immutable source timestamp in one ring read.
    /// No source timestamp means captions must remain hidden, not follow output time.
    #[must_use]
    pub fn read_at_with_source_time(
        &self,
        now: MediaTime,
    ) -> (TileRead<T>, Option<SourceFrameTime>) {
        let ring = self.ring.load();
        // Selecting the latched frame also advances the prune watermark (see
        // `latch_and_advance`), so the producer's next publish can drop consumed
        // past frames (invariant #9) without ever dropping this one. The only new
        // per-tick cost on the read path is that one relaxed-atomic `fetch_max` —
        // no lock, no allocation.
        let Some((selected, state)) = self.latch_and_advance(&ring, now) else {
            return (TileRead::NoSignal, None);
        };
        let frame = Arc::clone(&selected.frame);
        let source_time = selected.source_time;
        let read = match state {
            SourceState::Live => TileRead::Fresh { frame },
            SourceState::Stale | SourceState::Reconnecting => TileRead::Held { frame, state },
            SourceState::NoSignal => match self.policy {
                NoSignalPolicy::HoldForever => TileRead::Held {
                    frame,
                    state: SourceState::NoSignal,
                },
                NoSignalPolicy::Slate => TileRead::NoSignal,
            },
            // `SourceState` is `#[non_exhaustive]`; treat any future state
            // conservatively (mirror `read`).
            _ => match self.policy {
                NoSignalPolicy::HoldForever => TileRead::Held { frame, state },
                NoSignalPolicy::Slate => TileRead::NoSignal,
            },
        };
        let source_time = if read.frame().is_some() {
            source_time
        } else {
            None
        };
        (read, source_time)
    }

    /// Observe the producer tail without latching ahead of the output. Only
    /// the last *emitted* tick can prune history, including preview-only tiles.
    /// A heartbeat that republishes the same allocation is not a new picture.
    /// The preceding tail is retained across normal prune (including when
    /// the output has already latched it). No hash, allocation or producer work.
    #[must_use]
    pub fn latest_preview(
        &self,
        emitted: Option<MediaTime>,
    ) -> Option<(Arc<T>, Option<MediaTime>)> {
        self.preview_entry(emitted, false)
            .map(|(picture, stamp, _)| (picture, stamp))
    }

    /// Pair the exact observation with its original clock identity if available.
    /// A held picture is never eligible for a new indexed observation.
    #[must_use]
    pub fn vision_picture(
        &self,
        emitted: Option<MediaTime>,
    ) -> Option<(Arc<T>, MediaTime, Option<u64>)> {
        let (picture, stamp, generation) = self.preview_entry(Some(emitted?), true)?;
        Some((picture, stamp?, generation))
    }

    fn preview_entry(
        &self,
        emitted: Option<MediaTime>,
        require_live: bool,
    ) -> Option<(Arc<T>, Option<MediaTime>, Option<u64>)> {
        let ring = self.ring.load();
        if let Some(pts) = emitted {
            let _ = self.latch_and_advance(&ring, pts);
        }
        let (entry, earlier) = ring.split_last()?;
        if require_live
            && (entry.timeline != self.timeline.load(Ordering::Acquire)
                || !matches!(
                    classify(emitted?.saturating_sub(entry.at), self.thresholds),
                    SourceState::Live
                ))
        {
            return None;
        }
        let held = earlier
            .last()
            .is_some_and(|prev| Arc::ptr_eq(&prev.frame, &entry.frame));
        let stamp = (!held).then(|| entry.source_time.map_or(entry.at, |source| source.pts));
        Some((
            Arc::clone(&entry.frame),
            stamp,
            entry.source_time.map(|_| entry.timeline),
        ))
    }

    /// Ordinary preview preserves the held/slate policy without advancing time
    /// on behalf of the compositor.
    #[must_use]
    pub fn peek_picture(&self, now: MediaTime) -> Option<Arc<T>> {
        let ring = self.ring.load();
        let (entry, state) = latch_and_classify(&ring, now, self.thresholds)?;
        (matches!(
            state,
            SourceState::Live | SourceState::Stale | SourceState::Reconnecting
        ) || matches!(self.policy, NoSignalPolicy::HoldForever))
        .then(|| Arc::clone(&entry.frame))
    }

    /// The source timestamp of the frame [`read_at_with_source_time`] would
    /// latch at `now`, **without** advancing the prune watermark (slice F
    /// #345: an off-clock subtitle sampler must observe the selection the
    /// compositor makes, never change what the producer may prune). `None`
    /// when no frame would be drawn (empty ring, slate) or the frame carries
    /// no source time.
    ///
    /// [`read_at_with_source_time`]: TileStore::read_at_with_source_time
    #[must_use]
    pub fn peek_at_with_source_time(&self, now: MediaTime) -> Option<SourceFrameTime> {
        let ring = self.ring.load();
        let (selected, state) = latch_and_classify(&ring, now, self.thresholds)?;
        // Mirror `read_at_with_source_time`: a frame is drawn when the tile is
        // live/held, or under hold-forever whatever its state.
        let drawn = matches!(
            state,
            SourceState::Live | SourceState::Stale | SourceState::Reconnecting
        ) || matches!(self.policy, NoSignalPolicy::HoldForever);
        if drawn {
            selected.source_time
        } else {
            None
        }
    }

    /// The most recent slot sequence number (`0` if nothing published).
    #[must_use]
    pub fn sequence(&self) -> u64 {
        self.slot.sequence()
    }

    /// Borrow the underlying latest-value slot (e.g. to share a reader handle).
    #[must_use]
    pub fn slot(&self) -> &LatestSlot<T> {
        &self.slot
    }

    /// The number of frames currently retained in the media-time ring.
    ///
    /// Introspection for bounded-memory tests and soak gates (invariant #9): the
    /// ring must not accumulate frames the output clock has already advanced
    /// past. Hidden from the public docs — it exposes an internal buffer's
    /// occupancy, not a stable API contract.
    #[doc(hidden)]
    #[must_use]
    pub fn retained_frames(&self) -> usize {
        self.ring.load().len()
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn prune_through_never_latches_future_fallback_and_handles_equal_or_older_cutoff() {
        let store = TileStore::with_defaults("layout:test");
        let t0 = MediaTime::from_nanos(0);
        let t1 = MediaTime::from_nanos(40);
        let t2 = MediaTime::from_nanos(80);
        store.publish(10, t1);
        assert!(!store.prune_through(t0), "future-only ring must not latch");
        assert_eq!(
            store.latch_watermark_seq.load(Ordering::Relaxed),
            NO_LATCH_SEQ
        );
        store.publish(11, t1); // Equal stamps select the newest publication.
        assert!(store.prune_through(t1));
        let watermark = store.latch_watermark_seq.load(Ordering::Relaxed);
        assert_eq!(watermark, 2);
        assert!(!store.prune_through(t0)); // No eligible stamp; cutoff cannot regress.
        assert_eq!(store.latch_watermark_seq.load(Ordering::Relaxed), watermark);
        store.publish(12, t2);
        assert_eq!(store.retained_frames(), 2);
    }

    #[test]
    fn prune_through_ignores_old_timeline_and_tracks_backwards_reanchor() {
        let store = TileStore::with_defaults("layout:reanchor");
        let t0 = MediaTime::from_nanos(0);
        let t1 = MediaTime::from_nanos(40);
        let t2 = MediaTime::from_nanos(80);
        store.publish(1, t0);
        store.publish(2, t1);
        store.begin_timeline();

        // A cutoff matching only old-timeline entries must not advance the
        // writer watermark before the new timeline has published anything.
        assert!(!store.prune_through(t2));
        assert_eq!(
            store.latch_watermark_seq.load(Ordering::Relaxed),
            NO_LATCH_SEQ
        );
        // begin_timeline fences selection but leaves the old snapshot alive;
        // the first backwards-stamped publication physically reanchors it.
        assert_eq!(store.retained_frames(), 2);

        store.publish(3, t0);
        store.publish(4, t1);
        assert!(store.prune_through(t0));
        assert_eq!(store.latch_watermark_seq.load(Ordering::Relaxed), 3);
        assert_eq!(store.retained_frames(), 2);
        assert!(store.prune_through(t1));
        assert_eq!(store.latch_watermark_seq.load(Ordering::Relaxed), 4);
        assert_eq!(store.retained_frames(), 2);

        // A backwards stamp starts another timeline; old high-time frames are
        // discarded, and the current-timeline frame is the only eligible one.
        store.publish(5, t0);
        assert_eq!(store.retained_frames(), 1);
        assert!(store.prune_through(t0));
        assert_eq!(store.latch_watermark_seq.load(Ordering::Relaxed), 5);
        assert_eq!(store.read_at(t0).frame().map(|frame| **frame), Some(5));
    }

    #[test]
    fn retained_history_matches_clone_then_prune_across_reconnects() {
        let store = TileStore::with_defaults("camera");
        let mut model = Vec::<(u64, i64, MediaTime, SourceFrameTime)>::new();
        let mut watermark = 0;
        let mut held = Vec::new();
        for i in 0..4096_i64 {
            let pos = i % 512;
            let at = MediaTime::from_nanos(pos / 2 * 2);
            let source = SourceFrameTime {
                pts: MediaTime::from_nanos(pos % 379),
                generation: i.unsigned_abs() / 512,
                event_clock: None,
            };
            let seq = store.publish_arc_with_source_time(Arc::new(i), at, Some(source));
            if model.last().is_some_and(|tail| at < tail.2) {
                model.clear();
            }
            model.retain(|e| e.0 >= watermark);
            model.push((seq, i, at, source));
            model.drain(..model.len().saturating_sub(TileStore::<i64>::RING_CAPACITY));
            let ring = store.ring.load();
            assert!(ring.capacity() <= TileStore::<i64>::RING_CAPACITY);
            assert!(ring
                .iter()
                .map(|e| (e.seq, *e.frame, e.at, e.source_time))
                .eq(model.iter().map(|e| (e.0, e.1, e.2, Some(e.3)))));
            if pos == 290 {
                held.push((ring, model.clone()));
            }
            let now = MediaTime::from_nanos(if pos < 300 { 0 } else { pos - 7 });
            let expected = model
                .iter()
                .rev()
                .find(|e| e.2 <= now)
                .or_else(|| model.first())
                .expect("just published");
            watermark = watermark.max(expected.0);
            let (read, stamp) = store.read_at_with_source_time(now);
            assert_eq!(read.frame().map(|f| **f), Some(expected.1));
            assert_eq!(stamp, Some(expected.3));
            assert_eq!(store.latch_watermark_seq.load(Ordering::Relaxed), watermark);
        }
        assert_eq!(held.len(), 8);
        for (ring, old) in held {
            assert_eq!(ring.len(), TileStore::<i64>::RING_CAPACITY);
            assert!(ring
                .iter()
                .map(|e| (e.seq, *e.frame, e.at, e.source_time))
                .eq(old.iter().map(|e| (e.0, e.1, e.2, Some(e.3)))));
        }
    }

    #[test]
    fn publication_cost_across_64_sources() {
        let cap = TileStore::<i64>::RING_CAPACITY;
        let mut excess = 0;
        for (name, depth, keep, rounds) in [
            ("empty", 0, 0, 64),
            ("paced", 2, 1, 64),
            ("full", cap, cap - 1, 64),
            ("catchup", cap, 1, 1),
        ] {
            let stores: Vec<_> = (0..64)
                .map(|_| TileStore::with_defaults("camera"))
                .collect();
            let start = i64::try_from(depth).expect("small ring");
            for s in &stores {
                for i in 0..start {
                    s.publish(i, MediaTime::from_nanos(i));
                }
            }
            let mut ns = Vec::with_capacity(stores.len() * rounds);
            let mut count = 0;
            let mut bytes = 0;
            ENTRY_CLONES.set(0);
            for i in 0..rounds {
                let tick = start + i64::try_from(i).expect("small sample");
                let at = MediaTime::from_nanos(tick);
                for s in &stores {
                    if depth == 0 {
                        s.clear();
                    }
                    if keep == 1 {
                        let _ = s.read_at(MediaTime::from_nanos(tick - 1));
                    }
                    assert_eq!(s.retained_frames(), depth);
                }
                let frame = Arc::new(tick);
                let used = allocation_counter::measure(|| {
                    for s in &stores {
                        let now = std::time::Instant::now();
                        s.publish_arc(Arc::clone(&frame), at);
                        ns.push(now.elapsed().as_nanos());
                    }
                });
                count += used.count_total;
                bytes += used.bytes_total;
                for s in &stores {
                    assert_eq!(s.retained_frames(), keep + 1);
                    assert_eq!(s.ring.load().last().map(|e| *e.frame), Some(tick));
                }
            }
            ns.sort_unstable();
            let q = |p: usize| {
                ns.get((p * ns.len()).div_ceil(1000) - 1)
                    .expect("nonempty sample")
            };
            let clones = ENTRY_CLONES.get();
            writeln!(std::io::stderr().lock(),"history {name} n={} count={count} bytes={bytes} clones={clones} p50={} p99={} p999={}",ns.len(),q(500),q(990),q(999)).expect("report");
            let expected = ns.len() * (keep + 1);
            assert!(clones >= expected);
            excess += clones - expected;
        }
        assert_eq!(excess, 0, "only clone surviving references");
    }
}

#[cfg(test)]
mod event_clock_tests {
    use super::*;

    #[test]
    fn vision_excludes_dead_sources_and_separates_reconnects_and_loops() {
        let store = TileStore::with_defaults("camera");
        let publish = |index: i64, pts: i64| {
            let at = MediaTime::from_nanos(index * 40_000_000);
            store.publish_arc_with_source_time(
                Arc::new(index),
                at,
                Some(SourceFrameTime {
                    pts: MediaTime::from_nanos(pts),
                    generation: 3,
                    event_clock: None,
                }),
            );
            store
                .vision_picture(Some(at))
                .and_then(|(_, _, epoch)| epoch)
        };
        let first = publish(1, 0);
        assert!(first.is_some());
        assert_eq!(first, publish(2, 40));
        let looped = publish(3, 0);
        assert_ne!(first, looped);
        store.begin_timeline();
        assert!(store
            .vision_picture(Some(MediaTime::from_nanos(120_000_000)))
            .is_none());
        let reconnected = publish(4, 50);
        assert_ne!(looped, reconnected);
        assert!(store.vision_picture(None).is_none());
        assert!(store
            .vision_picture(Some(MediaTime::from_nanos(10_000_000_000)))
            .is_none());
        assert_eq!(
            store
                .peek_at_with_source_time(MediaTime::from_nanos(160_000_000))
                .map(|t| t.generation),
            Some(3)
        );
    }

    #[test]
    fn preview_only_prunes_to_emitted_time_and_rejects_retimed_progress() {
        let store = TileStore::with_defaults("late");
        let paused = SourceFrameTime {
            pts: MediaTime::from_nanos(123),
            generation: 1,
            event_clock: None,
        };
        for n in 1..=10_000_i64 {
            let now = MediaTime::from_nanos(n * 40_000_000);
            store.publish_arc_with_source_time(Arc::new(n), now, Some(paused));
            // 25 fps source, one observation each second, no other consumer.
            if n % 25 == 0 {
                assert_eq!(
                    store.latest_preview(Some(now)),
                    Some((Arc::new(n), Some(paused.pts)))
                );
            }
            assert!(store.retained_frames() <= 26);
        }
    }

    #[test]
    fn preview_stamp_soak_preserves_the_engine_latch_across_stalls_and_late_sources() {
        let store = TileStore::with_defaults("camera");
        let reference = TileStore::with_defaults("reference");
        let mut latest = None;
        for n in 1..=10_000_i64 {
            let now = MediaTime::from_nanos(n * 20_000_000);
            if n % 500 < 250 {
                let stamp = MediaTime::from_nanos(n * 20_000_000 + 200_000_000);
                store.publish(n, stamp);
                reference.publish(n, stamp);
                latest = Some((Arc::new(n), Some(stamp)));
            }
            let before = store.latch_watermark_seq.load(Ordering::Relaxed);
            assert_eq!(store.latest_preview(None), latest);
            let _ = store.peek_picture(MediaTime::from_nanos(now.as_nanos() + 30_000_000_000));
            assert_eq!(store.latch_watermark_seq.load(Ordering::Relaxed), before);
            assert_eq!(store.read_at(now).frame(), reference.read_at(now).frame());
            assert!(store.retained_frames() <= TileStore::<i64>::RING_CAPACITY);
        }
        store.clear();
        assert!(store.latest_preview(None).is_none());
        store.publish(7, MediaTime::ZERO);
        assert_eq!(
            store.latest_preview(None),
            Some((Arc::new(7), Some(MediaTime::ZERO)))
        );
    }

    #[test]
    fn selected_frame_retains_event_identity_across_mapping_change_and_reconnect() {
        let store = TileStore::with_defaults("camera");
        let old = SourceFrameTime {
            pts: MediaTime::from_nanos(42),
            generation: 7,
            event_clock: Some(EventClockContext {
                connection_epoch: 10,
                mapping_generation: 1,
            }),
        };
        let remapped = SourceFrameTime {
            event_clock: Some(EventClockContext {
                connection_epoch: 10,
                mapping_generation: 2,
            }),
            ..old
        };
        store.publish_arc_with_source_time(Arc::new(1), MediaTime::ZERO, Some(old));
        store.publish_arc_with_source_time(Arc::new(2), MediaTime::from_nanos(100), Some(remapped));
        // The latest producer mapping must not replace the selected old frame's context.
        let (held, selected) = store.read_at_with_source_time(MediaTime::from_nanos(50));
        assert_eq!(**held.frame().unwrap(), 1);
        assert_eq!(selected, Some(old));
        assert_eq!(
            store.read_at_with_source_time(MediaTime::from_nanos(100)).1,
            Some(remapped)
        );
        assert_eq!(
            old.generation, remapped.generation,
            "caption lifecycle is unchanged"
        );
        assert_ne!(old, remapped);

        let reconnected = SourceFrameTime {
            generation: 8,
            event_clock: Some(EventClockContext {
                connection_epoch: 11,
                mapping_generation: 1,
            }),
            ..old
        };
        store.publish_arc_with_source_time(Arc::new(3), MediaTime::ZERO, Some(reconnected));
        assert_eq!(
            store.read_at_with_source_time(MediaTime::ZERO).1,
            Some(reconnected)
        );
        assert_eq!(old.pts, reconnected.pts);
        assert_ne!(old.event_clock, reconnected.event_clock);
        assert_eq!(
            selected,
            Some(old),
            "an already latched frame stays immutable"
        );
    }

    #[test]
    fn peek_selects_like_read_at_without_advancing_the_watermark() {
        let store = TileStore::with_defaults("camera");
        let at = |ns: i64| SourceFrameTime {
            pts: MediaTime::from_nanos(ns),
            generation: 3,
            event_clock: None,
        };
        store.publish_arc_with_source_time(Arc::new(1), MediaTime::ZERO, Some(at(10)));
        store.publish_arc_with_source_time(Arc::new(2), MediaTime::from_nanos(100), Some(at(20)));
        let watermark = || store.latch_watermark_seq.load(Ordering::Relaxed);
        let before = watermark();
        assert_eq!(
            store.peek_at_with_source_time(MediaTime::from_nanos(50)),
            Some(at(10))
        );
        assert_eq!(
            store.peek_at_with_source_time(MediaTime::from_nanos(150)),
            Some(at(20))
        );
        assert_eq!(
            watermark(),
            before,
            "a peek never moves the prune watermark"
        );
        // The same selection the latching read makes.
        assert_eq!(
            store.read_at_with_source_time(MediaTime::from_nanos(50)).1,
            Some(at(10))
        );
        assert_ne!(watermark(), before, "the latching read does");
        let empty: TileStore<u32> = TileStore::with_defaults("idle");
        assert_eq!(empty.peek_at_with_source_time(MediaTime::ZERO), None);
    }

    #[test]
    fn unsupported_event_clock_preserves_caption_time() {
        let store = TileStore::with_defaults("camera");
        let captions_only = SourceFrameTime {
            pts: MediaTime::from_nanos(42),
            generation: 7,
            event_clock: None,
        };
        store.publish_arc_with_source_time(Arc::new(1), MediaTime::ZERO, Some(captions_only));
        assert_eq!(
            store.read_at_with_source_time(MediaTime::ZERO).1,
            Some(captions_only)
        );
        store.publish(2, MediaTime::from_nanos(100));
        assert_eq!(
            store.read_at_with_source_time(MediaTime::from_nanos(100)).1,
            None
        );
    }
}

#[cfg(test)]
mod cross_generation_watermark_race {
    //! Regression: a reader holding a *superseded* ring snapshot must not be able
    //! to corrupt the prune watermark of the generation that replaced it.
    //!
    //! The race (found by the ADR-T009 data-plane review): a reader
    //! ([`read_at`](TileStore::read_at) / [`state_at`](TileStore::state_at))
    //! *loads* the ring snapshot and *then* advances the prune watermark from the
    //! frame it selected. If a reconnect (a backwards re-anchor to a fresh, LOW
    //! media-time generation) lands in between, a reader still holding the OLD,
    //! HIGH media-time snapshot advances the watermark to an old high value —
    //! **after** the re-anchor. A watermark keyed on media time then lets the
    //! next forward publish on the new generation prune that generation's own
    //! frames as "older than the (stale) watermark", dropping the boundary frame
    //! the compositor is showing (invariant #2 / #9).
    //!
    //! The two barriers force exactly that interleaving deterministically —
    //! `publish(reconnect)` → stale `latch_and_advance` → `publish(forward)` —
    //! rather than relying on a flaky stress loop to hit the narrow window.
    use std::sync::{Arc, Barrier};
    use std::thread;

    use multiview_core::time::MediaTime;

    use super::{NoSignalPolicy, TileStore, TileThresholds};

    const SEC: i64 = 1_000_000_000;
    const MS: i64 = 1_000_000;

    #[test]
    fn stale_reader_cannot_prune_the_reconnected_generation() {
        // Holds frames forever, so pruning — not the failure ladder — is what
        // this probes.
        let s: Arc<TileStore<u32>> = Arc::new(TileStore::new(
            "t",
            TileThresholds::default(),
            NoSignalPolicy::HoldForever,
        ));

        // Generation G0, stamped HIGH on the media timeline (10s, 11s).
        s.publish(1_u32, MediaTime::from_nanos(10 * SEC));
        s.publish(2_u32, MediaTime::from_nanos(11 * SEC));

        let captured = Arc::new(Barrier::new(2)); // reader has loaded the G0 snapshot
        let reconnected = Arc::new(Barrier::new(2)); // producer has re-anchored to G1

        let reader = {
            let s = Arc::clone(&s);
            let captured = Arc::clone(&captured);
            let reconnected = Arc::clone(&reconnected);
            thread::spawn(move || {
                // Load the G0 (high-time) snapshot BEFORE the reconnect — exactly
                // what a reader does at the top of `read_at`.
                let g0 = s.ring.load();
                captured.wait();
                // Wait until the producer has re-anchored to the new LOW
                // generation, then advance the watermark from the STALE snapshot
                // (the second half of `read_at`, now a generation behind).
                reconnected.wait();
                let _ = s.latch_and_advance(g0.as_slice(), MediaTime::from_nanos(11 * SEC));
            })
        };

        // Producer: wait for the reader to capture G0, then re-anchor to a fresh
        // LOW generation with a backwards stamp at t=0.
        captured.wait();
        s.publish(100_u32, MediaTime::from_nanos(0));
        reconnected.wait();
        // The stale cross-generation watermark advance must be visible before the
        // forward publish that would act on it (thread join = happens-before).
        reader.join().expect("reader thread panicked");

        // The next forward publish on the NEW generation. A media-time watermark
        // polluted with the stale 11s latch prunes this generation's boundary
        // frame (frame 100 @ t=0) as "older than 11s".
        s.publish(101_u32, MediaTime::from_nanos(40 * MS));

        // The reconnected generation's boundary frame MUST survive: a read at its
        // instant returns frame 100, not the later 101 (nor a slate).
        assert_eq!(
            s.read_at(MediaTime::from_nanos(0)).frame().map(|f| **f),
            Some(100),
            "a stale cross-generation watermark advance must not prune the reconnected boundary frame"
        );
        assert_eq!(
            s.read_at(MediaTime::from_nanos(40 * MS))
                .frame()
                .map(|f| **f),
            Some(101),
        );
    }
}
