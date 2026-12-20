//! Managed playout buffering for live sources (NetEQ-style).
//!
//! A live HLS source does not deliver frames evenly: a whole segment arrives at
//! once, after a fetch of variable length. Each frame's **relative delay** is
//! how much later it arrived, against its PTS, than the fastest frame in a
//! recent window (`d = (arrival - pts) - min(arrival - pts)`). A forgetting
//! histogram of the peak `d` per arrival burst (one bucket per 50 ms) gives
//! its 0.95 quantile. A separate late-burst guard raises the target at once;
//! later steady bursts retire it slowly. The **target playout delay** uses
//! the greater estimate plus a scheduling margin, clamped to one origin target
//! duration and a cap.
//!
//! [`Playout`] places frames on the output timeline at `pts + offset`, releases
//! each [`LIVE_HOLD`] ahead of its stamp, and moves `offset` toward the target
//! only in single-frame steps: one held frame (`+1` period) to grow, one dropped
//! frame (`-1` period) to shrink. Each step republishes the audio mapping.
//! Two cases do step: an **underrun** (a frame would be stamped in the past —
//! the picture already froze, so it resumes at half the target in one step and
//! grows back by single frames)
//! and a **gap close** (media missing from the source is skipped, not waited
//! out). Every stamp is strictly later than the one before, so the tile ring
//! never sees a backwards stamp.
//!
//! Pure logic: no clock, no I/O. Designed for the ingest thread; nothing
//! here touches the output clock (invariants #1/#10).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

const MS: i64 = 1_000_000;
const SEC: i64 = 1_000_000_000;

/// How far ahead of its stamp a frame is released into the tile ring: covers
/// decode/scale and scheduling jitter on the ingest thread.
pub const LIVE_HOLD: i64 = 2 * SEC;
/// A frame whose stamp would land less than this ahead of output time counts
/// as an underrun.
const MIN_LEAD: i64 = 250 * MS;
/// A forward PTS step beyond this is a hole in the source, not frame spacing.
const GAP: i64 = SEC;
/// A held or dropped frame changes the A/V mapping; audio receives the same anchor.
/// Without paired audio time-stretch, keep correction below four percent.
const STEP_EVERY: u32 = 25;
/// Ignore target noise smaller than a quarter second.
const DEADBAND: i64 = 250 * MS;
/// Allow decoding and scheduling time after the measured jitter.
const MARGIN: i64 = 500 * MS;
/// A slowly falling target avoids dropping a whole burst after one fast segment.
const TARGET_FALL_PER_FRAME: i64 = 5 * MS / 3;
/// A late burst raises the target at once; only completed later bursts reduce
/// this guard. The q95 histogram keeps its independent forgetting policy.
const LATE_GUARD_FALL_PER_BURST: i64 = 250 * MS;
/// Prevent an origin slower than real time from skipping indefinitely at startup.
const SKIP_LIMIT: i64 = 10 * SEC;
/// Arrivals more than this apart begin a new segment burst.
const BURST_GAP: i64 = 500 * MS;
/// Window of the fastest-arrival reference.
const MIN_WINDOW: i64 = 120 * SEC;
/// Histogram resolution and span.
const BUCKET: i64 = 50 * MS;
const BUCKETS: usize = 1_200; // 60 s

/// How a source's target is chosen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BufferMode {
    /// From the lateness histogram.
    Auto,
    /// The configured `target_ms`.
    Fixed,
}

/// Per-source buffering policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BufferConfig {
    /// Auto or fixed.
    pub mode: BufferMode,
    /// The fixed target (mode `Fixed`).
    pub target_ms: u32,
    /// Floor; `None` = one declared target duration in auto mode.
    pub min_ms: Option<u32>,
    /// Cap.
    pub max_ms: u32,
    /// Quantile of the relative-delay histogram the auto target covers.
    pub quantile: f64,
}

impl Default for BufferConfig {
    fn default() -> Self {
        Self {
            mode: BufferMode::Auto,
            target_ms: 8_000,
            min_ms: None,
            max_ms: 30_000,
            quantile: 0.95,
        }
    }
}

/// A forgetting histogram of relative delay (`NetEQ` `Histogram`): each sample
/// decays every bucket by `forget` and adds `1 - forget` to its own, so the
/// mass always sums to (at most) one and old behaviour fades.
#[derive(Debug, Clone)]
pub struct DelayHistogram {
    buckets: Vec<f64>,
    forget: f64,
    samples: u64,
    /// Immediate evidence of the latest late burst, separate from q95 mass.
    late_guard: i64,
}

