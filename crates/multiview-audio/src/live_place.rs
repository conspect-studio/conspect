//! Placing a live sender's audio onto a store the program bus reads.
//!
//! A live contribution (a phone over `MoQ`, a WHIP publisher) arrives on the
//! sender's clock, which has no relation to the store's absolute frame index:
//! the program bus has been advancing the store's read cursor since the
//! engine started. [`LiveAudioPlacer`] therefore places each session's first
//! block [`LIVE_LEAD`] ahead of the cursor and keeps the following blocks
//! contiguous on the sender's timeline. It re-anchors to the cursor when a
//! session starts, when audio returns after a gap, and when the buffered lead
//! leaves its hard band.
//!
//! The sender's crystal is not the engine's: 50 ppm is 2.16 s over 12 hours.
//! Instead of slipping (an audible jump every ~40 s), the placer steers the
//! lead back to its target with the [`AdaptiveResampler`], a time stretch
//! clamped to ±[`MAX_CORRECTION_PPM`] and driven by the smoothed lead error.
//! The arithmetic lives in [`LiveAudioClock`] (pure, no samples) so a
//! 12-hour drift run is a fast unit test.
//!
//! Never blocks, never paces: one decode thread calls it per decoded block.

use crate::adaptive::{AdaptiveResampler, RatioPpm};
use crate::format::{AudioBlock, AudioFormat};
use crate::store::AudioStore;

/// Target distance (frames at 48 kHz) between the bus cursor and where the
/// next sample is written: 100 ms. It absorbs arrival jitter and the bus's
/// per-tick reads; it is also how much the sound trails the sender's
/// picture (shown on arrival), within ITU-R BT.1359's undetectable range
/// for late audio (125 ms).
pub const LIVE_LEAD: i64 = 4_800;
/// [`LIVE_LEAD`] as a duration (at 48 kHz): how long a live sender's
/// pictures wait so they meet their sound.
pub const LIVE_LEAD_DURATION: std::time::Duration = std::time::Duration::from_millis(100);
/// Below this lead the next read would hit unwritten frames: re-anchor.
pub const LEAD_MIN: i64 = 960;
/// Above this lead the sender has run far ahead (a burst after a stall that
/// the bus cannot absorb, or a store nobody reads): re-anchor.
pub const LEAD_MAX: i64 = 4 * LIVE_LEAD;
/// A sender-timeline jump larger than this (µs) is a gap: audio returns
/// re-anchored to the cursor instead of resuming in the past or future.
pub const GAP_US: i64 = 100_000;
/// The largest clock correction applied (ppm). Real crystals differ by tens
/// of ppm; 500 is inaudible as pitch and recovers a 100 ms error in ~3 min.
pub const MAX_CORRECTION_PPM: f64 = 500.0;
/// Correction per frame of smoothed lead error (ppm / frame): 50 ppm of
/// drift settles 500 frames (10 ms) off target.
const GAIN_PPM_PER_FRAME: f64 = 0.1;
/// Smoothing time of the lead error (seconds of audio): averages out the
/// bus's tick-sized steps and arrival jitter.
const SMOOTHING_S: f64 = 4.0;

/// Where one block goes and how it is stretched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// Absolute store frame of the block's first sample.
    pub at: i64,
    /// The time stretch for this block.
    pub ratio: RatioPpm,
    /// This block re-anchored to the cursor.
    pub reanchored: bool,
}

/// The placement arithmetic, without samples.
#[derive(Debug, Clone)]
pub struct LiveAudioClock {
    rate: u32,
    /// The next store frame to write; `None` before the first block.
    next: Option<i64>,
    /// The sender timestamp the next block is expected at (µs).
    expected_us: Option<i64>,
    /// Smoothed `lead − LIVE_LEAD`, in frames.
    error: f64,
    reanchors: u64,
}

impl LiveAudioClock {
    /// A clock for a store at `rate` Hz.
    #[must_use]
    pub const fn new(rate: u32) -> Self {
        Self {
            rate,
            next: None,
            expected_us: None,
            error: 0.0,
            reanchors: 0,
        }
    }

