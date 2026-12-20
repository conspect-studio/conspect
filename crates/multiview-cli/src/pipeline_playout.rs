//! Opt-in managed HLS scheduling. Owned only by the video decode worker.
use super::{MediaTime, Rational};
use crate::live_buffer::{frame_period_ns, Adjust, BufferConfig, Placed, Playout, SourceBuffer};
use crate::timing_status::EpochAnchorSlot;
use multiview_engine::epoch::EpochAnchor;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn selection(id: &str, value: &str) -> Option<BufferConfig> {
    if value.len() > 65_536 {
        return None;
    }
    let map: serde_json::Value = serde_json::from_str(value).ok()?;
    let entry = map.as_object()?.get(id)?;
    if entry.as_str() == Some("auto") {
        return Some(BufferConfig::default());
    }
    let target_ms = u32::try_from(entry.as_u64()?).ok()?;
    (2250..=30000).contains(&target_ms).then_some(BufferConfig {
        mode: crate::live_buffer::BufferMode::Fixed,
        target_ms,
        ..BufferConfig::default()
    })
}

#[derive(Default)]
pub(super) struct Arrivals(VecDeque<(i64, Instant)>);

impl Arrivals {
    pub(super) fn submit(&mut self, raw: Option<i64>, at: Instant) {
        if let Some(raw) = raw {
            if self.0.len() == 128 {
                self.0.pop_front();
            }
            self.0.push_back((raw, at));
        }
    }
    fn age(&mut self, raw: Option<i64>, now: Instant) -> i64 {
        raw.and_then(|raw| self.0.iter().position(|(pts, _)| *pts == raw))
            .and_then(|index| self.0.remove(index))
            .map_or(0, |(_, at)| ns(now.saturating_duration_since(at)))
    }
}

fn ns(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
}

pub(super) enum Decision {
    Legacy,
    Skip,
    Stop,
    Publish(MediaTime, bool),
}

pub(super) struct Worker {
    pub(super) arrivals: Arrivals,
    buffer: SourceBuffer,
    play: Playout,
    epoch: Option<Arc<EpochAnchor>>,
    backlog: i64,
    deferred: bool,
    report_at: Instant,
}

impl Worker {
    pub(super) fn selected(
        id: &str,
        fetcher: Option<&crate::hls_fetch::HlsFetcher>,
        fps: Rational,
    ) -> Option<Self> {
        let fetcher = fetcher?;
        let config = selection(id, &std::env::var("MULTIVIEW_LIVE_BUFFER_TARGET_MS").ok()?)?;
        let duration = ns(fetcher.playout_duration()?).clamp(1_000_000_000, 30_000_000_000);
        let period = frame_period_ns(fps.num, fps.den).clamp(1_000_000, 1_000_000_000);
        Some(Self::new(config, duration, period))
    }

    fn new(config: BufferConfig, duration: i64, period: i64) -> Self {
        let frames = u32::try_from(duration / period).unwrap_or(180);
        Self {
            arrivals: Arrivals::default(),
            buffer: SourceBuffer::new(config, duration),
            play: Playout::new(period).with_burst_frames(frames),
            epoch: None,
            backlog: 0,
            deferred: false,
            report_at: Instant::now(),
        }
    }

    pub(super) fn prebuffer(&mut self, mut stamps: impl Iterator<Item = i64>) {
        if let Some(first) = stamps.next() {
            self.backlog = stamps
                .max()
                .unwrap_or(first)
                .saturating_sub(first)
                .clamp(0, ns(super::LIVE_PREBUFFER));
        }
    }

    fn decide(&mut self, pts: i64, arrival: i64, now: i64) -> (Placed, bool) {
        // Credit only known queued media. Never discard to chase an estimated edge.
        let credit = std::mem::take(&mut self.backlog).min(self.buffer.target());
        if credit > 0 {
            let _ = self
                .play
                .skip_backlog(pts, arrival, credit, self.buffer.target());
        }
        let placed = self.buffer.place(&mut self.play, pts, arrival, now);
        let remap = self.deferred || placed.adjust != Adjust::None;
        self.deferred = !placed.publish;
        (placed, remap)
    }

    pub(super) fn pace(
        &mut self,
        slot: &EpochAnchorSlot,
        pts: i64,
        raw: Option<i64>,
        stop: &AtomicBool,
    ) -> Result<Decision, String> {
        let Some(epoch) = slot.load() else {
            if self.epoch.is_some() {
                return Err("live playout epoch retired".into());
            }
            self.arrivals.age(raw, Instant::now());
            self.backlog = 0;
            return Ok(Decision::Legacy);
        };
        if !Arc::ptr_eq(self.epoch.get_or_insert_with(|| epoch.clone()), &epoch) {
            return Err("live playout epoch changed".into());
        }
        let now = output_now(&epoch);
        let age = self.arrivals.age(raw, Instant::now());
        let (placed, remap) = self.decide(pts, now.saturating_sub(age), now);
        if self.report_at.elapsed() >= Duration::from_secs(30) {
            tracing::debug!(buffer=%self.buffer.report(),"managed HLS playout");
            self.report_at = Instant::now();
        }
        if !placed.publish {
            return Ok(Decision::Skip);
        }
        if !wait(slot, &epoch, placed.release, stop)? {
            return Ok(Decision::Stop);
        }
        Ok(Decision::Publish(MediaTime::from_nanos(placed.at), remap))
    }
}

fn output_now(epoch: &EpochAnchor) -> i64 {
    epoch
        .time()
        .now_nanos()
        .saturating_sub(epoch.seed_nanos())
        .max(0)
}

