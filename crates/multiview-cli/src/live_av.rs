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

/// The output media time now, on the run's output clock (`None` before the
/// program seeds).
fn output_now(origin: Option<&multiview_engine::epoch::EpochAnchor>) -> Option<i64> {
    origin.map(|o| o.time().now_nanos().saturating_sub(o.seed_nanos()))
}

/// Place a picture on the output tick nearest to where its sound plays.
///
/// `position` is the bus frame (at `rate` Hz, output-timeline frames: frame
/// `f` is heard at `f / rate` s of output time) that the sound with the
/// picture's sender time is placed at, from the same mapping that placed the
/// sound. The stamp is half an output frame early, so the tile's "latest at
/// or before the tick" selects the tick nearest to the sound: |A/V| ≤ half a
/// frame, whatever the arrival jitter. The picture is handed over two ticks
/// before its tick is due (so the monitors that show the newest picture are
/// not a lead early), or at once without a running output clock.
#[must_use]
pub fn on_sound(
    position: i64,
    rate: u32,
    cadence: multiview_core::time::Rational,
    origin: Option<&multiview_engine::epoch::EpochAnchor>,
) -> Placement {
    let heard = i128::from(position) * 1_000_000_000 / i128::from(rate.max(1));
    let period = cadence.period_nanos();
    let stamp = i64::try_from(heard).unwrap_or(i64::MAX) - period / 2;
    let now = Instant::now();
    let due = output_now(origin).map_or(now, |out| {
        let ahead = stamp.saturating_sub(out).saturating_sub(2 * period);
        now + Duration::from_nanos(u64::try_from(ahead).unwrap_or(0))
    });
    (due, MediaTime::from_nanos(stamp))
}

/// Without sound to meet (no audio, or none yet): show the picture `delay`
/// from now, stamped on the output clock so it is selected as soon as it is
/// shown. `None` before the program seeds.
#[must_use]
pub fn by_wall(
    delay: Duration,
    origin: Option<&multiview_engine::epoch::EpochAnchor>,
) -> Option<Placement> {
    let out = output_now(origin)?;
    let delay_ns = i64::try_from(delay.as_nanos()).unwrap_or(i64::MAX);
    Some((
        Instant::now() + delay,
        MediaTime::from_nanos(out.saturating_add(delay_ns)),
    ))
}