    /// Times this clock re-anchored (the first anchor included).
    #[must_use]
    pub const fn reanchors(&self) -> u64 {
        self.reanchors
    }

    /// The smoothed lead error (frames; positive: too much buffered).
    #[must_use]
    pub const fn lead_error(&self) -> f64 {
        self.error
    }

    /// The current correction.
    #[must_use]
    pub fn ratio(&self) -> RatioPpm {
        RatioPpm::from_ppm(
            (-GAIN_PPM_PER_FRAME * self.error).clamp(-MAX_CORRECTION_PPM, MAX_CORRECTION_PPM),
        )
    }

    /// Place a block of `frames` sender frames stamped `pts_us`, against the
    /// bus `cursor`. `discontinuity` forces a re-anchor (a new session leg or
    /// a decoder reset).
    pub fn place(
        &mut self,
        cursor: i64,
        pts_us: i64,
        frames: usize,
        discontinuity: bool,
    ) -> Placement {
        let rate = i64::from(self.rate);
        let gap = self
            .expected_us
            .map_or(i64::MAX, |expected| pts_us.saturating_sub(expected));
        let span_us = i64::try_from(frames)
            .unwrap_or(i64::MAX)
            .saturating_mul(1_000_000)
            / rate.max(1);
        self.expected_us = Some(pts_us.saturating_add(span_us));
        let mut at = match self.next {
            // A short sender gap (a lost packet) stays a hole of its length.
            Some(next) if !discontinuity && gap.abs() <= GAP_US => {
                next.saturating_add(gap.max(0).saturating_mul(rate) / 1_000_000)
            }
            _ => i64::MIN,
        };
        let lead = at.saturating_sub(cursor);
        let reanchored = at == i64::MIN || !(LEAD_MIN..=LEAD_MAX).contains(&lead);
        if reanchored {
            at = cursor.saturating_add(LIVE_LEAD);
            self.error = 0.0;
            self.reanchors += 1;
        } else {
            // Both fit i32 losslessly: a block is far below 2^31 frames and
            // the lead is inside the hard band here.
            let frames = f64::from(i32::try_from(frames).unwrap_or(i32::MAX));
            let offset = f64::from(i32::try_from(lead - LIVE_LEAD).unwrap_or(0));
            let weight = (frames / (f64::from(self.rate) * SMOOTHING_S)).min(1.0);
            self.error += (offset - self.error) * weight;
        }
        self.next = Some(at);
        Placement {
            at,
            ratio: if reanchored {
                RatioPpm::ZERO
            } else {
                self.ratio()
            },
            reanchored,
        }
    }

    /// Record that `frames` store frames were written at the last placement.
    pub fn wrote(&mut self, frames: usize) {
        if let Some(next) = self.next.as_mut() {
            *next = next.saturating_add(i64::try_from(frames).unwrap_or(i64::MAX));
        }
    }
}

/// [`LiveAudioClock`] plus the time stretch and the store write.
#[derive(Debug, Clone)]
pub struct LiveAudioPlacer {
    clock: LiveAudioClock,
    stretch: AdaptiveResampler,
}

impl LiveAudioPlacer {
    /// A placer for blocks in the store's `format`.
    #[must_use]
    pub fn new(format: AudioFormat) -> Self {
        Self {
            clock: LiveAudioClock::new(format.sample_rate()),
            stretch: AdaptiveResampler::new(format),
        }
    }

    /// A placer targeting `lead` frames. Not honoured yet: the lead is
    /// [`LIVE_LEAD`] (the cushion work makes it per source).
    #[must_use]
    pub fn with_lead(format: AudioFormat, lead: i64) -> Self {
        let _ = lead;
        Self::new(format)
    }

    /// The placement arithmetic (re-anchor count, current correction).
    #[must_use]
    pub const fn clock(&self) -> &LiveAudioClock {
        &self.clock
    }