impl DelayHistogram {
    /// A histogram forgetting by `0.983` per **segment's worth** of frames:
    /// `forget = 0.983^(1/frames_per_segment)`, so its memory (~60 segments)
    /// does not depend on frame rate.
    #[must_use]
    pub fn new(frames_per_segment: f64) -> Self {
        let n = frames_per_segment.max(1.0);
        Self {
            buckets: vec![0.0; BUCKETS],
            forget: 0.983_f64.powf(1.0 / n),
            samples: 0,
            late_guard: 0,
        }
    }

    /// Re-scale the forgetting factor to `frames_per_segment` (kept mass).
    pub fn set_frames_per_segment(&mut self, frames_per_segment: f64) {
        self.forget = 0.983_f64.powf(1.0 / frames_per_segment.max(1.0));
    }

    /// Record one completed burst; a new late burst must not await the next one.
    pub fn add(&mut self, delay_ns: i64) {
        self.late_guard = self
            .late_guard
            .saturating_sub(LATE_GUARD_FALL_PER_BURST)
            .max(delay_ns.max(0));
        let idx = usize::try_from(delay_ns.max(0) / BUCKET)
            .unwrap_or(BUCKETS)
            .min(BUCKETS - 1);
        for b in &mut self.buckets {
            *b *= self.forget;
        }
        if let Some(b) = self.buckets.get_mut(idx) {
            *b += 1.0 - self.forget;
        }
        self.samples = self.samples.saturating_add(1);
    }

    /// A burst still in progress raises the guard without adding another
    /// histogram sample or waiting for the next burst to close it.
    fn observe_late(&mut self, delay_ns: i64) {
        self.late_guard = self.late_guard.max(delay_ns.max(0));
    }

    /// The delay (bucket upper edge) below which `q` of the mass lies, or
    /// `None` before any sample.
    #[must_use]
    pub fn quantile(&self, q: f64) -> Option<i64> {
        if self.samples == 0 {
            return None;
        }
        let total: f64 = self.buckets.iter().sum();
        let want = total * q.clamp(0.0, 1.0);
        let mut acc = 0.0;
        for (i, b) in self.buckets.iter().enumerate() {
            acc += b;
            if acc >= want {
                return Some((i64::try_from(i).unwrap_or(0) + 1) * BUCKET);
            }
        }
        Some(i64::try_from(BUCKETS).unwrap_or(0) * BUCKET)
    }
}

/// Sliding-window minimum of `(time, value)` samples.
#[derive(Debug, Default, Clone)]
struct WindowMin {
    q: VecDeque<(i64, i64)>,
}

impl WindowMin {
    fn push(&mut self, t: i64, v: i64) {
        while self.q.back().is_some_and(|&(_, b)| b >= v) {
            self.q.pop_back();
        }
        if self.q.len() == 16_384 {
            self.q.pop_front();
        }
        self.q.push_back((t, v));
        while self
            .q
            .front()
            .is_some_and(|&(ft, _)| ft < t.saturating_sub(MIN_WINDOW))
        {
            self.q.pop_front();
        }
    }

    fn min(&self) -> Option<i64> {
        self.q.front().map(|&(_, v)| v)
    }
}

/// The target playout delay for `cfg`, from the histogram and the origin's
/// target duration.
#[must_use]
pub fn target_delay(cfg: &BufferConfig, hist: &DelayHistogram, target_duration_ns: i64) -> i64 {
    // The first media frame starts behind the estimated live edge; this floor
    // is the whole target, not an additional wait after choosing that frame.
    let auto_floor = match cfg.mode {
        BufferMode::Auto => target_duration_ns,
        BufferMode::Fixed => 0,
    };
    let floor = cfg
        .min_ms
        .map_or(auto_floor, |m| i64::from(m) * MS)
        .max(LIVE_HOLD + MIN_LEAD);
    let cap = (i64::from(cfg.max_ms) * MS).max(floor);
    let want = match cfg.mode {
        BufferMode::Fixed => i64::from(cfg.target_ms) * MS,
        BufferMode::Auto => hist
            .quantile(cfg.quantile)
            .map_or(target_duration_ns.saturating_mul(2), |q| q + MARGIN)
            .max(hist.late_guard.saturating_add(MARGIN)),
    };
    want.clamp(floor, cap)
}

