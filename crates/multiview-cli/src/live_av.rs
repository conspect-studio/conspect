//! Lip sync for live contributions (`MoQ` phones, WHIP publishers): their
//! sound is placed a lead ahead of the program bus by
//! [`multiview_audio::live_place::LiveAudioPlacer`], so their pictures must
//! wait the same lead or the picture leads its sound by that much.
//!
//! [`PictureDelay`] is that wait: a bounded delay line (drop-oldest, never
//! grows; invariant #10) released from the source's own decode thread, never
//! the output clock. One implementation for every live ingest.
//!
//! The wait is applied twice over, because the tile ring is read by stamp
//! (the latest entry stamped at or before output time): a picture is
//! released the lead later in wall time (a source whose stamps trail the
//! output, e.g. a phone joining late, latches the newest picture) AND
//! stamped the lead later (a source whose stamps follow the output, e.g. a
//! WHIP publisher present at start, is selected by stamp). Captions keep
//! the true source time.
//!
//! A source whose sound is placed by a
//! [`LiveAudioPlacer`](multiview_audio::live_place::LiveAudioPlacer) can
//! instead place each picture on the output tick its sound plays at
//! ([`PictureDelay::push_at`]): one mapping for both, so the offset is
//! deterministic (at most half an output frame) instead of up to a frame
//! either side.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_compositor::pipeline::Nv12Image;
use multiview_core::time::MediaTime;
use multiview_framestore::tile::SourceFrameTime;
use multiview_framestore::TileStore;

/// Pictures held back at most: the longest lead (1 s) at 60 fps is 60. A
/// full line drops its oldest picture.
pub const PICTURE_DELAY_CAP: usize = 64;

/// A bounded picture delay line in front of a source's tile store.
#[derive(Debug)]
pub struct PictureDelay {
    /// (due, picture, source pts, output stamp).
    delayed: VecDeque<(Instant, Arc<Nv12Image>, MediaTime, MediaTime)>,
    delay: Duration,
}

impl Default for PictureDelay {
    fn default() -> Self {
        Self::new()
    }
}

impl PictureDelay {
    /// An empty line with no delay.
    #[must_use]
    pub fn new() -> Self {
        Self {
            delayed: VecDeque::with_capacity(PICTURE_DELAY_CAP),
            delay: Duration::ZERO,
        }
    }

    /// The current delay.
    #[must_use]
    pub const fn delay(&self) -> Duration {
        self.delay
    }

    /// Set how long a picture waits from now on: the audio lead while the
    /// session has sound, else zero.
    pub const fn set_delay(&mut self, delay: Duration) {
        self.delay = delay;
    }

    /// Queue a decoded picture, then show whatever is due.
    pub fn push(
        &mut self,
        store: &TileStore<Nv12Image>,
        lifecycle: u64,
        image: Arc<Nv12Image>,
        pts: MediaTime,
    ) -> Option<Instant> {
        let stamp = pts.saturating_add(MediaTime::from_nanos(
            i64::try_from(self.delay.as_nanos()).unwrap_or(i64::MAX),
        ));
        if self.delayed.len() >= PICTURE_DELAY_CAP {
            self.delayed.pop_front();
        }
        self.delayed
            .push_back((Instant::now() + self.delay, image, pts, stamp));
        self.release(store, lifecycle)
    }

    /// Queue a decoded picture to be shown at `due` with the output stamp
    /// `stamp`, then show whatever is due. A picture due before pictures
    /// already waiting supersedes them (the source's timeline moved back: a
    /// re-anchor or a lowered lead, whose sound was skipped too), so the
    /// line never shows media out of order.
    pub fn push_at(
        &mut self,
        store: &TileStore<Nv12Image>,
        lifecycle: u64,
        image: Arc<Nv12Image>,
        pts: MediaTime,
        due: Instant,
        stamp: MediaTime,
    ) -> Option<Instant> {
        while self
            .delayed
            .back()
            .is_some_and(|(at, _, _, queued)| *at > due || *queued > stamp)
        {
            self.delayed.pop_back();
        }
        if self.delayed.len() >= PICTURE_DELAY_CAP {
            self.delayed.pop_front();
        }
        self.delayed.push_back((due, image, pts, stamp));
        self.release(store, lifecycle)
    }

    /// Show the pictures whose delay has passed; returns when the next one is
    /// due.
    pub fn release(&mut self, store: &TileStore<Nv12Image>, lifecycle: u64) -> Option<Instant> {
        let now = Instant::now();
        while let Some((due, _, _, _)) = self.delayed.front() {
            if *due > now {
                return Some(*due);
            }
            let Some((_, image, pts, stamp)) = self.delayed.pop_front() else {
                break;
            };
            store.publish_arc_with_source_time(
                image,
                stamp,
                Some(SourceFrameTime {
                    event_clock: None,
                    pts,
                    generation: lifecycle,
                }),
            );
        }
        None
    }

