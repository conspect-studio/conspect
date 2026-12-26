//! Picture fault detection beside the output clock (#773).
//!
//! See `docs/architecture/fault-detection-off-clock.md`. The clock thread calls
//! [`FaultWatch::tick`], which never waits for the detection.

use multiview_clocksys::SpawnAs as _;
use std::collections::HashMap;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::Arc;

use multiview_core::time::MediaTime;
use multiview_engine::SourcePictures;
use multiview_framestore::SwapCell;

use crate::overlays::TileFault;
use crate::pipeline::FaultDetector;

/// The active content fault of each source that has one.
pub(crate) type Faults = HashMap<String, TileFault>;

/// Output time without a new verdict after which a warning is logged.
const STALE_NS: i64 = 2_000_000_000;

/// One fresh tick to look at.
struct Look {
    pts: MediaTime,
    index: u64,
    pictures: SourcePictures,
}

/// What a detector found, and the output time it looked at.
#[derive(Debug, Default)]
struct Verdict {
    pts: Option<MediaTime>,
    faults: Faults,
}

/// The detection of content faults for one run.
pub(crate) enum FaultWatch {
    /// On the caller's thread: an offline render, which must be repeatable.
    InLine(Box<FaultDetector>),
    /// On a thread of its own.
    Beside(Beside),
}

/// The clock's side of a detection thread.
pub(crate) struct Beside {
    looks: SyncSender<Look>,
    latest: Arc<SwapCell<Arc<Verdict>>>,
    first: Option<MediaTime>,
    warned: bool,
}

impl FaultWatch {
    /// Detect on the thread that calls [`tick`](Self::tick).
    pub(crate) fn in_line(detector: FaultDetector) -> Self {
        Self::InLine(Box::new(detector))
    }

    /// Detect on a new thread, or in line when none can be started.
    pub(crate) fn spawn(detector: FaultDetector) -> Self {
        // The detector goes over a channel, so that it is still here when the
        // thread does not start.
        let (hand_over, received) = sync_channel::<Box<FaultDetector>>(1);
        let detect = move || {
            let mut detector = received.recv().ok()?;
            Some(move |look: &Look| detector.sample(look.pts, look.index, &look.pictures))
        };
        let detector = Box::new(detector);
        match Beside::start(detect) {
            Ok(beside) => match hand_over.send(detector) {
                Ok(()) => Self::Beside(beside),
                Err(back) => Self::InLine(back.0),
            },
            Err(error) => {
                tracing::warn!(%error, "fault detection thread did not start; detecting on the clock thread");
                Self::InLine(detector)
            }
        }
    }

    /// The faults to show on the frame at `pts`, made from `pictures`.
    pub(crate) fn tick(&mut self, pts: MediaTime, index: u64, pictures: &SourcePictures) -> Faults {
        match self {
            Self::InLine(detector) => detector.sample(pts, index, pictures),
            Self::Beside(beside) => beside.tick(pts, index, pictures),
        }
    }
}