/// One frame at `num/den` frames per second, in ns; a degenerate rate reads as
/// 30 fps.
#[must_use]
pub fn frame_period_ns(num: i64, den: i64) -> i64 {
    if num <= 0 || den <= 0 {
        return 33_333_333;
    }
    i64::try_from(i128::from(den) * i128::from(SEC) / i128::from(num)).unwrap_or(33_333_333)
}

/// The raw-PTS → output mapping of a frame stamped `at`: constant from frame
/// to frame while audio's mapping through the last anchor stays valid.
#[must_use]
pub fn raw_to_output_offset(raw_ns: i64, at: i64) -> i64 {
    at.saturating_sub(raw_ns)
}

/// Whether the mapping moved enough to republish the anchor (more than tick
/// rounding), comparing two [`raw_to_output_offset`] values.
#[must_use]
pub fn mapping_moved(previous: Option<i64>, current: Option<i64>) -> bool {
    matches!((previous, current), (Some(p), Some(c)) if c.abs_diff(p) > MS.unsigned_abs())
}

/// What happened to a frame's timing, for counters and the A/V anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adjust {
    /// Placed at the current offset.
    None,
    /// First frame of a connection.
    Anchor,
    /// Held one extra period (delay +1 frame).
    Grow,
    /// Not shown (delay -1 frame).
    Shrink,
    /// Arrived too late: resumed at half the target.
    Underrun,
    /// Media missing from the source was skipped.
    GapClose,
}

/// The timing of one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    /// Output-timeline stamp.
    pub at: i64,
    /// Output time at which to publish it.
    pub release: i64,
    /// `false` for a dropped (shrink) frame.
    pub publish: bool,
    /// What moved, if anything.
    pub adjust: Adjust,
    /// The relative delay this frame arrived with.
    pub delay: i64,
    /// The current playout delay (offset against the fastest arrival).
    pub playout_delay: i64,
}

/// One connection's playout state (reset on reconnect; the histogram is kept
/// per source across connections).
#[derive(Debug, Clone)]
pub struct Playout {
    period: i64,
    offset: Option<i64>,
    gaps: i64,
    prev_pts: Option<i64>,
    last_at: Option<i64>,
    since_adjust: u32,
    fastest: WindowMin,
    /// Media already arrived beyond the first shown frame.
    start_backlog: i64,
    skip_started: Option<i64>,
    target: Option<i64>,
    burst: Option<(i64, i64, u32)>,
    burst_frames: u32,
}

impl Playout {
    /// A fresh connection at frame period `period_ns`.
    #[must_use]
    pub fn new(period_ns: i64) -> Self {
        Self {
            period: period_ns.max(MS),
            offset: None,
            gaps: 0,
            prev_pts: None,
            last_at: None,
            since_adjust: 0,
            fastest: WindowMin::default(),
            start_backlog: 0,
            skip_started: None,
            target: None,
            burst: None,
            burst_frames: 180,
        }
    }

    /// Close long arrival bursts after at most one segment's frames.
    #[must_use]
    pub fn with_burst_frames(mut self, frames: u32) -> Self {
        self.burst_frames = frames.max(1);
        self
    }

    fn sample_burst(&mut self, arrival: i64, delay: i64, hist: &mut DelayHistogram) {
        let (peak, frames) = match self.burst {
            Some((last, peak, frames))
                if arrival.saturating_sub(last) <= BURST_GAP && frames < self.burst_frames =>
            {
                (peak.max(delay), frames + 1)
            }
            Some((_, peak, _)) => {
                hist.add(peak);
                (delay, 1)
            }
            None => (delay, 1),
        };
        self.burst = Some((arrival, peak, frames));
        hist.observe_late(peak);
    }

    /// Before the first frame of a connection is shown: `true` to discard the
    /// frame at `pts`, because more than `target` of media has already arrived
    /// beyond it (`backlog`). Nothing is on screen yet, so skipping is invisible,
    /// whereas shrinking the same backlog later would drop frames for minutes.
    /// Always `false` once anchored.
    pub fn skip_backlog(&mut self, pts: i64, arrival: i64, backlog: i64, target: i64) -> bool {
        if self.offset.is_some() {
            return false;
        }
        // Keep the fastest-arrival reference: the burst defines the live edge.
        self.fastest.push(arrival, arrival.saturating_sub(pts));
        self.start_backlog = backlog.max(0);
        let first = *self.skip_started.get_or_insert(arrival);
        backlog > target && arrival.saturating_sub(first) < SKIP_LIMIT
    }