fn wait(
    slot: &EpochAnchorSlot,
    epoch: &Arc<EpochAnchor>,
    release: i64,
    stop: &AtomicBool,
) -> Result<bool, String> {
    let start = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        if !slot
            .load()
            .is_some_and(|active| Arc::ptr_eq(&active, epoch))
        {
            return Err("live playout epoch retired".into());
        }
        let remaining = release.saturating_sub(output_now(epoch));
        if remaining <= 0 {
            return Ok(true);
        }
        if start.elapsed() > Duration::from_secs(31) {
            return Err("live playout clock stalled".into());
        }
        std::thread::sleep(
            Duration::from_nanos(remaining.unsigned_abs()).min(Duration::from_millis(20)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multiview_engine::ManualTimeSource;

    const S: i64 = 1_000_000_000;
    const P: i64 = 40_000_000;

    #[test]
    fn only_explicit_per_source_selection_enables_managed_pacing() {
        let value = r#"{"auto":"auto","a":9000,"bad":1}"#;
        assert_eq!(selection("auto", value), Some(BufferConfig::default()));
        assert_eq!(selection("a", value).unwrap().target_ms, 9000);
        for id in ["bad", "A", "missing"] {
            assert!(selection(id, value).is_none());
        }
        assert!(selection("auto", "broken").is_none());
    }

    #[test]
    fn arrival_reorders_once_and_expires_unmatched_packets() {
        let mut arrivals = Arrivals::default();
        let start = Instant::now();
        for i in 0..10000 {
            arrivals.submit(Some(i), start + Duration::from_nanos(i.unsigned_abs()));
        }
        assert_eq!(arrivals.0.len(), 128);
        let now = start + Duration::from_secs(1);
        assert_eq!(arrivals.age(Some(0), now), 0);
        assert_eq!(arrivals.age(Some(9999), now), S - 9999);
        assert_eq!(arrivals.age(Some(9998), now), S - 9998);
        assert_eq!(arrivals.age(Some(9999), now), 0);
        assert_eq!(arrivals.age(None, now), 0);
    }

    #[test]
    fn prebuffer_counts_once_and_late_burst_recovers_with_bounded_remaps() {
        let mut worker = Worker::new(BufferConfig::default(), 6 * S, P);
        worker.prebuffer([S, 4 * S, 7 * S, 6 * S].into_iter());
        let mut last = -1;
        let mut remaps = 0;
        let mut deferred = false;
        let mut drops = 0;
        for frame in 0..12000 {
            let pts = frame * P;
            let now = pts + if frame >= 500 { 14 * S } else { 0 };
            let (placed, remap) = worker.decide(pts, now, now);
            if frame == 0 {
                assert_eq!(placed.at, 6 * S);
            }
            if frame == 500 {
                assert!(worker.buffer.target() >= 14 * S);
            }
            if !placed.publish {
                drops += 1;
                deferred = true;
                continue;
            }
            assert!(!deferred || remap);
            deferred = false;
            assert!(placed.at > last);
            last = placed.at;
            remaps += usize::from(remap);
        }
        assert!(drops > 0);
        assert!(remaps < 500);
    }

    #[test]
    fn release_waits_for_output_time_and_rejects_retired_epoch() {
        use std::sync::atomic::AtomicUsize;
        struct Clock(AtomicUsize);
        impl multiview_engine::TimeSource for Clock {
            fn now_nanos(&self) -> i64 {
                match self.0.fetch_add(1, Ordering::Relaxed) {
                    0 => 3 * S,
                    1 => 7 * S - 1,
                    _ => 7 * S,
                }
            }
        }
        let slot = crate::timing_status::anchor_slot();
        let time = Arc::new(Clock(AtomicUsize::new(0)));
        slot.store(Some(Arc::new(EpochAnchor::new(time.clone(), 3 * S))));
        let mut worker = Worker::new(BufferConfig::default(), 6 * S, P);
        worker.prebuffer([0, 6 * S].into_iter());
        let stop = AtomicBool::new(false);
        let decision = worker.pace(&slot, 0, Some(0), &stop).unwrap();
        assert!(matches!(decision,Decision::Publish(at,true) if at.as_nanos()==6*S));
        assert_eq!(time.0.load(Ordering::Relaxed), 3);
        slot.store(None);
        assert!(worker.pace(&slot, P, Some(P), &stop).is_err());
    }

    #[test]
    fn release_honours_stop_missing_and_replaced_epoch() {
        let slot = crate::timing_status::anchor_slot();
        let stop = AtomicBool::new(false);
        let mut worker = Worker::new(BufferConfig::default(), 6 * S, P);
        assert!(matches!(
            worker.pace(&slot, 0, None, &stop).unwrap(),
            Decision::Legacy
        ));
        let time = Arc::new(ManualTimeSource::new());
        let epoch = Arc::new(EpochAnchor::new(time.clone(), 0));
        slot.store(Some(epoch.clone()));
        assert!(wait(&slot, &epoch, 0, &stop).unwrap());
        stop.store(true, Ordering::Release);
        assert!(!wait(&slot, &epoch, 30 * S, &stop).unwrap());
        stop.store(false, Ordering::Release);
        slot.store(Some(Arc::new(EpochAnchor::new(time, 0))));
        assert!(wait(&slot, &epoch, 0, &stop).is_err());
        slot.store(None);
        assert!(wait(&slot, &epoch, 0, &stop).is_err());
    }
}