impl Beside {
    /// Start a thread that judges each look with what `detect` makes there. It
    /// ends when this is dropped; nobody waits for it.
    fn start<D>(detect: impl FnOnce() -> Option<D> + Send + 'static) -> std::io::Result<Self>
    where
        D: FnMut(&Look) -> Faults,
    {
        let (looks, queue) = sync_channel::<Look>(1);
        let latest = Arc::new(SwapCell::new(Arc::new(Verdict::default())));
        let found = Arc::clone(&latest);
        std::thread::Builder::new()
            .name("multiview-fault-watch".to_owned())
            .spawn_as(multiview_clocksys::ThreadClass::Background, move || {
                let Some(mut detect) = detect() else { return };
                while let Ok(look) = queue.recv() {
                    let faults = detect(&look);
                    found.store(Arc::new(Verdict {
                        pts: Some(look.pts),
                        faults,
                    }));
                }
            })?;
        Ok(Self {
            looks,
            latest,
            first: None,
            warned: false,
        })
    }

    /// Offer the frame, and give the latest verdict. Wait-free but for the
    /// queue's own lock, which its other side holds only to take one item.
    fn tick(&mut self, pts: MediaTime, index: u64, pictures: &SourcePictures) -> Faults {
        // Busy or ended: this tick is not looked at.
        let _ = self.looks.try_send(Look {
            pts,
            index,
            pictures: Arc::clone(pictures),
        });
        let verdict = self.latest.load();
        let first = *self.first.get_or_insert(pts);
        let age = pts.saturating_sub(verdict.pts.unwrap_or(first));
        let stale = age.as_nanos() > STALE_NS;
        if stale && !self.warned {
            tracing::warn!(
                age_ms = age.as_nanos() / 1_000_000,
                "fault detection is behind; the last known picture faults stay on show"
            );
        }
        self.warned = stale;
        verdict
            .faults
            .iter()
            .filter(|(id, _)| pictures.contains_key(*id))
            .map(|(id, fault)| (id.clone(), *fault))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    fn at(index: u64) -> MediaTime {
        MediaTime::from_nanos(i64::try_from(index).unwrap() * 40_000_000)
    }

    fn pictures(ids: &[&str]) -> SourcePictures {
        let color = multiview_compositor::pipeline::CanvasColor::default().output_tag();
        let picture = |_| {
            multiview_compositor::pipeline::Nv12Image::solid(4, 4, 16, 128, 128, color)
                .map(Arc::new)
                .ok()
        };
        Arc::new(
            ids.iter()
                .map(|id| ((*id).to_owned(), picture(id)))
                .collect(),
        )
    }

    fn black(id: &str) -> Faults {
        Faults::from([(id.to_owned(), TileFault::Black)])
    }

    /// Tick until the verdict is `want`.
    fn wait_for(beside: &mut Beside, from: u64, pictures: &SourcePictures, want: &Faults) {
        let end = Instant::now() + Duration::from_secs(20);
        let mut index = from;
        while beside.tick(at(index), index, pictures) != *want {
            assert!(Instant::now() < end, "no verdict");
            index += 1;
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// #773: a detection that hangs costs the clock nothing, holds a bounded
    /// number of pictures, and leaves the last verdict on show.
    #[test]
    fn a_stuck_detection_never_holds_up_the_clock() {
        let (release, gate) = channel::<()>();
        let mut beside = Beside::start(move || {
            let mut seen = 0;
            Some(move |_: &Look| {
                seen += 1;
                if seen > 1 {
                    let _ = gate.recv();
                }
                black("a")
            })
        })
        .unwrap();
        let shown = pictures(&["a"]);
        wait_for(&mut beside, 0, &shown, &black("a"));

        let fresh: Vec<SourcePictures> = (0..500).map(|_| pictures(&["a"])).collect();
        let started = Instant::now();
        for (index, shown) in (100_u64..).zip(&fresh) {
            assert_eq!(beside.tick(at(index), index, shown), black("a"));
        }
        assert!(started.elapsed() < Duration::from_secs(2));
        let held = fresh.iter().filter(|p| Arc::strong_count(p) > 1).count();
        assert!(held <= 2, "{held} ticks of pictures held");
        assert!(beside.warned, "20 s without a verdict is reported");
        drop(release);
    }

    #[test]
    fn a_source_that_left_the_frame_has_no_fault() {
        let mut beside = Beside::start(|| Some(|_: &Look| black("a"))).unwrap();
        wait_for(&mut beside, 0, &pictures(&["a", "b"]), &black("a"));
        assert!(beside.tick(at(9_000), 9_000, &pictures(&["b"])).is_empty());
    }

    #[test]
    fn a_detection_that_ended_leaves_the_last_verdict() {
        let mut beside = Beside::start(|| {
            let mut once = Some(black("a"));
            Some(move |_: &Look| once.take().unwrap())
        })
        .unwrap();
        let shown = pictures(&["a"]);
        wait_for(&mut beside, 0, &shown, &black("a"));
        for index in 10_000..10_100 {
            std::thread::sleep(Duration::from_millis(1));
            assert_eq!(beside.tick(at(index), index, &shown), black("a"));
        }
    }
}
