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

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use multiview_compositor::pipeline::Nv12Image;
use multiview_core::time::MediaTime;
use multiview_framestore::tile::SourceFrameTime;
use multiview_framestore::TileStore;

/// Pictures held back at most: at 60 fps a 100 ms lead is 6. A full line
/// drops its oldest picture.
pub const PICTURE_DELAY_CAP: usize = 8;

/// A bounded picture delay line in front of a source's tile store.
#[derive(Debug)]
pub struct PictureDelay {
    /// (due, picture, source pts, stamp lead).
    delayed: VecDeque<(Instant, Arc<Nv12Image>, MediaTime, Duration)>,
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
        if self.delayed.len() >= PICTURE_DELAY_CAP {
            self.delayed.pop_front();
        }
        self.delayed
            .push_back((Instant::now() + self.delay, image, pts, self.delay));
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
            let Some((_, image, pts, lead)) = self.delayed.pop_front() else {
                break;
            };
            store.publish_arc_with_source_time(
                image,
                pts.saturating_add(MediaTime::from_nanos(
                    i64::try_from(lead.as_nanos()).unwrap_or(i64::MAX),
                )),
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
