//! Program tick **lateness** (ADR-0108 §10, the Program protection bound):
//! emit time minus the tick's deadline, measured where the runtime publishes a
//! fresh or repeated tick.
//!
//! Wait-free on the clock (invariant #1): recording is a handful of
//! `fetch_add`/`fetch_max` on fixed atomics — no allocation, no lock, no
//! syscall beyond the time source read the loop already makes. Readers on
//! other threads take a [`LatenessSnapshot`] (cumulative counters); windowed
//! percentiles are the difference of two snapshots.
//!
//! Two bucket sets are reported (#311). The **coarse** set
//! ([`LATENESS_EDGES_NS`], 0.5 ms .. 66.8 ms) is the original ADR-0108 §10
//! histogram, kept byte-for-byte so existing readers do not change. The
//! **fine** set ([`FINE_LATENESS_EDGES_NS`]) adds 0.05, 0.1 and 0.25 ms edges
//! below 0.5 ms so a sub-millisecond improvement of the clock thread is
//! measurable. Only the fine buckets are stored; the coarse buckets are
//! derived from them at snapshot time (every coarse edge is also a fine edge),
//! so recording still touches exactly one bucket.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Upper bucket edges in nanoseconds: 0.5, 1, 2, 4, 8, 16.7, 33.4, 66.8 ms;
/// a final overflow bucket holds everything later.
pub const LATENESS_EDGES_NS: [u64; 8] = [
    500_000, 1_000_000, 2_000_000, 4_000_000, 8_000_000, 16_700_000, 33_400_000, 66_800_000,
];
/// Buckets: one per edge plus the overflow.
pub const LATENESS_BUCKETS: usize = LATENESS_EDGES_NS.len() + 1;

/// Fine upper bucket edges in nanoseconds: 0.05, 0.1, 0.25, then every
/// coarse edge (0.5 .. 66.8 ms); a final overflow bucket follows.
pub const FINE_LATENESS_EDGES_NS: [u64; 11] = [
    50_000, 100_000, 250_000, 500_000, 1_000_000, 2_000_000, 4_000_000, 8_000_000, 16_700_000,
    33_400_000, 66_800_000,
];
/// Fine buckets: one per fine edge plus the overflow.
pub const FINE_LATENESS_BUCKETS: usize = FINE_LATENESS_EDGES_NS.len() + 1;

/// How many leading fine buckets merge into the first coarse bucket (the fine
/// edges below and at 0.5 ms). Every later fine bucket maps 1:1.
const FINE_BELOW_FIRST_COARSE: usize = FINE_LATENESS_BUCKETS - LATENESS_BUCKETS + 1;

/// The shared wait-free histogram.
#[derive(Debug, Default)]
pub struct TickLateness {
    fine: [AtomicU64; FINE_LATENESS_BUCKETS],
    count: AtomicU64,
    sum_ns: AtomicU64,
    max_ns: AtomicU64,
    /// The watched tally, one word so a reader can never tear it: each tick
    /// recorded under the watch adds `1 << 32` (watched ticks, high half)
    /// plus 1 when it is at least `over_ns` late (low half), in ONE
    /// `fetch_add`. Wraps modulo 2^64; a window difference of under 2^32
    /// ticks (4.5 years at 30 fps) is exact (see [`Tally`]). Never reset.
    tally: AtomicU64,
    /// The exact threshold `over` counts against; 0 = not watched yet. Set
    /// once.
    over_ns: AtomicU64,
}

/// A point-in-time copy of [`TickLateness`] (cumulative).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LatenessSnapshot {
    /// Per-bucket counts (edges [`LATENESS_EDGES_NS`], then overflow).
    pub buckets: [u64; LATENESS_BUCKETS],
    /// Per-bucket counts on the fine edges ([`FINE_LATENESS_EDGES_NS`], then
    /// overflow). Sums to the same total as [`Self::buckets`].
    pub fine_buckets: [u64; FINE_LATENESS_BUCKETS],
    /// Ticks recorded.
    pub count: u64,
    /// Sum of lateness, nanoseconds.
    pub sum_ns: u64,
    /// Largest lateness seen, nanoseconds (cumulative, never windowed).
    pub max_ns: u64,
    /// The watched tally word (see [`Self::watched`] and [`Self::over`]).
    pub tally: Tally,
    /// The exact threshold `over` counts against (`None`: not watched).
    pub over_ns: Option<u64>,
}