    /// The publisher ended: show everything still waiting at once, so the
    /// tile holds the session's last picture.
    pub fn flush(&mut self, store: &TileStore<Nv12Image>, lifecycle: u64) {
        self.delay = Duration::ZERO;
        let now = Instant::now();
        for entry in &mut self.delayed {
            entry.0 = now;
        }
        self.release(store, lifecycle);
    }
}

/// Where and when a live picture goes: the instant it is handed to the tile
/// and the output stamp it is selected by.
pub type Placement = (Instant, MediaTime);

/// Output media time now (ns) on the run's output clock: the instant tick
/// `n` is due is `n` periods. `None` before the program seeds.
#[must_use]
pub fn output_now(origin: Option<&multiview_engine::epoch::EpochAnchor>) -> Option<i64> {
    origin.map(|o| o.time().now_nanos().saturating_sub(o.seed_nanos()))
}

/// Places a live source's pictures on the output timeline.
///
/// * With sound: the picture goes to the output tick **nearest** to where
///   its sound plays. `heard` is the bus frame the sound with the picture's
///   sender time is placed at, from the very mapping that placed that sound
///   ([`LiveAudioPlacer::position_of`]): same anchor, lead, cuts, re-anchors
///   and drift servo, so sync holds through every change of it. The stamp is
///   half an output frame early, so "latest at or before the tick" selects
///   the nearest tick: |A/V| ≤ half an output frame, whatever the arrival
///   jitter.
/// * Without sound (camera only, mic refused, audio not yet arrived or gone
///   for over 2 s): its own anchor with the same lead, on the sender's
///   clock: anchored at output now + lead, continued by sender time, and
///   re-anchored when a picture would be more than a lead late or more than
///   four leads early (a stall the lead cannot ride out, a sender jump).
///   Every switch between the two continues from the last placement, so a
///   hand-over moves the pictures once, by the difference of the two
///   anchors (at most the bus read-ahead plus one tick, plus the sender's
///   own audio/video skew): forward it holds one picture longer; back, the
///   superseded pictures are dropped, never shown twice or out of order.
///
/// A picture is handed to the tile two output ticks before its stamp, or at
/// once if that has passed (a slow decoder): it is never queued behind its
/// own tick. Nothing here locks or waits: one decode thread owns it.
///
/// [`LiveAudioPlacer::position_of`]: multiview_audio::live_place::LiveAudioPlacer::position_of
#[derive(Debug, Default)]
pub struct PictureClock {
    /// The last placement: (sender µs, output stamp ns).
    last: Option<(i64, i64)>,
}

