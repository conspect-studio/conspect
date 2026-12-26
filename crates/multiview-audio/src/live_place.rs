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
/// A healthy session's lead stays above this (20 ms): one bus read away
/// from an underrun. A lead held below it at real-time arrival for
/// [`STEADY_LOW`] means the path's delay grew past the lead: re-anchor.
pub const LEAD_MIN: i64 = 960;
/// Above this lead the sender has run far ahead (a burst after a stall that
/// the bus cannot absorb, or a store nobody reads): re-anchor.
pub const LEAD_MAX: i64 = 4 * LIVE_LEAD;
/// A backward sender-timeline jump larger than this (µs) re-anchors.
pub const GAP_US: i64 = 100_000;
/// A forward sender-timeline jump up to this (µs; groups the ingest gave
/// up on, a muted mic) keeps the session's timeline: the audio after it
/// lands where it belongs, so it stays with its pictures. Larger jumps
/// (audio returning after video-only) re-anchor.
pub const FOLLOW_US: i64 = 2_000_000;
/// The shortest and longest lead a source may ask for (frames at 48 kHz):
/// 40 ms to 1 s.
pub const LEAD_RANGE: std::ops::RangeInclusive<i64> = 1_920..=48_000;
/// The largest clock correction applied (ppm). Real crystals differ by tens
/// of ppm; 500 is inaudible as pitch and recovers a 100 ms error in ~3 min.
pub const MAX_CORRECTION_PPM: f64 = 500.0;
/// Fade length at every splice (2.5 ms at 48 kHz): a fade-in on the first
/// block after a hole or jump, and a fade-out tail after every block.
pub const FADE_FRAMES: usize = 120;
/// How long (bus frames) a low lead must persist, with sender audio
/// arriving at no more than 1.25 × real time, before it counts as a
/// lasting delay increase rather than a burst catching up (200 ms).
pub const STEADY_LOW: i64 = 9_600;
/// Correction per frame of smoothed lead error (ppm / frame): 50 ppm of
/// drift settles 500 frames (10 ms) off target.
const GAIN_PPM_PER_FRAME: f64 = 0.1;
/// Smoothing time of the lead error (seconds of audio): averages out the
/// bus's tick-sized steps and arrival jitter.
const SMOOTHING_S: f64 = 4.0;
/// [`FADE_FRAMES`] as a store distance.
const FADE: i64 = 120;

/// Where one block goes and how it is stretched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// Absolute store frame of the block's first written sample.
    pub at: i64,
    /// The time stretch for this block.
    pub ratio: RatioPpm,
    /// This block re-anchored to the cursor.
    pub reanchored: bool,
    /// Leading (stretched) frames not written: already behind the cursor.
    pub skip: usize,
    /// The block is not written at all (late, or a runaway lead draining).
    pub discard: bool,
    /// The written part starts a new run: fade it in.
    pub fade_in: bool,
}

/// A pending or applied re-anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Anchor {
    /// Contiguous on the sender's timeline.
    Steady,
    /// The lead ran away: discard until the buffered audio drained to the
    /// target, then anchor (never overwriting what is buffered).
    Draining,
}

/// The placement arithmetic, without samples.
///
/// Rules (a cushion of `lead` frames between the bus cursor and the write):
/// * Real audio is never written over real audio (an overlap's head is
///   dropped, never replayed). Each block's fade-out tail ([`FADE_FRAMES`]
///   after it) is provisional: the next block may replace it; after a hole
///   it is what the bus hears.
/// * A block wholly behind the cursor is **discarded** and the sender
///   timeline kept: after a stall the late backlog is dropped (one dropout,
///   no repeats) and the audio resumes on the session's anchor, so it stays
///   with its pictures. A block partly behind is trimmed at the cursor.
/// * Re-anchor (at the cursor plus the lead, after anything buffered):
///   first block, new leg, a sender gap over [`GAP_US`]; a lead above
///   [`LEAD_MAX`] (after draining, without overwriting); a lead held under
///   [`LEAD_MIN`] while arriving at real-time rate for [`STEADY_LOW`].
#[derive(Debug, Clone)]
pub struct LiveAudioClock {
    rate: u32,
    /// The target lead (frames).
    lead: i64,
    /// The next sender frame's store position; `None` before the first block.
    next: Option<i64>,
    /// End of the real audio written so far (its fade tail follows).
    written: i64,
    /// The sender timestamp the next block is expected at (µs).
    expected_us: Option<i64>,
    /// Smoothed `lead − target`, in frames.
    error: f64,
    anchor: Anchor,
    /// A low-lead run: (cursor at its start, sender frames in it).
    low: Option<(i64, i64)>,
    reanchors: u64,
    late_frames: u64,
    /// A lowered lead: the next write is a content splice (fade it).
    splice: bool,
    /// The bus cursor at the last placement.
    cursor: i64,
}