/// The packed watched tally: watched ticks in the high 32 bits, ticks at
/// least the threshold late in the low 32, modulo 2^64. A difference of two
/// tallies (wrapping) holds the window's exact counts while the window has
/// under 2^32 ticks, because the over count never exceeds the tick count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally(pub u64);

impl Tally {
    /// One watched tick (high half).
    const TICK: u64 = 1 << 32;
    /// Window tick counts at or above this are not exact in the tally.
    pub const EXACT_BELOW: u64 = 1 << 32;

    /// The window `self - earlier`.
    #[must_use]
    pub const fn since(self, earlier: Self) -> Self {
        Self(self.0.wrapping_sub(earlier.0))
    }

    /// Watched ticks (of a window difference).
    #[must_use]
    pub const fn watched(self) -> u64 {
        self.0 >> 32
    }

    /// Ticks at least the threshold late (of a window difference).
    #[must_use]
    pub const fn over(self) -> u64 {
        self.0 & 0xFFFF_FFFF
    }
}

impl TickLateness {
    /// A fresh shared histogram.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record one tick emitted at `now_ns` against `deadline_ns`. Early emits
    /// count as zero lateness. Wait-free.
    pub fn record(&self, now_ns: i64, deadline_ns: i64) {
        let late = u64::try_from(now_ns.saturating_sub(deadline_ns)).unwrap_or(0);
        let index = FINE_LATENESS_EDGES_NS
            .iter()
            .position(|edge| late <= *edge)
            .unwrap_or(FINE_LATENESS_EDGES_NS.len());
        if let Some(bucket) = self.fine.get(index) {
            bucket.fetch_add(1, Ordering::Relaxed);
        }
        self.sum_ns.fetch_add(late, Ordering::Relaxed);
        self.max_ns.fetch_max(late, Ordering::Relaxed);
        let over_ns = self.over_ns.load(Ordering::Relaxed);
        if over_ns > 0 {
            self.tally
                .fetch_add(Tally::TICK + u64::from(late >= over_ns), Ordering::Relaxed);
        }
        self.count.fetch_add(1, Ordering::Release);
    }

    /// Count, exactly, the ticks at least `threshold_ns` late from now on (the
    /// buckets only resolve a quantile to a bucket edge: at 29.97 fps half a
    /// tick is 16.683 ms, inside the bucket whose edge is 16.7 ms).
    ///
    /// Set once: the first non-zero threshold wins and the count is never
    /// reset, so no increment counted under it can be lost to a concurrent
    /// re-watch. Returns whether `threshold_ns` is the watched threshold.
    /// A window spanning the start of the watch is undecided
    /// ([`LatenessSnapshot::quantile_exceeds`]). Wait-free.
    pub fn watch_over_ns(&self, threshold_ns: u64) -> bool {
        if threshold_ns == 0 {
            return false;
        }
        match self
            .over_ns
            .compare_exchange(0, threshold_ns, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => true,
            Err(current) => current == threshold_ns,
        }
    }

    /// The cumulative counters now.
    #[must_use]
    pub fn snapshot(&self) -> LatenessSnapshot {
        let count = self.count.load(Ordering::Acquire);
        let mut fine_buckets = [0; FINE_LATENESS_BUCKETS];
        for (out, bucket) in fine_buckets.iter_mut().zip(&self.fine) {
            *out = bucket.load(Ordering::Relaxed);
        }
        LatenessSnapshot {
            buckets: coarse_of(&fine_buckets),
            fine_buckets,
            count,
            sum_ns: self.sum_ns.load(Ordering::Relaxed),
            max_ns: self.max_ns.load(Ordering::Relaxed),
            tally: Tally(self.tally.load(Ordering::Relaxed)),
            over_ns: Some(self.over_ns.load(Ordering::Relaxed)).filter(|ns| *ns > 0),
        }
    }
}

/// Fold the fine buckets into the coarse ones: the fine buckets at and below
/// 0.5 ms sum into coarse bucket 0, every later fine bucket maps 1:1.
fn coarse_of(fine: &[u64; FINE_LATENESS_BUCKETS]) -> [u64; LATENESS_BUCKETS] {
    let mut coarse = [0u64; LATENESS_BUCKETS];
    for (index, count) in fine.iter().enumerate() {
        let target = index.saturating_sub(FINE_BELOW_FIRST_COARSE - 1);
        if let Some(slot) = coarse.get_mut(target) {
            *slot = slot.saturating_add(*count);
        }
    }
    coarse
}