impl PictureClock {
    /// Place a picture with sender time `pts_us`. `heard`: the bus frame
    /// (at `rate` Hz, on the output timeline) its sound plays at, if the
    /// source has sound now. `None` when the output clock has not started
    /// (nothing can be selected yet: the caller falls back to a plain delay).
    pub fn place(
        &mut self,
        pts_us: i64,
        heard: Option<(i64, u32)>,
        lead: Duration,
        cadence: multiview_core::time::Rational,
        origin: Option<&multiview_engine::epoch::EpochAnchor>,
    ) -> Option<Placement> {
        let out = output_now(origin)?;
        let period = cadence.period_nanos();
        let lead_ns = i64::try_from(lead.as_nanos()).unwrap_or(i64::MAX);
        let stamp = if let Some((frame, rate)) = heard {
            let at = i128::from(frame) * 1_000_000_000 / i128::from(rate.max(1));
            i64::try_from(at).unwrap_or(i64::MAX) - period / 2
        } else {
            let continued = self
                .last
                .map(|(p0, s0)| s0.saturating_add(pts_us.saturating_sub(p0).saturating_mul(1_000)));
            match continued {
                Some(stamp)
                    if stamp >= out.saturating_sub(lead_ns)
                        && stamp <= out.saturating_add(lead_ns.saturating_mul(4)) =>
                {
                    stamp
                }
                _ => out.saturating_add(lead_ns) - period / 2,
            }
        };
        self.last = Some((pts_us, stamp));
        let ahead = stamp.saturating_sub(out).saturating_sub(2 * period);
        let due = Instant::now() + Duration::from_nanos(u64::try_from(ahead).unwrap_or(0));
        Some((due, MediaTime::from_nanos(stamp)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multiview_core::time::Rational;
    use multiview_engine::clock::ManualTimeSource;
    use multiview_engine::epoch::EpochAnchor;

    const MS: i64 = 1_000_000;
    const LEAD: Duration = Duration::from_millis(250);

    fn origin(at_ms: i64) -> (Arc<ManualTimeSource>, EpochAnchor) {
        let time = Arc::new(ManualTimeSource::new());
        time.set(at_ms * MS);
        (Arc::clone(&time), EpochAnchor::new(time, 0))
    }

    /// With sound, a picture is stamped half a frame before its sound's
    /// output time, so "latest at or before the tick" picks the nearest
    /// tick; for every sound position the chosen tick is within half a
    /// frame of it.
    #[test]
    fn a_picture_lands_on_the_tick_nearest_its_sound() {
        for (fps, period) in [(25, 40 * MS), (50, 20 * MS), (30, 33_333_333)] {
            let cadence = Rational::new(fps, 1);
            let (_, anchor) = origin(0);
            let mut clock = PictureClock::default();
            for frame in (48_000..96_000).step_by(37) {
                let (_, stamp) = clock
                    .place(0, Some((frame, 48_000)), LEAD, cadence, Some(&anchor))
                    .unwrap();
                let heard = frame * 1_000_000 / 48;
                // The first tick at or after the stamp shows the picture.
                let tick = (stamp.as_nanos() + period - 1).div_euclid(period);
                let shown = MediaTime::from_tick(tick, cadence).as_nanos();
                assert!(
                    (shown - heard).abs() <= period / 2 + 1,
                    "{fps} fps: sound at {heard} ns, shown at {shown} ns"
                );
            }
        }
    }

    /// Camera only (no sound ever): pictures keep their own anchor at the
    /// lead, follow the sender clock, and never wait for sound.
    #[test]
    fn without_sound_pictures_play_at_the_lead_on_their_own_clock() {
        let cadence = Rational::new(25, 1);
        let (time, anchor) = origin(1_000);
        let mut clock = PictureClock::default();
        let (due, first) = clock.place(0, None, LEAD, cadence, Some(&anchor)).unwrap();
        assert_eq!(first.as_nanos(), 1_000 * MS + 250 * MS - 20 * MS);
        assert!(due <= Instant::now() + LEAD, "handed over before its tick");
        // One second later (a little jitter), one second of sender time on:
        // continued on the sender clock, not re-stamped by arrival.
        time.advance(Duration::from_millis(1_090));
        let (_, next) = clock
            .place(1_000_000, None, LEAD, cadence, Some(&anchor))
            .unwrap();
        assert_eq!(next.as_nanos() - first.as_nanos(), 1_000 * MS);
        // A stall longer than the lead: re-anchored at now + lead.
        time.advance(Duration::from_millis(3_000));
        let (_, after) = clock
            .place(1_040_000, None, LEAD, cadence, Some(&anchor))
            .unwrap();
        assert_eq!(after.as_nanos(), 5_090 * MS + 250 * MS - 20 * MS);
    }

    /// Sound arriving after the picture: the hand-over moves the stamps
    /// once, and the delay line never shows a picture twice or out of
    /// order (a step back supersedes what waits).
    #[test]
    fn the_hand_over_to_sound_never_repeats_or_reorders() {
        let cadence = Rational::new(25, 1);
        let (_, anchor) = origin(0);
        let mut clock = PictureClock::default();
        let store = TileStore::<Nv12Image>::with_defaults("t");
        let mut line = PictureDelay::new();
        let image = Arc::new(
            Nv12Image::solid(
                16,
                16,
                16,
                128,
                128,
                multiview_core::color::ColorInfo::default(),
            )
            .unwrap(),
        );
        let mut stamps = Vec::new();
        for n in 0..10i64 {
            let heard = (n >= 5).then_some((n * 1_920, 48_000));
            let (_, stamp) = clock
                .place(n * 40_000, heard, LEAD, cadence, Some(&anchor))
                .unwrap();
            // Every picture is due in the future: all still wait.
            let due = Instant::now() + Duration::from_secs(60);
            line.push_at(&store, 1, Arc::clone(&image), stamp, due, stamp);
            stamps.push(stamp);
        }
        line.flush(&store, 1);
        assert!(stamps[5] < stamps[4], "the hand-over stepped back");
        assert_eq!(
            usize::try_from(store.sequence()).unwrap(),
            5,
            "the pictures the step back superseded are dropped, the rest shown once"
        );
    }

    /// A picture decoded after its tick passed (a slow decoder) is handed
    /// over at once, never queued behind its own tick.
    #[test]
    fn a_late_picture_is_shown_at_once() {
        let cadence = Rational::new(25, 1);
        let (_, anchor) = origin(10_000);
        let mut clock = PictureClock::default();
        // Its sound plays at 9.5 s of output time: already past.
        let (due, _) = clock
            .place(0, Some((9_500 * 48, 48_000)), LEAD, cadence, Some(&anchor))
            .unwrap();
        assert!(due <= Instant::now());
        // Without a running output clock there is no placement.
        assert!(clock.place(0, None, LEAD, cadence, None).is_none());
    }
}