impl LiveAudioClock {
    /// A clock for a store at `rate` Hz with the default lead.
    #[must_use]
    pub const fn new(rate: u32) -> Self {
        Self::with_lead(rate, LIVE_LEAD)
    }

    /// A clock with a target lead of `lead` frames (clamped to
    /// [`LEAD_RANGE`]).
    #[must_use]
    pub const fn with_lead(rate: u32, lead: i64) -> Self {
        let lead = if lead < *LEAD_RANGE.start() {
            *LEAD_RANGE.start()
        } else if lead > *LEAD_RANGE.end() {
            *LEAD_RANGE.end()
        } else {
            lead
        };
        Self {
            rate,
            lead,
            next: None,
            written: i64::MIN,
            expected_us: None,
            error: 0.0,
            anchor: Anchor::Steady,
            low: None,
            reanchors: 0,
            late_frames: 0,
            splice: false,
            cursor: 0,
        }
    }

    /// Times this clock re-anchored (the first anchor included).
    #[must_use]
    pub const fn reanchors(&self) -> u64 {
        self.reanchors
    }

    /// Sender audio discarded as late (frames at the store rate).
    #[must_use]
    pub const fn late_frames(&self) -> u64 {
        self.late_frames
    }

    /// The target lead (frames).
    #[must_use]
    pub const fn lead(&self) -> i64 {
        self.lead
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

    /// Change the target lead live (clamped to [`LEAD_RANGE`]). The
    /// session's timeline moves by the difference at once, never by a rate
    /// change (500 ppm would take minutes): raising it leaves one marked
    /// hole of the difference (a fade-out, silence, a fade-in; nothing
    /// repeats); lowering it drops the difference of audio not yet heard
    /// (one splice with fades). The pictures' delay moves by the same
    /// amount, so sound and picture stay together. Returns the change in
    /// frames.
    pub fn set_lead(&mut self, lead: i64) -> i64 {
        let lead = Self::with_lead(self.rate, lead).lead;
        let delta = lead.saturating_sub(self.lead);
        self.lead = lead;
        if let Some(next) = self.next.as_mut() {
            *next = next.saturating_add(delta);
        }
        self.error = 0.0;
        self.low = None;
        self.splice = delta < 0;
        delta
    }

    fn lead_max(&self) -> i64 {
        self.lead.saturating_mul(4)
    }

    /// The cushion actually held: real audio written ahead of the bus
    /// cursor (frames), as of the last placement; `None` before the first
    /// write. The placer's own state, not a prediction.
    #[must_use]
    pub const fn buffered(&self) -> Option<i64> {
        if self.written == i64::MIN {
            None
        } else {
            Some(self.written.saturating_sub(self.cursor))
        }
    }

    /// The cushion as the clock steers it: the target lead plus the
    /// smoothed lead error (frames; `None` before the first write). Free of
    /// the bus-read phase that [`buffered`](Self::buffered) sees (one 40 ms
    /// read), but it follows a change over [`SMOOTHING_S`] (4 s): read
    /// within seconds of joining, a re-anchor or a stall, it lags.
    #[must_use]
    pub fn cushion(&self) -> Option<i64> {
        self.buffered()?;
        #[allow(clippy::as_conversions, clippy::cast_possible_truncation)]
        // reason: the error is clamped to the lead band (|e| <= 48 000 frames), exact in i64.
        let error = self.error.clamp(-48_000.0, 48_000.0).round() as i64;
        Some(self.lead.saturating_add(error))
    }

    /// End of the real audio written so far (`None` before the first write).
    #[must_use]
    pub const fn written(&self) -> Option<i64> {
        if self.written == i64::MIN {
            None
        } else {
            Some(self.written)
        }
    }

    /// The store frame where sender time `pts_us` plays: the session's
    /// current mapping (anchor, lead, gaps, stretch and cuts included), so a
    /// picture stamped with the same sender time can be placed on its sound.
    /// `None` before the first block, while a runaway lead drains (the
    /// timeline is about to re-anchor), and for a sender time more than
    /// [`FOLLOW_US`] from the audio (sound absent that long re-anchors when
    /// it returns). A pure read: no lock, no write.
    #[must_use]
    pub fn position_of(&self, pts_us: i64) -> Option<i64> {
        let (next, expected) = (self.next?, self.expected_us?);
        if self.anchor == Anchor::Draining || pts_us.saturating_sub(expected).abs() > FOLLOW_US {
            return None;
        }
        let delta = i128::from(pts_us.saturating_sub(expected)) * i128::from(self.rate);
        let frames = i64::try_from(delta.div_euclid(1_000_000)).ok()?;
        Some(next.saturating_add(frames))
    }

    /// Continue the timeline at `at` (the start cut: audio written while the
    /// bus was not reading was replaced up to `at`).
    fn cut_to(&mut self, at: i64) {
        self.next = Some(at);
        self.written = at;
        self.error = 0.0;
        self.low = None;
        self.anchor = Anchor::Steady;
        self.splice = false;
    }

    /// Anchor the next write at the cursor plus the lead, after anything
    /// already buffered (and its fade tail).
    fn anchor_at(&mut self, cursor: i64) -> i64 {
        self.error = 0.0;
        self.low = None;
        self.anchor = Anchor::Steady;
        self.reanchors += 1;
        cursor.saturating_add(self.lead).max(self.written)
    }

    /// Place a block of `frames` sender frames stamped `pts_us`, against the
    /// bus `cursor`. `discontinuity` forces a re-anchor (a new session leg or
    /// a decoder reset). Unless the placement is a discard, the caller writes
    /// the block (minus `skip`) and then calls [`wrote`](Self::wrote).
    pub fn place(
        &mut self,
        cursor: i64,
        pts_us: i64,
        frames: usize,
        discontinuity: bool,
    ) -> Placement {
        let rate = i64::from(self.rate);
        self.cursor = cursor;
        let gap = self
            .expected_us
            .map_or(i64::MAX, |expected| pts_us.saturating_sub(expected));
        let span = i64::try_from(frames).unwrap_or(i64::MAX);
        let span_us = span.saturating_mul(1_000_000) / rate.max(1);
        self.expected_us = Some(pts_us.saturating_add(span_us));
        let write = |at: i64, reanchored: bool, fade_in: bool, ratio: RatioPpm| Placement {
            at,
            ratio,
            reanchored,
            skip: 0,
            discard: false,
            fade_in,
        };
        let continuing = !discontinuity && (-GAP_US..=FOLLOW_US).contains(&gap);
        let pos = match self.next {
            // A sender gap (a lost packet, a muted second) stays a hole of
            // its length; a small step back is an overlap (trimmed below).
            Some(next) if continuing => next.saturating_add(gap.saturating_mul(rate) / 1_000_000),
            _ => {
                let at = self.anchor_at(cursor);
                self.next = Some(at);
                return write(at, true, true, RatioPpm::ZERO);
            }
        };
        let lead = pos.saturating_sub(cursor);
        // Draining a runaway lead: discard (the timeline jumps forward)
        // until what is buffered is down to the target.
        if self.anchor == Anchor::Draining || lead > self.lead_max() {
            if self.anchor == Anchor::Steady {
                self.anchor = Anchor::Draining;
            }
            if self.written.saturating_sub(cursor) > self.lead {
                return Placement {
                    at: pos,
                    ratio: RatioPpm::ZERO,
                    reanchored: false,
                    skip: 0,
                    discard: true,
                    fade_in: false,
                };
            }
            let at = self.anchor_at(cursor);
            self.next = Some(at);
            return write(at, true, true, RatioPpm::ZERO);
        }
        // A lasting low lead (the path's delay grew past the cushion):
        // re-anchor once it has held at real-time arrival, not during a
        // burst that is catching up.
        if lead < LEAD_MIN {
            let (since, sent) = self.low.get_or_insert((cursor, 0));
            *sent = sent.saturating_add(span);
            let waited = cursor.saturating_sub(*since);
            if waited >= STEADY_LOW {
                if sent.saturating_mul(4) < waited.saturating_mul(5) {
                    if pos.saturating_add(span) <= cursor {
                        self.late_frames = self.late_frames.saturating_add(span.unsigned_abs());
                    }
                    let at = self.anchor_at(cursor);
                    self.next = Some(at);
                    return write(at, true, true, RatioPpm::ZERO);
                }
                self.low = Some((cursor, 0));
            }
        } else {
            self.low = None;
        }
        self.place_at(cursor, pos, lead, frames)
    }

    /// Place a continuing block whose timeline position is `pos`.
    fn place_at(&mut self, cursor: i64, pos: i64, lead: i64, frames: usize) -> Placement {
        let span = i64::try_from(frames).unwrap_or(i64::MAX);
        // A hole or overlap shorter than a fade (timestamp rounding) is
        // closed: contiguous, no fade.
        let pos = if pos.abs_diff(self.written) < FADE.unsigned_abs() {
            self.written
        } else {
            pos
        };
        // The first frame this block may write: not before the cursor (the
        // bus played that already) and never over real audio (an overlap's
        // head is dropped, not replayed). A fade tail may be overwritten.
        let end = pos.saturating_add(span);
        let mut first = pos.max(cursor).max(self.written.min(end));
        if self.splice && first > pos && first == self.written {
            // A lowered lead cut the content against real audio: keep that
            // audio's fade-out tail and fade in after it (a 2.5 ms dip).
            first = first.saturating_add(FADE);
        }
        if end <= first {
            if end <= cursor {
                // Wholly late: never heard. Keep the timeline.
                self.late_frames = self.late_frames.saturating_add(span.unsigned_abs());
            }
            // Keep the timeline: a lowered lead skips this audio.
            self.next = Some(end);
            return Placement {
                at: pos,
                ratio: RatioPpm::ZERO,
                reanchored: false,
                skip: 0,
                discard: true,
                fade_in: false,
            };
        }
        let skip = first.saturating_sub(pos);
        let late = cursor.min(end).saturating_sub(pos).max(0);
        self.late_frames = self.late_frames.saturating_add(late.unsigned_abs());
        if skip == 0 {
            // Both fit i32 losslessly: a block is far below 2^31 frames and
            // the lead is inside the hard band here.
            let block = f64::from(i32::try_from(frames).unwrap_or(i32::MAX));
            let offset = f64::from(i32::try_from(lead - self.lead).unwrap_or(0));
            let weight = (block / (f64::from(self.rate) * SMOOTHING_S)).min(1.0);
            self.error += (offset - self.error) * weight;
        }
        self.next = Some(first);
        self.splice = false;
        Placement {
            at: first,
            ratio: if skip == 0 {
                self.ratio()
            } else {
                RatioPpm::ZERO
            },
            reanchored: false,
            skip: usize::try_from(skip).unwrap_or(usize::MAX),
            discard: false,
            fade_in: first != self.written,
        }
    }

    /// Record that `frames` store frames were written at the last placement
    /// (after its `skip`).
    pub fn wrote(&mut self, frames: usize) {
        if let Some(next) = self.next.as_mut() {
            *next = next.saturating_add(i64::try_from(frames).unwrap_or(i64::MAX));
            self.written = *next;
        }
    }
}

/// [`LiveAudioClock`] plus the time stretch and the store write.
#[derive(Debug, Clone)]
pub struct LiveAudioPlacer {
    clock: LiveAudioClock,
    stretch: AdaptiveResampler,
    /// The bus cursor when this session anchored, until the bus is seen
    /// reading (the start cut, see `start_cut`).
    anchored_at: Option<i64>,
    /// The next written block starts after a cut: fade it in.
    fade_next: bool,
}

/// One 25 fps bus read: the start cut never rewrites what the bus may be
/// reading now.
const CUT_GUARD: i64 = 1_920;

impl LiveAudioPlacer {
    /// A placer for blocks in the store's `format`.
    #[must_use]
    pub fn new(format: AudioFormat) -> Self {
        Self::with_lead(format, LIVE_LEAD)
    }