/// The per-tick phase histograms of the Program loop (#311 reopen): where a
/// tick's emit lateness comes from. Each is a [`TickLateness`] recording a
/// duration (`record(end, start)`), so they share its fine buckets.
///
/// * `wake` — time right after the pacer's wait returns, minus the tick's
///   deadline (OS wake latency plus any CPU-starvation of the clock thread).
/// * `compose` — the whole fresh-tick body: the frame-boundary control hook
///   (`before_compose`) through `publish_state`. Emit lateness of a fresh
///   tick is roughly `wake + compose`.
/// * `hook`, `composite`, `after`, `project` — the four parts of `compose`:
///   `before_compose`, `CompositorDrive::compose`, `after_compose`, and the
///   state projection plus `publish_state`.
///
/// Recording is a time-source read plus a few relaxed atomics per phase — no
/// lock, no allocation (invariant #1).
#[derive(Debug, Default)]
pub struct TickPhases {
    /// Wake lateness: wait return minus deadline.
    pub wake: TickLateness,
    /// `before_compose` through `publish_state`.
    pub compose: TickLateness,
    /// `before_compose` (the frame-boundary control hook).
    pub hook: TickLateness,
    /// `CompositorDrive::compose` (sample + composite).
    pub composite: TickLateness,
    /// `after_compose` (switcher commit, preview tap, routing aux offer).
    pub after: TickLateness,
    /// The state projection (`state_of`) plus `publish_state`.
    pub project: TickLateness,
}

/// A point-in-time copy of [`TickPhases`] (cumulative).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhasesSnapshot {
    /// See [`TickPhases::wake`].
    pub wake: LatenessSnapshot,
    /// See [`TickPhases::compose`].
    pub compose: LatenessSnapshot,
    /// See [`TickPhases::hook`].
    pub hook: LatenessSnapshot,
    /// See [`TickPhases::composite`].
    pub composite: LatenessSnapshot,
    /// See [`TickPhases::after`].
    pub after: LatenessSnapshot,
    /// See [`TickPhases::project`].
    pub project: LatenessSnapshot,
}

impl TickPhases {
    /// A fresh shared set.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The cumulative counters now.
    #[must_use]
    pub fn snapshot(&self) -> PhasesSnapshot {
        PhasesSnapshot {
            wake: self.wake.snapshot(),
            compose: self.compose.snapshot(),
            hook: self.hook.snapshot(),
            composite: self.composite.snapshot(),
            after: self.after.snapshot(),
            project: self.project.snapshot(),
        }
    }
}

impl PhasesSnapshot {
    /// The counts recorded since `earlier` (a window).
    #[must_use]
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            wake: self.wake.since(&earlier.wake),
            compose: self.compose.since(&earlier.compose),
            hook: self.hook.since(&earlier.hook),
            composite: self.composite.since(&earlier.composite),
            after: self.after.since(&earlier.after),
            project: self.project.since(&earlier.project),
        }
    }
}

/// The upper edge (ns) of the bucket holding quantile `permille`/1000 over
/// `buckets` with upper `edges` (the last bucket is the overflow).
fn quantile_over(buckets: &[u64], edges: &[u64], permille: u64) -> Option<u64> {
    let total: u64 = buckets.iter().sum();
    if total == 0 {
        return None;
    }
    let rank = total
        .saturating_mul(permille.min(1000))
        .div_ceil(1000)
        .max(1);
    let mut seen = 0u64;
    for (index, count) in buckets.iter().enumerate() {
        seen = seen.saturating_add(*count);
        if seen >= rank {
            return Some(edges.get(index).copied().unwrap_or(u64::MAX));
        }
    }
    Some(u64::MAX)
}

impl LatenessSnapshot {
    /// The counts recorded since `earlier` (a window).
    #[must_use]
    pub fn since(&self, earlier: &Self) -> Self {
        let mut buckets = [0; LATENESS_BUCKETS];
        for ((out, now), then) in buckets.iter_mut().zip(&self.buckets).zip(&earlier.buckets) {
            *out = now.saturating_sub(*then);
        }
        let mut fine_buckets = [0; FINE_LATENESS_BUCKETS];
        for ((out, now), then) in fine_buckets
            .iter_mut()
            .zip(&self.fine_buckets)
            .zip(&earlier.fine_buckets)
        {
            *out = now.saturating_sub(*then);
        }
        Self {
            buckets,
            fine_buckets,
            count: self.count.saturating_sub(earlier.count),
            sum_ns: self.sum_ns.saturating_sub(earlier.sum_ns),
            max_ns: self.max_ns,
            tally: self.tally.since(earlier.tally),
            // Both ends must be under the watch for the count to cover the
            // window; otherwise the window is undecided.
            over_ns: self.over_ns.filter(|_| earlier.over_ns == self.over_ns),
        }
    }