    /// Place `block` (sender time `pts_us`) into `store` relative to its bus
    /// cursor. Returns the placement.
    ///
    /// # Errors
    /// The store's format rejection.
    pub fn place(
        &mut self,
        store: &AudioStore,
        pts_us: i64,
        block: &AudioBlock,
        discontinuity: bool,
    ) -> crate::error::Result<Placement> {
        let placement = self.clock.place(
            store.read_cursor(),
            pts_us,
            block.frame_count(),
            discontinuity,
        );
        if placement.reanchored {
            self.stretch = AdaptiveResampler::new(block.format());
        }
        self.stretch.set_ratio(placement.ratio);
        let stretched = self.stretch.process(block);
        store.publish_at(placement.at, &stretched)?;
        self.clock.wrote(stretched.frame_count());
        Ok(placement)
    }
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::doc_markdown,
        clippy::as_conversions
    )]

    use super::*;
    use crate::format::ChannelLayout;

    const RATE: i64 = 48_000;
    /// Program bus tick at 25 fps.
    const TICK: i64 = 1_920;
    /// AAC frame.
    const BLOCK: usize = 1_024;

    /// Simulate `hours` of a sender at `ppm` against the bus. The sender
    /// produces BLOCK frames per block on its own clock; real time advances
    /// by the block duration scaled by its crystal error. The bus cursor
    /// advances one TICK per 40 ms of real time. Returns (re-anchors,
    /// worst smoothed |lead − LIVE_LEAD| after settling, final raw lead; the
    /// raw lead also carries the bus's tick sawtooth of ±one tick).
    fn simulate(ppm: f64, hours: f64, bus_start: i64) -> (u64, i64, i64) {
        let mut clock = LiveAudioClock::new(48_000);
        let mut produced_out = 0.0f64; // fractional stretched output carried
        let mut real_s = 0.0f64;
        let mut cursor = bus_start;
        let mut next_tick_s = 0.04;
        let mut worst = 0i64;
        let mut last_lead = 0;
        let mut pts_us = 7_000_000_000i64; // an arbitrary sender epoch
        let block_real_s = BLOCK as f64 / (RATE as f64 * (1.0 + ppm / 1e6));
        while real_s < hours * 3600.0 {
            let place = clock.place(cursor, pts_us, BLOCK, false);
            // A runaway lead drains: the block is not written.
            if !place.discard {
                // The stretch emits frames * (1 + ppm/1e6) (resampler contract).
                produced_out += BLOCK as f64 * place.ratio.frame_ratio();
                let whole = produced_out.floor();
                produced_out -= whole;
                clock.wrote(whole as usize);
                let lead = place.at - cursor;
                last_lead = lead;
                assert!((LEAD_MIN..=LEAD_MAX).contains(&lead) || place.reanchored);
            }
            if real_s > 1800.0 {
                worst = worst.max(clock.lead_error().abs() as i64);
            }
            pts_us += (BLOCK as i64) * 1_000_000 / RATE;
            real_s += block_real_s;
            while next_tick_s <= real_s {
                cursor += TICK;
                next_tick_s += 0.04;
            }
        }
        (clock.reanchors(), worst, last_lead)
    }

    #[test]
    fn a_session_anchors_ahead_of_the_bus_cursor_not_at_zero() {
        let mut clock = LiveAudioClock::new(48_000);
        // The bus has read for an hour before the phone connects.
        let cursor = 3600 * RATE;
        let first = clock.place(cursor, 123_456, BLOCK, false);
        assert!(first.reanchored);
        assert_eq!(first.at, cursor + LIVE_LEAD);
        clock.wrote(BLOCK);
        let second = clock.place(cursor + TICK / 2, 123_456 + 21_333, BLOCK, false);
        assert!(!second.reanchored);
        assert_eq!(second.at, cursor + LIVE_LEAD + BLOCK as i64, "contiguous");
    }

    #[test]
    fn audio_returning_after_a_gap_reanchors_and_a_lost_packet_stays_a_hole() {
        let mut clock = LiveAudioClock::new(48_000);
        let a = clock.place(0, 0, BLOCK, false);
        clock.wrote(BLOCK);
        // One lost 21.3 ms packet: a hole of its length, no re-anchor.
        let b = clock.place(0, 2 * 21_333, BLOCK, false);
        assert!(!b.reanchored);
        assert_eq!(b.at, a.at + 2 * BLOCK as i64 - 1, "hole of one packet");
        clock.wrote(BLOCK);
        // Video-only for 8 s, then audio returns: anchored to the cursor.
        let cursor = 8 * RATE;
        let c = clock.place(cursor, 8_000_000, BLOCK, false);
        assert!(c.reanchored);
        assert_eq!(c.at, cursor + LIVE_LEAD);
        // A new session leg (discontinuity) re-anchors too.
        clock.wrote(BLOCK);
        let d = clock.place(cursor + 100, 8_021_333, BLOCK, true);
        assert!(d.reanchored);
        assert_eq!(clock.reanchors(), 3);
    }

    #[test]
    fn a_late_burst_keeps_the_timeline_and_a_lasting_underrun_reanchors() {
        let mut clock = LiveAudioClock::new(48_000);
        clock.place(0, 0, BLOCK, false);
        clock.wrote(BLOCK);
        // The bus overtook the writer (a network stall): the late block is
        // written from the cursor on its own timeline, not re-anchored, so
        // it stays with its pictures.
        let cursor = LIVE_LEAD + BLOCK as i64 + 100;
        let late = clock.place(cursor, 21_333, BLOCK, false);
        assert!(!late.reanchored);
        assert_eq!((late.at, late.skip), (cursor, 100));
        clock.wrote(BLOCK - 100);
        // The path's delay grew for good: blocks keep arriving at real
        // time with no lead. After STEADY_LOW, re-anchor ahead of the bus.
        let (mut cursor, mut pts) = (cursor, 2 * 21_333);
        let mut reanchored = None;
        for _ in 0..40 {
            cursor += BLOCK as i64;
            let p = clock.place(cursor, pts, BLOCK, false);
            pts += 21_333;
            if p.reanchored {
                reanchored = Some((p.at, cursor));
                break;
            }
            if !p.discard {
                clock.wrote(BLOCK - p.skip);
            }
        }
        let (at, cursor) = reanchored.expect("a lasting underrun re-anchors");
        assert_eq!(at, cursor + LIVE_LEAD);
    }

    /// Owner/lead requirement: a phone clock ±50 ppm off for 12 hours keeps
    /// its audio within ±15 ms of the target lead with NO slip (one anchor).
    #[test]
    fn fifty_ppm_for_twelve_hours_holds_the_lead_without_a_slip() {
        for ppm in [50.0, -50.0, 0.0] {
            let (reanchors, worst, last) = simulate(ppm, 12.0, 977 * RATE);
            assert_eq!(reanchors, 1, "{ppm} ppm: only the session's own anchor");
            assert!(
                worst <= 720,
                "{ppm} ppm: lead within 15 ms of target after settling, worst {worst} frames"
            );
            assert!(
                (last - LIVE_LEAD).abs() <= 720 + TICK + BLOCK as i64,
                "{ppm} ppm: final lead {last}"
            );
        }
        // Past the correction band the hard band still bounds it (re-anchors,
        // never unbounded growth or a stuck silence).
        let (reanchors, _, last) = simulate(800.0, 2.0, 0);
        assert!(reanchors > 1, "800 ppm exceeds the stretch band: slips");
        assert!((LEAD_MIN..=LEAD_MAX).contains(&last));
    }

    #[test]
    fn the_placer_writes_where_the_bus_reads() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::new(format, 96_000);
        // The bus has been reading silence for 10 s.
        for _ in 0..250 {
            let _ = store.read(TICK as usize);
        }
        let mut placer = LiveAudioPlacer::new(format);
        let tone = AudioBlock::from_interleaved(format, vec![0.5; BLOCK * 2]).unwrap();
        let mut pts = 0;
        let mut heard = false;
        for _ in 0..40 {
            placer.place(&store, pts, &tone, false).unwrap();
            pts += 21_333;
            let read = store.read(TICK as usize / 2);
            heard |= read.interleaved().iter().any(|s| (*s - 0.5).abs() < 1e-3);
        }
        assert!(heard, "the bus reads the late session's audio");
        assert_eq!(placer.clock().reanchors(), 1);
    }
}