    /// A placer with a target lead of `lead` frames (see
    /// [`LiveAudioClock::with_lead`]).
    #[must_use]
    pub fn with_lead(format: AudioFormat, lead: i64) -> Self {
        Self {
            clock: LiveAudioClock::with_lead(format.sample_rate(), lead),
            stretch: AdaptiveResampler::new(format),
            anchored_at: None,
            fade_next: false,
        }
    }

    /// Change the target lead live (see [`LiveAudioClock::set_lead`]).
    pub fn set_lead(&mut self, lead: i64) -> i64 {
        self.clock.set_lead(lead)
    }

    /// The placement arithmetic (re-anchor count, current correction).
    #[must_use]
    pub const fn clock(&self) -> &LiveAudioClock {
        &self.clock
    }

    /// Apply the start cut now if the bus has started reading since this
    /// session anchored (see `start_cut`), so [`position_of`](Self::position_of)
    /// answers on the timeline the bus will play.
    ///
    /// # Errors
    /// The store's write rejection.
    pub fn follow_bus(&mut self, store: &AudioStore) -> crate::error::Result<()> {
        self.start_cut(store, store.read_cursor(), store.format())
    }

    /// The store frame where sender time `pts_us` plays (see
    /// [`LiveAudioClock::position_of`]).
    #[must_use]
    pub fn position_of(&self, pts_us: i64) -> Option<i64> {
        self.clock.position_of(pts_us)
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
        let cursor = store.read_cursor();
        self.start_cut(store, cursor, block.format())?;
        let mut placement = self
            .clock
            .place(cursor, pts_us, block.frame_count(), discontinuity);
        if placement.reanchored {
            self.stretch = AdaptiveResampler::new(block.format());
            self.anchored_at = Some(cursor);
        }
        if placement.discard {
            return Ok(placement);
        }
        self.stretch.set_ratio(placement.ratio);
        let stretched = self.stretch.process(block);
        let channels = block.format().channel_count();
        let mut samples = stretched
            .interleaved()
            .get(placement.skip.saturating_mul(channels)..)
            .unwrap_or_default()
            .to_vec();
        let frames = samples.len() / channels.max(1);
        if std::mem::take(&mut self.fade_next) {
            placement.fade_in = true;
        }
        if placement.fade_in {
            fade_in(&mut samples, channels);
        }
        // The provisional fade-out tail, replaced by the next block.
        let mut tail = Vec::with_capacity(FADE_FRAMES * channels);
        if let Some(last) = samples.get(samples.len().saturating_sub(channels)..) {
            for n in 0..FADE_FRAMES {
                let gain = gain(FADE_FRAMES - 1 - n);
                tail.extend(last.iter().map(|s| s * gain));
            }
        }
        samples.extend_from_slice(&tail);
        let out = AudioBlock::from_interleaved(block.format(), samples)?;
        store.publish_at(placement.at, &out)?;
        self.clock.wrote(frames);
        Ok(placement)
    }