    /// Ticks at least the watched threshold late (exact; of a window, the
    /// window's).
    #[must_use]
    pub const fn over(&self) -> u64 {
        self.tally.over()
    }

    /// Whether the quantile `permille`/1000 of the watched ticks is at least
    /// the watched threshold, decided exactly from the one-word tally
    /// (`None` when the threshold is not `threshold_ns` or no watched tick is
    /// in the window). The quantile reaches the threshold iff fewer than
    /// `ceil(n * permille / 1000)` of the `n` watched ticks are under it —
    /// the rank [`Self::quantile_upper_ns`] uses.
    #[must_use]
    pub fn quantile_exceeds(&self, permille: u64, threshold_ns: u64) -> Option<bool> {
        let n = self.tally.watched();
        // The tally is exact only below 2^32 ticks per window; the window's
        // full-width tick count says when that bound is reached (e.g. a very
        // short tick over a long window), and such a window is undecided.
        if n == 0 || self.over_ns != Some(threshold_ns) || self.count >= Tally::EXACT_BELOW {
            return None;
        }
        let rank = n.saturating_mul(permille.min(1000)).div_ceil(1000).max(1);
        let under = n.saturating_sub(self.tally.over().min(n));
        Some(under < rank)
    }

    /// The upper edge (ns) of the coarse bucket holding the quantile
    /// `permille`/1000 (e.g. 990 = p99), `None` when empty; `u64::MAX` in the
    /// overflow bucket.
    #[must_use]
    pub fn quantile_upper_ns(&self, permille: u64) -> Option<u64> {
        quantile_over(&self.buckets, &LATENESS_EDGES_NS, permille)
    }

    /// Like [`Self::quantile_upper_ns`] on the fine edges
    /// ([`FINE_LATENESS_EDGES_NS`]).
    #[must_use]
    pub fn fine_quantile_upper_ns(&self, permille: u64) -> Option<u64> {
        quantile_over(&self.fine_buckets, &FINE_LATENESS_EDGES_NS, permille)
    }