    /// Place the frame at normalized `pts` that arrived (reader side) at output
    /// time `arrival`, now `now`, against `target` playout delay. Records its
    /// relative delay into `hist`.
    pub fn place(
        &mut self,
        pts: i64,
        arrival: i64,
        now: i64,
        target: i64,
        hist: &mut DelayHistogram,
    ) -> Placed {
        let mut adjust = Adjust::None;
        let target = self.target.map_or(target, |old| {
            target.max(old.saturating_sub(TARGET_FALL_PER_FRAME))
        });
        self.target = Some(target);
        // (1) Holes in the source play through.
        if let Some(prev) = self.prev_pts {
            let step = pts.saturating_sub(prev);
            if step > GAP {
                self.gaps = self.gaps.saturating_add(step.saturating_sub(self.period));
                adjust = Adjust::GapClose;
            } else if step <= 0 {
                // Not monotone (the normalizer guarantees it; be safe).
                self.offset = None;
            }
        }
        self.prev_pts = Some(pts);
        let p = pts.saturating_sub(self.gaps);
        // (2) Relative delay against the fastest recent arrival.
        let a = arrival.saturating_sub(p);
        self.fastest.push(arrival, a);
        let fastest = self.fastest.min().unwrap_or(a);
        let delay = a.saturating_sub(fastest);
        self.sample_burst(arrival, delay, hist);
        // (3) Offset.
        let mut publish = true;
        // A connection's first frame waits the full target: nothing is moving
        // yet, so there is nothing to keep smooth. After an underrun the
        // picture has already frozen; resume at half the target so the freeze
        // is shorter, and let single-frame growth rebuild the rest.
        let floor = LIVE_HOLD + MIN_LEAD;
        let offset = match self.offset {
            None => {
                adjust = Adjust::Anchor;
                // Media already queued counts toward the target.
                now.saturating_add(target.saturating_sub(self.start_backlog).max(floor))
                    .saturating_sub(p)
            }
            Some(o) if p.saturating_add(o) < now.saturating_add(MIN_LEAD) => {
                adjust = Adjust::Underrun;
                // The previous mapping missed output time. This is evidence
                // even if the fastest-arrival window has already moved.
                let missed = now
                    .saturating_add(MIN_LEAD)
                    .saturating_sub(p.saturating_add(o));
                hist.observe_late(target.saturating_add(missed));
                now.saturating_add((target / 2).max(floor))
                    .saturating_sub(p)
            }
            Some(o) => {
                let current = o.saturating_sub(fastest);
                self.since_adjust = self.since_adjust.saturating_add(1);
                if adjust == Adjust::None
                    && target.saturating_sub(current) > DEADBAND
                    && self.since_adjust >= STEP_EVERY
                {
                    adjust = Adjust::Grow;
                    o.saturating_add(self.period)
                } else if adjust == Adjust::None
                    && current.saturating_sub(target) > DEADBAND
                    && self.since_adjust >= STEP_EVERY
                {
                    adjust = Adjust::Shrink;
                    publish = false;
                    o.saturating_sub(self.period)
                } else {
                    o
                }
            }
        };
        if adjust != Adjust::None {
            self.since_adjust = 0;
        }
        self.offset = Some(offset);
        let mut at = p.saturating_add(offset);
        // Strictly later than the last published stamp, always.
        if let Some(last) = self.last_at {
            if at <= last {
                at = last.saturating_add(1);
                publish &= at > last;
                self.offset = Some(at.saturating_sub(p));
            }
        }
        if publish {
            self.last_at = Some(at);
        }
        Placed {
            at,
            release: at.saturating_sub(LIVE_HOLD),
            publish,
            adjust,
            delay,
            playout_delay: offset.saturating_sub(fastest),
        }
    }
}

/// Live per-source buffer statistics (lock-free; read by reporting).
#[derive(Debug, Default)]
pub struct BufferStats {
    /// Current target playout delay, ms.
    pub target_ms: AtomicU64,
    /// Current playout delay, ms.
    pub delay_ms: AtomicU64,
    /// How long the last frame waited between arrival and display, ms.
    pub level_ms: AtomicU64,
    /// Relative-delay quantiles, ms.
    pub lateness_p50_ms: AtomicU64,
    /// See `lateness_p50_ms`.
    pub lateness_p95_ms: AtomicU64,
    /// Underruns (frames that arrived too late to show on time).
    pub underruns: AtomicU64,
    /// Gaps in the source media skipped.
    pub gaps: AtomicU64,
    /// Frames held (+1) / dropped (-1) to move the delay.
    pub grown: AtomicU64,
    /// See `grown`.
    pub shrunk: AtomicU64,
    /// 1 = fixed mode, 0 = auto.
    pub fixed: AtomicU64,
}

