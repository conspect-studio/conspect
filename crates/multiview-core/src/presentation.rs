//! Tick-indexed presentation windows shared by media planes.
//!
//! Every boundary is derived from an absolute tick and exact rational cadence.
//! A generation fences seeks and discontinuities; source timestamps remain
//! separate provenance and must not be replaced by this output timeline.

use crate::time::{MediaTime, Rational};

/// One half-open output presentation interval `[start, end)`.
///
/// `generation` changes when a consumer seeks or crosses a discontinuity. The
/// window describes output presentation time, not the timestamp of source media.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationWindow {
    /// Absolute zero-based output tick represented by this window.
    pub tick: u64,
    /// Inclusive output presentation boundary.
    pub start: MediaTime,
    /// Exclusive output presentation boundary.
    pub end: MediaTime,
    /// Consumer timeline generation; old asynchronous work must not cross it.
    pub generation: u64,
    cadence: Rational,
}

impl PresentationWindow {
    /// Create a window for `tick` at exact rational output `cadence`.
    ///
    /// Returns `None` for a non-positive or invalid cadence.
    #[must_use]
    pub fn new(tick: u64, cadence: Rational, generation: u64) -> Option<Self> {
        if !cadence.is_valid() || cadence.num <= 0 || cadence.den <= 0 {
            return None;
        }
        let index = i64::try_from(tick).unwrap_or(i64::MAX);
        let next = index.saturating_add(1);
        Some(Self {
            tick,
            start: MediaTime::from_tick(index, cadence),
            end: MediaTime::from_tick(next, cadence),
            generation,
            cadence,
        })
    }

    /// Return the exact cumulative audio sample range for this output tick.
    ///
    /// Absolute boundaries avoid accumulated rounding error at fractional rates.
    #[must_use]
    pub fn sample_range(self, sample_rate: u32) -> std::ops::Range<u64> {
        Self::sample_position(self.tick, sample_rate, self.cadence)
            ..Self::sample_position(self.tick.saturating_add(1), sample_rate, self.cadence)
    }

    /// Return cumulative output samples before tick `tick` at `sample_rate`.
    ///
    /// This supports exact catch-up after consumer drops or seeks.
    #[must_use]
    pub fn sample_position(tick: u64, sample_rate: u32, cadence: Rational) -> u64 {
        let den = u128::try_from(cadence.den).unwrap_or(0);
        let num = u128::try_from(cadence.num).unwrap_or(1).max(1);
        let product = u128::from(tick)
            .saturating_mul(u128::from(sample_rate))
            .saturating_mul(den);
        u64::try_from(product / num).unwrap_or(u64::MAX)
    }

    /// Test whether an output-time instant lies in this half-open window.
    #[must_use]
    pub fn contains(self, time: MediaTime) -> bool {
        self.start <= time && time < self.end
    }

    /// Return a copy fenced into a newer consumer generation.
    #[must_use]
    pub const fn in_generation(self, generation: u64) -> Self {
        Self { generation, ..self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_rate_windows_have_absolute_audio_boundaries() {
        let fps = Rational::new(30_000, 1001);
        let mut total = 0_u64;
        for tick in 0..3_000_000 {
            let window = PresentationWindow::new(tick, fps, 7).expect("valid cadence");
            let samples = window.sample_range(48_000);
            assert_eq!(samples.start, total);
            assert!(samples.end - samples.start == 1601 || samples.end - samples.start == 1602);
            total = samples.end;
        }
        assert_eq!(total, 4_804_800_000);
    }

    #[test]
    fn window_seek_and_generation_keep_source_clock_distinct() {
        let fps = Rational::new(25, 1);
        let window = PresentationWindow::new(10, fps, 2).expect("valid cadence");
        assert_eq!(window.start.as_nanos(), 400_000_000);
        assert_eq!(window.end.as_nanos(), 440_000_000);
        assert!(window.contains(MediaTime::from_nanos(420_000_000)));
        assert!(!window.contains(window.end));
        assert_eq!(window.in_generation(3).generation, 3);
        assert_eq!(PresentationWindow::new(0, Rational::new(0, 1), 0), None);
    }

    #[test]
    fn absolute_window_seeks_and_fractional_rate_boundaries_are_stable() {
        let fps = Rational::new(30_000, 1001);
        let long_tick = 30_000 * 60 * 60 * 24;
        let window = PresentationWindow::new(long_tick, fps, 4).expect("valid cadence");
        assert_eq!(
            window.start,
            MediaTime::from_tick(i64::try_from(long_tick).unwrap(), fps)
        );
        let seek = PresentationWindow::new(17, fps, 5).expect("valid seek window");
        assert!(seek.generation > window.generation);
        assert_eq!(seek.sample_range(48_000).start, 27_227);
    }
}