    /// Mean lateness in nanoseconds (`sum_ns / count`), `None` when empty.
    #[must_use]
    pub fn mean_ns(&self) -> Option<u64> {
        self.sum_ns.checked_div(self.count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_split_at_the_documented_edges() {
        let h = TickLateness::default();
        h.record(100, 200); // early → 0
        h.record(500_000, 0); // exactly 0.5 ms → bucket 0
        h.record(500_001, 0); // → bucket 1
        h.record(16_700_000, 0); // 16.7 ms → bucket 5
        h.record(70_000_000, 0); // overflow
        let s = h.snapshot();
        assert_eq!(s.buckets, [2, 1, 0, 0, 0, 1, 0, 0, 1]);
        assert_eq!(s.count, 5);
        assert_eq!(s.max_ns, 70_000_000);
        assert_eq!(s.quantile_upper_ns(500), Some(1_000_000));
        assert_eq!(s.quantile_upper_ns(990), Some(u64::MAX));
        let w = s.since(&s);
        assert_eq!(w.count, 0);
        assert_eq!(w.quantile_upper_ns(500), None);
    }

    #[test]
    fn fine_buckets_resolve_sub_half_millisecond_lateness() {
        let h = TickLateness::default();
        h.record(0, 0); // 0 → fine 0 (≤ 0.05 ms)
        h.record(50_000, 0); // exactly 0.05 ms → fine 0
        h.record(50_001, 0); // → fine 1 (≤ 0.1 ms)
        h.record(100_001, 0); // → fine 2 (≤ 0.25 ms)
        h.record(250_001, 0); // → fine 3 (≤ 0.5 ms)
        h.record(1_500_000, 0); // → fine 5 (≤ 2 ms)
        h.record(70_000_000, 0); // overflow
        let s = h.snapshot();
        assert_eq!(s.fine_buckets, [2, 1, 1, 1, 0, 1, 0, 0, 0, 0, 0, 1]);
        // The coarse view is unchanged: everything ≤ 0.5 ms is coarse bucket 0.
        assert_eq!(s.buckets, [5, 0, 1, 0, 0, 0, 0, 0, 1]);
        assert_eq!(
            s.fine_buckets.iter().sum::<u64>(),
            s.buckets.iter().sum::<u64>()
        );
        assert_eq!(s.fine_quantile_upper_ns(500), Some(250_000));
        assert_eq!(s.quantile_upper_ns(500), Some(500_000));
        assert_eq!(
            s.mean_ns(),
            Some((50_000 + 50_001 + 100_001 + 250_001 + 1_500_000 + 70_000_000) / 7)
        );
        let w = s.since(&s);
        assert_eq!(w.mean_ns(), None);
        assert_eq!(w.fine_quantile_upper_ns(990), None);
    }

    /// The exact over count decides p99 against a threshold that falls
    /// inside a bucket (29.97 fps: half a tick is 16.683 ms, the bucket edge
    /// 16.7 ms), where the bucket quantile cannot.
    #[test]
    fn the_over_count_decides_a_quantile_inside_a_bucket_exactly() {
        let half = 16_683_333;
        let h = TickLateness::default();
        assert_eq!(h.snapshot().over_ns, None);
        h.watch_over_ns(half);
        let start = h.snapshot();
        for _ in 0..97 {
            h.record(4_000_000, 0);
        }
        for _ in 0..3 {
            h.record(9_000_000, 0); // 3 % in the 8..16.7 ms bucket
        }
        let w = h.snapshot().since(&start);
        assert_eq!(
            w.fine_quantile_upper_ns(990),
            Some(16_700_000),
            "bucketed p99 reads 16.7 ms"
        );
        assert_eq!(
            w.quantile_exceeds(990, half),
            Some(false),
            "but no tick is over half a tick"
        );
        // 2 ticks of 100 over 16.683 ms: p99 is over.
        let start = h.snapshot();
        for _ in 0..98 {
            h.record(4_000_000, 0);
        }
        h.record(16_690_000, 0);
        h.record(17_000_000, 0);
        let w = h.snapshot().since(&start);
        assert_eq!(w.over(), 2);
        assert_eq!(w.quantile_exceeds(990, half), Some(true));
        // Exactly 1 of 100 over: p99 (rank 99) is still under.
        let start = h.snapshot();
        for _ in 0..99 {
            h.record(4_000_000, 0);
        }
        h.record(20_000_000, 0);
        assert_eq!(
            h.snapshot().since(&start).quantile_exceeds(990, half),
            Some(false)
        );
        // Another threshold, or an empty window, is undecided.
        assert_eq!(w.quantile_exceeds(990, half + 1), None);
        assert_eq!(start.since(&start).quantile_exceeds(990, half), None);
        // The threshold is set once: a different one is refused and the
        // count is never reset.
        assert!(h.watch_over_ns(half));
        assert!(!h.watch_over_ns(1));
        assert!(!h.watch_over_ns(0));
        assert_eq!(h.snapshot().over(), 3);
        assert_eq!(h.snapshot().over_ns, Some(half));
    }

    /// A window that starts before the watch is undecided: its count would
    /// cover only part of it.
    #[test]
    fn a_window_spanning_the_start_of_the_watch_is_undecided() {
        let half = 16_683_333;
        let h = TickLateness::default();
        let before = h.snapshot();
        for _ in 0..100 {
            h.record(4_000_000, 0);
        }
        assert!(h.watch_over_ns(half));
        h.record(20_000_000, 0);
        assert_eq!(
            h.snapshot().since(&before).quantile_exceeds(990, half),
            None
        );
        let watched = h.snapshot();
        for _ in 0..10 {
            h.record(20_000_000, 0);
        }
        assert_eq!(
            h.snapshot().since(&watched).quantile_exceeds(990, half),
            Some(true)
        );
    }

    /// Concurrent watchers and a recorder: every over tick recorded after a
    /// watch returned is counted (no reset can erase one).
    #[test]
    fn concurrent_watches_never_lose_a_counted_tick() {
        let half = 16_683_333;
        let h = Arc::new(TickLateness::default());
        assert!(h.watch_over_ns(half));
        let watchers: Vec<_> = (0..4)
            .map(|_| {
                let h = Arc::clone(&h);
                std::thread::spawn(move || {
                    for i in 0..10_000u64 {
                        let _ = h.watch_over_ns(half + i % 3);
                    }
                })
            })
            .collect();
        for _ in 0..10_000 {
            h.record(20_000_000, 0);
        }
        for w in watchers {
            assert!(w.join().is_ok());
        }
        assert_eq!(h.snapshot().over(), 10_000);
    }

    /// Review F5: a reader racing the clock thread never sees an over tick
    /// without its tick — both live in one word, so every snapshot has
    /// `over <= watched` and every window between two snapshots is exact.
    #[test]
    fn a_racing_snapshot_never_tears_the_tally() {
        let h = Arc::new(TickLateness::default());
        assert!(h.watch_over_ns(10));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let h = Arc::clone(&h);
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                let mut last = h.snapshot();
                let mut checked = 0u64;
                while !done.load(Ordering::Acquire) {
                    let now = h.snapshot();
                    let w = now.since(&last);
                    // Every tick is over: a window's over equals its ticks.
                    if w.tally.over() != w.tally.watched() {
                        return Err(format!("torn window {:?}", w.tally));
                    }
                    last = now;
                    checked += 1;
                }
                Ok(checked)
            })
        };
        for _ in 0..200_000 {
            h.record(20, 0);
        }
        done.store(true, Ordering::Release);
        let result = reader.join().map_err(|_| "reader panicked".to_owned());
        assert!(matches!(result, Ok(Ok(_))), "{result:?}");
        assert_eq!(h.snapshot().tally.watched(), 200_000);
        assert_eq!(h.snapshot().over(), 200_000);
    }

    /// Review F6: a window of 2^32 ticks or more (a 1 ns tick over 10 s
    /// holds 10^10) wraps the tally's tick half; the window's full-width
    /// count makes it undecided instead of misjudged.
    #[test]
    fn a_window_beyond_the_tally_bound_is_undecided() {
        let earlier = LatenessSnapshot {
            over_ns: Some(1),
            ..LatenessSnapshot::default()
        };
        // 10^10 ticks, all over: the tally's halves wrapped to garbage.
        let ticks: u64 = 10_000_000_000;
        let now = LatenessSnapshot {
            count: ticks,
            tally: Tally(ticks.wrapping_mul(Tally::TICK + 1)),
            over_ns: Some(1),
            ..LatenessSnapshot::default()
        };
        assert_eq!(now.since(&earlier).quantile_exceeds(990, 1), None);
        // Just under the bound decides.
        let n = Tally::EXACT_BELOW - 1;
        let now = LatenessSnapshot {
            count: n,
            tally: Tally(n.wrapping_mul(Tally::TICK).wrapping_add(n)),
            over_ns: Some(1),
            ..LatenessSnapshot::default()
        };
        let w = now.since(&earlier);
        assert_eq!((w.tally.watched(), w.over()), (n, n));
        assert_eq!(w.quantile_exceeds(990, 1), Some(true));
    }

    /// The packed tally's window difference is exact across the 2^32 wrap
    /// of either half (and of the whole word).
    #[test]
    fn the_tally_window_survives_wrapping() {
        let earlier = Tally(u64::MAX - Tally::TICK + 1 - 5); // near the wrap
        let mut now = earlier.0;
        for over in [true, false, true, true] {
            now = now.wrapping_add(Tally::TICK + u64::from(over));
        }
        let w = Tally(now).since(earlier);
        assert_eq!((w.watched(), w.over()), (4, 3));
        // An over half full of ones carries into the tick half; the window
        // difference is unaffected.
        let earlier = Tally((7 << 32) | 0xFFFF_FFFF);
        let now = Tally(earlier.0.wrapping_add(2 * Tally::TICK + 2));
        assert_eq!(
            (now.since(earlier).watched(), now.since(earlier).over()),
            (2, 2)
        );
    }

    #[test]
    fn every_coarse_edge_is_a_fine_edge() {
        for edge in LATENESS_EDGES_NS {
            assert!(FINE_LATENESS_EDGES_NS.contains(&edge), "{edge}");
        }
        assert_eq!(
            FINE_LATENESS_EDGES_NS
                .get(FINE_BELOW_FIRST_COARSE - 1)
                .copied(),
            LATENESS_EDGES_NS.first().copied()
        );
    }
}