fn ms(ns: i64) -> u64 {
    u64::try_from(ns.max(0) / MS).unwrap_or(0)
}

impl BufferStats {
    /// Record one placed frame.
    pub fn record(
        &self,
        placed: &Placed,
        target: i64,
        now: i64,
        arrival: i64,
        hist: &DelayHistogram,
    ) {
        self.target_ms.store(ms(target), Ordering::Relaxed);
        self.delay_ms
            .store(ms(placed.playout_delay), Ordering::Relaxed);
        if placed.publish {
            self.level_ms.store(
                ms(placed.at.saturating_sub(arrival.min(now))),
                Ordering::Relaxed,
            );
        }
        let counter = match placed.adjust {
            Adjust::Underrun => Some(&self.underruns),
            Adjust::GapClose => Some(&self.gaps),
            Adjust::Grow => Some(&self.grown),
            Adjust::Shrink => Some(&self.shrunk),
            Adjust::None | Adjust::Anchor => None,
        };
        if let Some(c) = counter {
            // Single ingest writer; observers only load the counter.
            c.store(
                c.load(Ordering::Relaxed).saturating_add(1),
                Ordering::Relaxed,
            );
        }
        if let (Some(p50), Some(p95)) = (hist.quantile(0.5), hist.quantile(0.95)) {
            self.lateness_p50_ms.store(ms(p50), Ordering::Relaxed);
            self.lateness_p95_ms.store(ms(p95), Ordering::Relaxed);
        }
    }
}

/// Parse a source-id-to-delay override in milliseconds, rejecting out-of-range values.
#[must_use]
pub fn configured_target(id: &str, value: &str) -> Option<BufferConfig> {
    if value.len() > 65_536 {
        return None;
    }
    let overrides: HashMap<String, u32> = serde_json::from_str(value).ok()?;
    let target_ms = *overrides.get(id)?;
    if !(2_250..=30_000).contains(&target_ms) {
        return None;
    }
    Some(BufferConfig {
        mode: BufferMode::Fixed,
        target_ms,
        ..BufferConfig::default()
    })
}

/// One source actor owns the timing history. No global source-id registry.
pub struct SourceBuffer {
    config: BufferConfig,
    hist: DelayHistogram,
    duration: i64,
    /// Bounded counters, never a queue of observations.
    pub stats: BufferStats,
}

impl SourceBuffer {
    /// Use one histogram sample per completed burst.
    #[must_use]
    pub fn new(config: BufferConfig, duration_ns: i64) -> Self {
        let stats = BufferStats::default();
        stats.fixed.store(
            u64::from(config.mode == BufferMode::Fixed),
            Ordering::Relaxed,
        );
        Self {
            config,
            hist: DelayHistogram::new(1.0),
            duration: duration_ns.clamp(MS, 30 * SEC),
            stats,
        }
    }

    /// Current delay, including evidence from the unfinished burst.
    #[must_use]
    pub fn target(&self) -> i64 {
        target_delay(&self.config, &self.hist, self.duration)
    }

    /// Compute one decision and account for any immediate guard change.
    #[must_use]
    pub fn place(&mut self, play: &mut Playout, pts: i64, arrival: i64, now: i64) -> Placed {
        let placed = play.place(pts, arrival, now, self.target(), &mut self.hist);
        self.stats
            .record(&placed, self.target(), now, arrival, &self.hist);
        placed
    }

    /// A point-in-time snapshot for off-clock diagnostics.
    #[must_use]
    pub fn report(&self) -> serde_json::Value {
        let b = &self.stats;
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        serde_json::json!({
            "mode": if get(&b.fixed)==1 {"fixed"} else {"auto"},
            "target_ms":get(&b.target_ms),"delay_ms":get(&b.delay_ms),"level_ms":get(&b.level_ms),
            "lateness_p50_ms":get(&b.lateness_p50_ms),"lateness_p95_ms":get(&b.lateness_p95_ms),
            "underruns":get(&b.underruns),"gaps":get(&b.gaps),"frames_held":get(&b.grown),"frames_dropped":get(&b.shrunk)
        })
    }
}

#[cfg(test)]
mod tests;
