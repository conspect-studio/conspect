//! The pure origin pacer (design 4.1): turns the run's output timeline into the
//! tick the player stamps next and the instant it may release a frame.
//!
//! It reads no clock. The executor passes `run_now` (`time.now - seed`, the same
//! value `LiveStamper::stamp` uses) in, or `None` while the output origin is not
//! seeded yet. Tests inject `run_now` directly, so every assertion is on tick
//! counts and event order.

use multiview_core::time::{MediaTime, Rational};

/// How many output ticks ahead of `run_now` a frame is stamped (`LEAD`).
pub const STAMP_LEAD_TICKS: i64 = 2;

/// Output-anchored pacing for one player. Plain data: no clock, no allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OriginPacer {
    cadence: Rational,
    lead: i64,
}

impl OriginPacer {
    /// A pacer for the run `cadence` with the standard [`STAMP_LEAD_TICKS`].
    #[must_use]
    pub const fn new(cadence: Rational) -> Self {
        Self {
            cadence,
            lead: STAMP_LEAD_TICKS,
        }
    }

    /// The tick at the current output boundary plus the publication lead.
    /// Used for the first publish, catch-up and commit. Use the last boundary
    /// at or before `run_now`: a ceiling would place the catch-up tick beyond
    /// the release gate at every sample between boundaries, starving decode.
    #[must_use]
    pub fn min_tick(&self, run_now: MediaTime) -> i64 {
        // `to_tick` rounds to the nearest tick. Only correct a rounded-up
        // result; at supported video rates exact boundaries round-trip.
        let nearest = run_now.to_tick(self.cadence);
        let current = if MediaTime::from_tick(nearest, self.cadence) > run_now {
            nearest.saturating_sub(1)
        } else {
            nearest
        };
        current.saturating_add(self.lead)
    }

    /// The first tick to publish at, or `None` while the origin is unseeded
    /// (publish nothing until it is).
    #[must_use]
    pub fn first_tick(&self, run_now: Option<MediaTime>) -> Option<i64> {
        run_now.map(|now| self.min_tick(now))
    }

    /// Remaining delay to the next release, never more than one period. A
    /// stopped origin must remain responsive to mailbox and shutdown requests.
    #[must_use]
    pub fn wait_ns(&self, tick: i64, now: MediaTime) -> i64 {
        let boundary = MediaTime::from_tick(tick.saturating_sub(self.lead), self.cadence);
        let period = MediaTime::from_tick(1, self.cadence).as_nanos().max(1);
        boundary
            .as_nanos()
            .saturating_sub(now.as_nanos())
            .clamp(0, period)
    }

    /// Whether a frame stamped at `tick` may be released at `run_now`: true
    /// once `run_now >= from_tick(tick - LEAD)`.
    #[must_use]
    pub fn may_release(&self, tick: i64, run_now: MediaTime) -> bool {
        run_now >= MediaTime::from_tick(tick.saturating_sub(self.lead), self.cadence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_is_inside_each_rational_period_not_added_to_it() {
        let cadence = Rational::new(30_000, 1_001);
        let pacer = OriginPacer::new(cadence);
        let mut now = MediaTime::ZERO;
        for frame in 0..30_000 {
            let tick = pacer.min_tick(now);
            assert_eq!(tick, frame + STAMP_LEAD_TICKS);
            let after_work = MediaTime::from_nanos(now.as_nanos() + 12_000_000);
            let delay = pacer.wait_ns(tick + 1, after_work);
            assert!((21_366_666..=21_366_667).contains(&delay));
            now = MediaTime::from_nanos(after_work.as_nanos() + delay);
            assert!(pacer.may_release(tick + 1, now));
        }
        assert_eq!(now.as_nanos(), 1_001_000_000_000);
    }

    #[test]
    fn stalled_clock_stays_bounded_and_overruns_never_accumulate_sleep() {
        let cadence = Rational::new(25, 1);
        let pacer = OriginPacer::new(cadence);
        let next = pacer.min_tick(MediaTime::ZERO) + 1;
        assert_eq!(pacer.wait_ns(next, MediaTime::ZERO), 40_000_000);
        assert_eq!(pacer.wait_ns(next + 100, MediaTime::ZERO), 40_000_000);
        assert_eq!(
            pacer.wait_ns(next, MediaTime::from_nanos(39_000_000)),
            1_000_000
        );
        assert_eq!(pacer.wait_ns(next, MediaTime::from_nanos(99_000_000)), 0);
        assert!(!pacer.may_release(next, MediaTime::ZERO));
    }

    #[test]
    fn catch_up_tick_is_releasable_between_clock_boundaries() {
        let cadence = Rational::new(30_000, 1_001);
        let pacer = OriginPacer::new(cadence);
        for tick in [0, 1, 17, 1_734_109] {
            let boundary = MediaTime::from_tick(tick, cadence);
            let next_boundary = MediaTime::from_tick(tick + 1, cadence);
            for now in [
                boundary,
                MediaTime::from_nanos(boundary.as_nanos() + 1),
                MediaTime::from_nanos(next_boundary.as_nanos() - 1),
            ] {
                let next = pacer.min_tick(now);
                assert!(
                    pacer.may_release(next, now),
                    "caught-up tick {next} at {now:?}"
                );
                assert!(!pacer.may_release(next + 1, now), "do not decode ahead");
                assert!(
                    MediaTime::from_tick(next, cadence) > now,
                    "stamp stays ahead"
                );
            }
        }
    }
}