    /// The bus started reading after this session anchored (the phone
    /// dialled before the programme ran): everything written while it stood
    /// still would now play late by the whole wait, and the 500 ppm
    /// correction would take ~2000 s per second to remove it. None of it has
    /// been heard, so it is cut: from one bus read past the cursor to the
    /// end of what was written becomes silence (the old audio faded out),
    /// and the timeline continues at `cursor + lead` with a fade-in. A lead
    /// within one bus read of the target is left alone.
    fn start_cut(
        &mut self,
        store: &AudioStore,
        cursor: i64,
        format: AudioFormat,
    ) -> crate::error::Result<()> {
        match self.anchored_at {
            Some(at) if at != cursor => self.anchored_at = None,
            _ => return Ok(()),
        }
        let Some(written) = self.clock.written() else {
            return Ok(());
        };
        let target = cursor.saturating_add(self.clock.lead());
        if written.saturating_sub(target) <= CUT_GUARD {
            return Ok(());
        }
        let from = cursor.saturating_add(CUT_GUARD);
        let channels = format.channel_count().max(1);
        // The written span plus its provisional fade tail.
        let frames = usize::try_from(written.saturating_sub(from)).unwrap_or(0) + FADE_FRAMES;
        let mut silence = store.peek(from, FADE_FRAMES).interleaved().to_vec();
        for (n, frame) in silence.chunks_mut(channels).enumerate() {
            let g = gain(FADE_FRAMES - 1 - n);
            for s in frame {
                *s *= g;
            }
        }
        silence.resize(frames.saturating_mul(channels), 0.0);
        store.publish_at(from, &AudioBlock::from_interleaved(format, silence)?)?;
        self.clock.cut_to(target);
        self.fade_next = true;
        Ok(())
    }
}

/// Linear gain at step `n` of a [`FADE_FRAMES`] ramp (`0` is silent).
fn gain(n: usize) -> f32 {
    // Both are below 2^24: exact in f32.
    let n = u16::try_from(n.min(FADE_FRAMES)).unwrap_or(0);
    let len = u16::try_from(FADE_FRAMES).unwrap_or(1);
    f32::from(n) / f32::from(len)
}

/// Fade the first [`FADE_FRAMES`] of `samples` in.
fn fade_in(samples: &mut [f32], channels: usize) {
    for (n, frame) in samples
        .chunks_mut(channels.max(1))
        .take(FADE_FRAMES)
        .enumerate()
    {
        let g = gain(n + 1);
        for s in frame {
            *s *= g;
        }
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
    fn an_overlap_never_overwrites_real_audio() {
        let mut clock = LiveAudioClock::new(48_000);
        let a = clock.place(0, 0, BLOCK, false);
        clock.wrote(BLOCK);
        // A block stamped 10 ms back (overlaps the last 480 frames): its
        // head is dropped, the rest continues at the end of the real audio.
        let b = clock.place(0, 21_333 - 10_000, BLOCK, false);
        assert!(!b.reanchored && !b.discard);
        assert_eq!(b.at, a.at + BLOCK as i64);
        assert_eq!(b.skip, 480);
        assert!(!b.fade_in, "contiguous with what was written");
    }

    #[test]
    fn a_runaway_lead_drains_before_it_reanchors() {
        let mut clock = LiveAudioClock::new(48_000);
        clock.place(0, 0, BLOCK, false);
        clock.wrote(BLOCK);
        let mut pts = 21_333;
        // A sender far ahead (the bus not reading): what is buffered past
        // the target plays out first; nothing is written over it.
        let mut written = 0;
        while written < 5 * LIVE_LEAD {
            let p = clock.place(0, pts, BLOCK, false);
            if p.discard {
                break;
            }
            clock.wrote(BLOCK);
            written += BLOCK as i64;
            pts += 21_333;
        }
        let draining = clock.place(0, pts, BLOCK, false);
        assert!(draining.discard, "lead over LEAD_MAX: discard");
        // The bus reads down to the target: anchor after what is buffered.
        let end = LIVE_LEAD + BLOCK as i64 + written;
        let cursor = end - LIVE_LEAD;
        let back = clock.place(cursor, pts + 21_333, BLOCK, false);
        assert!(back.reanchored && !back.discard);
        assert_eq!(back.at, end);
    }

    #[test]
    fn a_lead_is_clamped_and_a_muted_second_keeps_the_timeline() {
        assert_eq!(LiveAudioClock::with_lead(48_000, 10).lead(), 1_920);
        assert_eq!(LiveAudioClock::with_lead(48_000, 1 << 40).lead(), 48_000);
        let mut clock = LiveAudioClock::with_lead(48_000, 12_000);
        let a = clock.place(0, 0, BLOCK, false);
        clock.wrote(BLOCK);
        // One second without audio packets (a muted mic): the next block
        // lands one second on, with its pictures, not re-anchored.
        let b = clock.place(RATE, 1_021_333, BLOCK, false);
        assert!(!b.reanchored);
        assert_eq!(b.at, a.at + RATE + BLOCK as i64);
        assert!(b.fade_in);
    }

    /// A phone that dialled before the programme ran: while the bus stood
    /// still the placer wrote up to `4 × lead` ahead. At the bus's first
    /// read the unheard excess is cut: the next block lands at the cursor
    /// plus the lead (not at the end of the backlog), and nothing the bus
    /// may be reading now is rewritten.
    #[test]
    fn a_session_anchored_before_the_bus_runs_plays_at_its_lead() {
        let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
        let store = AudioStore::new(format, 96_000);
        let lead = 12_000;
        let mut placer = LiveAudioPlacer::with_lead(format, lead);
        let block = AudioBlock::from_interleaved(format, vec![0.5; 2 * BLOCK]).unwrap();
        let mut pts = 0;
        // Two seconds of sender audio before the bus reads at all.
        for _ in 0..94 {
            placer.place(&store, pts, &block, false).unwrap();
            pts += 21_333;
        }
        assert!(
            placer.clock().written().unwrap() > 2 * lead,
            "a backlog built up"
        );
        // The bus starts: one tick read.
        let _ = store.read(TICK as usize);
        let next = placer.place(&store, pts, &block, false).unwrap();
        assert_eq!(
            next.at,
            TICK + lead,
            "at the configured lead from the bus's first read"
        );
        assert!(next.fade_in);
        // The unheard backlog between the guard tick and the new lead is cut.
        let cut = store.peek(2 * TICK + FADE, (lead - TICK - FADE) as usize);
        assert!(
            cut.interleaved().iter().all(|s| *s == 0.0),
            "the unheard backlog is gone"
        );
        // A later bus start with a lead already at target is left alone.
        let mut steady = LiveAudioPlacer::with_lead(format, lead);
        let store2 = AudioStore::new(format, 96_000);
        steady.place(&store2, 0, &block, false).unwrap();
        let _ = store2.read(TICK as usize);
        let after = steady.place(&store2, 21_333, &block, false).unwrap();
        assert_eq!(after.at, lead + BLOCK as i64, "contiguous: no cut");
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

    /// `position_of` answers with the mapping that placed the sound: after
    /// the anchor, across a hole, after a lead change; nothing while a
    /// runaway lead drains or for sender time far from the audio. It is a
    /// `&self` read of plain fields: no lock, no write, so the decode thread
    /// asking it can never hold anything the bus or the output clock takes.
    #[test]
    fn position_of_follows_the_placement() {
        let mut clock = LiveAudioClock::with_lead(RATE as u32, 12_000);
        assert_eq!(clock.position_of(0), None, "nothing placed yet");
        let first = clock.place(48_000, 0, BLOCK, false);
        clock.wrote(BLOCK);
        assert_eq!(clock.position_of(0), Some(first.at));
        assert_eq!(clock.position_of(500_000), Some(first.at + 24_000));
        // A hole of 100 ms in the sender's audio keeps the timeline.
        let span_us = BLOCK as i64 * 1_000_000 / RATE;
        let b = clock.place(49_000, span_us + 100_000, BLOCK, false);
        clock.wrote(BLOCK);
        assert_eq!(clock.position_of(span_us + 100_000), Some(b.at));
        // A raised lead moves the position by the difference at once.
        let before = clock.position_of(1_000_000).unwrap();
        clock.set_lead(12_000 + 4_800);
        assert_eq!(clock.position_of(1_000_000), Some(before + 4_800));
        // Sender time more than FOLLOW_US away: sound would re-anchor.
        assert_eq!(clock.position_of(10_000_000), None);
    }

    /// The gauge is the placer's own state: real audio written ahead of
    /// the cursor at the last placement, the lead after the first block.
    #[test]
    fn buffered_is_what_was_written_ahead_of_the_cursor() {
        let mut clock = LiveAudioClock::new(48_000);
        assert_eq!(clock.buffered(), None, "nothing written yet");
        let first = clock.place(10_000, 0, BLOCK, false);
        clock.wrote(BLOCK);
        assert_eq!(first.at, 10_000 + LIVE_LEAD);
        assert_eq!(
            clock.buffered(),
            Some(LIVE_LEAD + i64::try_from(BLOCK).unwrap())
        );
        // The bus reads one tick; the next block's placement sees it.
        let pts = i64::try_from(BLOCK).unwrap() * 1_000_000 / 48_000;
        clock.place(10_000 + TICK, pts, BLOCK, false);
        clock.wrote(BLOCK);
        assert_eq!(
            clock.buffered(),
            Some(LIVE_LEAD + 2 * i64::try_from(BLOCK).unwrap() - TICK)
        );
    }
}
