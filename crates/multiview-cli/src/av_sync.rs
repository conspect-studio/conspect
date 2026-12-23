//! On-air A/V offset measurement for live sources (audio locked to vision).
//!
//! Each live source has two [`SyncLog`]s: the video ingest records
//! `(stamp, raw_pts)` for every frame it publishes, and the audio placer records
//! every block it places on the output timeline. Once per output tick the bake
//! consumer (off the engine hot loop) asks, for each source: which raw PTS does
//! the tile latch at this tick's output instant (the tile's nearest-but-not-after
//! rule), and which raw PTS is the bus reading at this tick's sample position?
//! `video_raw - audio_raw` is the on-air lip-sync error in source time
//! (positive = the picture is newer than the sound, audio LATE; negative = audio
//! early). It is logged as min/median/max every
//! 5 s and published per source as `av_offset_ms` (the latest window median)
//! for the status API.
//!
//! When the picture reconnects at an ad break, the new sound starts while the last
//! picture still stands, for about the jitter hold (#734). Such ticks are counted
//! as `other_item`, not measured: the two have no common clock.
//!
//! Everything here is lock-free on the per-tick path; the registry mutex is
//! taken only by producers on connection setup and by lifecycle retirement.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use multiview_audio::sync_log::SyncLog;

/// A larger difference is no lip-sync error: picture and sound are on different
/// clocks, as an ad and the programme around it. It is the jump that counts as a
/// splice when audio is placed.
const SAME_CLOCK_MS: i64 = 10_000;

/// Sentinel for "no offset measured" in [`AvProbe::offset_ms`].
const NO_OFFSET: i64 = i64::MIN;

/// One source's measurement state.
#[derive(Debug)]
pub struct AvProbe {
    /// Video frames published: `(stamp output ns, raw pts ns, 0)`.
    pub video: SyncLog,
    /// Audio placements on the output timeline (see [`SyncLog::placed`]).
    pub audio: Arc<SyncLog>,
    /// Latest window median offset (ms), or [`NO_OFFSET`].
    offset_ms: AtomicI64,
}

impl Default for AvProbe {
    fn default() -> Self {
        Self {
            video: SyncLog::default(),
            audio: Arc::new(SyncLog::default()),
            offset_ms: AtomicI64::new(NO_OFFSET),
        }
    }
}

impl AvProbe {
    /// The latest measured on-air offset in ms (video raw − audio raw; positive
    /// = audio late, negative = audio early), or `None` before a measurement.
    #[must_use]
    pub fn offset_ms(&self) -> Option<i64> {
        let v = self.offset_ms.load(Ordering::Relaxed);
        (v != NO_OFFSET).then_some(v)
    }
}

type Probes = HashMap<String, Arc<AvProbe>>;
struct Registry {
    writer: Mutex<()>,
    published: multiview_framestore::SwapCell<Arc<Probes>>,
}
fn registry() -> &'static Registry {
    static PROBES: OnceLock<Registry> = OnceLock::new();
    PROBES.get_or_init(|| Registry {
        writer: Mutex::new(()),
        published: multiview_framestore::SwapCell::new(Arc::default()),
    })
}

/// The process-wide probe for source `id` within its current lifecycle.
/// Engine producers must use the lifecycle-checked pipeline accessor.
/// Takes a mutex: call once per plan/loop, never per frame.
pub fn probe(id: &str) -> Arc<AvProbe> {
    let r = registry();
    let _guard = r.writer.lock().unwrap_or_else(PoisonError::into_inner);
    let current = r.published.load();
    if let Some(p) = current.get(id) {
        return Arc::clone(p);
    }
    let mut next = (*current).clone();
    let p = Arc::new(AvProbe::default());
    next.insert(id.to_owned(), Arc::clone(&p));
    r.published.store(Arc::new(next));
    p
}

/// Called under the lifecycle lock, before admitting any replacement writer.
#[cfg(any(feature = "ffmpeg", test))]
pub(crate) fn retire(id: &str) {
    let r = registry();
    let _guard = r.writer.lock().unwrap_or_else(PoisonError::into_inner);
    let current = r.published.load();
    if current.contains_key(id) {
        let mut next = (*current).clone();
        next.remove(id);
        r.published.store(Arc::new(next));
    }
}

/// The latest offset (ms) for each source that has one, for the status API.
#[must_use]
pub fn offsets() -> HashMap<String, i64> {
    let map = registry().published.load();
    map.iter()
        .filter_map(|(id, p)| p.offset_ms().map(|o| (id.clone(), o)))
        .collect()
}

/// Video side: record a published live frame (non-blocking).
pub fn record_video(probe: &AvProbe, at: multiview_core::time::MediaTime, raw_ns: Option<i64>) {
    if let Some(raw) = raw_ns {
        probe.video.push(at.as_nanos(), raw, 0);
    }
}

/// The per-tick meter run on the bake consumer.
#[derive(Debug)]
pub struct AvMeter {
    cadence: multiview_core::time::Rational,
    rate: u32,
    window: HashMap<String, Window>,
    window_start: Option<std::time::Instant>,
}

#[derive(Debug)]
struct Window {
    probe: Arc<AvProbe>,
    values: Vec<i64>,
    /// Ticks with the sound of one item over the picture of another.
    other_item: u32,
    seen: bool,
    missing: bool,
}

/// How often the window is summarised and logged.
const WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

impl AvMeter {
    /// A meter for an output clock at `cadence` and a bus at `rate` Hz.
    #[must_use]
    pub fn new(cadence: multiview_core::time::Rational, rate: u32) -> Self {
        Self {
            cadence,
            rate,
            window: HashMap::new(),
            window_start: None,
        }
    }

    /// Sample every live source at output tick `tick_index`: the tile's latched
    /// video raw PTS at `pts_at(tick)` and the audio raw PTS at the bus's
    /// sample position `frame` for that tick (`SampleClock::total_at(tick)`).
    pub fn sample(&mut self, ids: &[String], tick_index: u64, frame: i64) {
        self.sample_routes(ids.iter().map(String::as_str), tick_index, frame);
    }

    pub(crate) fn sample_routes<'a>(
        &mut self,
        ids: impl Iterator<Item = &'a str>,
        tick_index: u64,
        frame: i64,
    ) {
        let probes = registry().published.load();
        let now_ns = multiview_core::time::MediaTime::from_tick(
            i64::try_from(tick_index).unwrap_or(i64::MAX),
            self.cadence,
        )
        .as_nanos();
        for id in ids {
            let Some(p) = probes.get(id) else { continue };
            let w = match self.window.get_mut(id) {
                Some(w) => w,
                None => self.window.entry(id.to_owned()).or_insert_with(|| Window {
                    probe: Arc::clone(p),
                    values: Vec::new(),
                    other_item: 0,
                    seen: false,
                    missing: false,
                }),
            };
            if !Arc::ptr_eq(&w.probe, p) {
                w.values.clear();
                w.other_item = 0;
                w.missing = false;
                w.probe = Arc::clone(p);
            }
            w.seen = true;
            let values = &mut w.values;
            let (Some(v), Some(a)) = (
                p.video.video_raw_at(now_ns),
                p.audio.audio_raw_at(frame, self.rate),
            ) else {
                continue;
            };
            // Picture and sound of one item can sit whole 33-bit clock cycles
            // apart (#602). That is no offset.
            let apart = multiview_audio::store::wrap_reduce_ns(i128::from(v) - i128::from(a));
            let offset = i64::try_from(apart / 1_000_000).unwrap_or(i64::MAX);
            if offset.saturating_abs() > SAME_CLOCK_MS {
                w.other_item = w.other_item.saturating_add(1);
            } else if values.len() < 1_000 {
                values.push(offset);
            }
        }
        self.window.retain(|_, window| {
            if !window.seen {
                window.probe.offset_ms.store(NO_OFFSET, Ordering::Relaxed);
                return false;
            }
            window.seen = false;
            true
        });
        let start = *self
            .window_start
            .get_or_insert_with(std::time::Instant::now);
        if start.elapsed() >= WINDOW {
            self.window_start = Some(std::time::Instant::now());
            self.flush();
        }
    }

    fn flush(&mut self) {
        for (id, window) in &mut self.window {
            let p = &window.probe;
            let values = &mut window.values;
            let other_item = std::mem::take(&mut window.other_item);
            if values.is_empty() {
                p.offset_ms.store(NO_OFFSET, Ordering::Relaxed);
                if window.missing {
                    continue;
                }
                window.missing = true;
                tracing::info!(source = %id, other_item, "a/v offset: not measurable (no locked audio or no video)");
                continue;
            }
            window.missing = false;
            values.sort_unstable();
            let min = values.first().copied().unwrap_or(0);
            let max = values.last().copied().unwrap_or(0);
            let median = values.get(values.len() / 2).copied().unwrap_or(0);
            p.offset_ms.store(median, Ordering::Relaxed);
            tracing::info!(
                source = %id,
                av_offset_ms_min = min,
                av_offset_ms_median = median,
                av_offset_ms_max = max,
                samples = values.len(),
                other_item,
                "a/v offset (video raw pts - audio raw pts at the same output instant; + = audio late)"
            );
            values.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[cfg(feature = "ffmpeg")]
    #[test]
    fn equal_count_swap_reclassification_and_late_writers_are_fenced() {
        use crate::pipeline::{
            begin_live_lifecycle, live_measurement_probe, remove_live_lifecycle,
        };
        use multiview_audio::{program::ProgramBus, store::AudioStore};
        let cadence = multiview_core::time::Rational::new(30, 1);
        let format = crate::audio::canonical_format();
        let mut bus = ProgramBus::new(format, cadence);
        let timeline = || Arc::new(AudioStore::timeline(format, 1600));
        let mut m = AvMeter::new(cadence, 48000);
        let a = "av-epoch-A";
        let b = "av-epoch-B";
        let first = begin_live_lifecycle(a);
        let old = live_measurement_probe(a, first).unwrap();
        old.video.push(0, 20_000_000, 0);
        old.audio.placed(0, 1600, 0);
        let route = bus.add_source(a, timeline(), 1.0);
        m.sample_routes(bus.timeline_sources(), 0, 0);
        m.flush();
        assert_eq!(offsets().get(a), Some(&20));
        assert!(bus.remove_source(route));
        remove_live_lifecycle(a);
        assert!(live_measurement_probe(a, first).is_none());
        assert!(live_measurement_probe(a, 0).is_none());
        let pb = live_measurement_probe(b, begin_live_lifecycle(b)).unwrap();
        pb.video.push(0, 70_000_000, 0);
        pb.audio.placed(1600, 1600, 0);
        let route = bus.add_source(b, timeline(), 1.0);
        assert_eq!(bus.live_strip_count(), 1);
        m.sample_routes(bus.timeline_sources(), 1, 1600);
        m.flush();
        assert_eq!(offsets().get(b), Some(&70));
        assert!(!offsets().contains_key(a));
        bus.repoint(route, Arc::new(AudioStore::new(format, 1600)))
            .unwrap();
        assert_eq!(bus.live_strip_count(), 1);
        m.sample_routes(bus.timeline_sources(), 2, 3200);
        assert!(m.window.is_empty());
        assert!(!offsets().contains_key(b));
        assert!(bus.remove_source(route));
        remove_live_lifecycle(b);
        bus.add_source(a, timeline(), 1.0);
        let pa = live_measurement_probe(a, begin_live_lifecycle(a)).unwrap();
        assert!(!Arc::ptr_eq(&old, &pa));
        assert!(live_measurement_probe(a, first).is_none());
        old.video.push(0, 999_000_000, 0);
        old.audio.placed(4800, 1600, 0);
        m.sample_routes(bus.timeline_sources(), 3, 4800);
        m.flush();
        assert!(!offsets().contains_key(a));
        assert!(m.window[a].missing);
        pa.video.push(0, 25_000_000, 0);
        pa.audio.placed(6400, 1600, 0);
        m.sample_routes(bus.timeline_sources(), 4, 6400);
        m.flush();
        assert_eq!(offsets().get(a), Some(&25));
        assert!(!m.window[a].missing);
        m.sample_routes(bus.timeline_sources(), 4, 6400);
        let replacement = live_measurement_probe(a, begin_live_lifecycle(a)).unwrap();
        replacement.video.push(0, 10_000_000, 0);
        replacement.audio.placed(8000, 1600, 0);
        m.sample_routes(bus.timeline_sources(), 5, 8000);
        m.flush();
        assert_eq!(offsets().get(a), Some(&10));
        m.flush();
        assert!(!offsets().contains_key(a));
        remove_live_lifecycle(a);
    }

    /// #734: at the end of a break the programme's sound starts while the ad's
    /// last picture still stands. That is no lip-sync error of minus 23 hours.
    #[test]
    fn sound_over_the_picture_of_another_item_is_counted_not_measured() {
        let id = "av-other-item";
        let mut meter = AvMeter::new(multiview_core::time::Rational::new(30, 1), 48_000);
        let probe = probe(id);
        // The picture stands on the ad (raw 30 s) up to tick 60, then the
        // programme (raw 83 000 s) shows. Its sound is there from tick 0.
        probe.video.push(0, 30_000_000_000, 0);
        probe.video.push(2_000_000_000, 83_002_010_000_000, 0);
        probe.audio.placed(0, 480_000, 83_000_000_000_000);
        let ids = [id.to_owned()];
        for tick in 0..60 {
            meter.sample(&ids, tick, i64::try_from(tick).unwrap() * 1_600);
        }
        assert_eq!(meter.window[id].other_item, 60);
        meter.flush();
        assert!(!offsets().contains_key(id), "nothing measurable yet");

        meter.sample(&ids, 60, 96_000);
        assert_eq!(meter.window[id].other_item, 0);
        meter.flush();
        assert_eq!(offsets().get(id), Some(&10));
        retire(id);
    }

    /// #602: after a clock wrap the picture and the sound of one item can be
    /// numbered whole cycles apart. The offset is still the small one.
    #[test]
    fn a_whole_clock_cycle_between_picture_and_sound_is_no_offset() {
        const CYCLE_NS: i64 = 95_443_717_688_889;
        let id = "av-wrapped";
        let mut meter = AvMeter::new(multiview_core::time::Rational::new(30, 1), 48_000);
        let probe = probe(id);
        for cycles in [-3, -1, 1, 3] {
            probe.video.push(0, 60_040_000_000, 0);
            probe
                .audio
                .placed(0, 480_000, 60_000_000_000 + cycles * CYCLE_NS);
            meter.sample(&[id.to_owned()], 0, 0);
            assert_eq!(meter.window[id].other_item, 0, "{cycles} cycles");
            meter.flush();
            assert_eq!(offsets().get(id), Some(&40), "{cycles} cycles");
        }
        retire(id);
    }

    #[test]
    fn ten_thousand_ids_keep_one_window_and_release_retired_probes() {
        use multiview_audio::{program::ProgramBus, store::AudioStore, AudioFormat, ChannelLayout};
        let cadence = multiview_core::time::Rational::new(30, 1);
        let format = AudioFormat::new(48000, ChannelLayout::Stereo);
        let mut bus = ProgramBus::new(format, cadence);
        let store = Arc::new(AudioStore::timeline(format, 1600));
        let mut meter = AvMeter::new(cadence, 48_000);
        let mut previous = std::sync::Weak::new();
        let mut legacy_visits = 0;
        let mut actual_visits = 0;
        for tick in 0..10_000 {
            let id = format!("av-churn-{tick}");
            let p = probe(&id);
            let route = bus.add_source(&id, Arc::clone(&store), 1.0);
            let frame = bus.position_at(tick);
            assert_eq!(frame, i64::try_from(tick).unwrap() * 1600);
            assert_eq!(bus.tick_to(tick + 1).frame_count(), 1600);
            meter.sample_routes(bus.timeline_sources(), tick, frame);
            assert!(bus.remove_source(route));
            assert_eq!(meter.window.len(), 1);
            // The published map is process-wide. If a test beside this one was
            // reading it as the probe retired, `SwapCell` keeps that map until
            // its slot is reused, so publish until it is. A probe still held
            // after that is a leak.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while previous.strong_count() != 0 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "a retired probe is still held"
                );
                drop(probe("av-churn-reuse"));
                retire("av-churn-reuse");
            }
            // The prior meter visited all IDs ever sampled on each flush.
            legacy_visits += 2 * (tick + 1);
            actual_visits += 2 * meter.window.len();
            meter.flush();
            meter.flush();
            assert!(meter.window[&id].missing);
            previous = Arc::downgrade(&p);
            retire(&id);
            assert!(!registry()
                .published
                .load()
                .keys()
                .any(|k| k.starts_with("av-churn-")));
            if tick % 2500 == 2499 {
                if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
                    println!(
                        "ids={} {:?}",
                        tick + 1,
                        status.lines().find(|s| s.starts_with("VmRSS:"))
                    );
                }
            }
        }
        meter.sample(&[], 10000, 16_000_000);
        assert!(meter.window.is_empty());
        assert_eq!(legacy_visits, 100_010_000);
        assert_eq!(actual_visits, 20_000);
    }

    #[test]
    fn missing_membership_clears_a_published_offset_and_evicts_the_window() {
        let id = String::from("av-removed-route");
        let p = probe(&id);
        p.video.push(0, 50_000_000, 0);
        p.audio.placed(0, 1600, 0);
        let mut meter = AvMeter::new(multiview_core::time::Rational::new(30, 1), 48_000);
        meter.sample(std::slice::from_ref(&id), 0, 0);
        meter.flush();
        assert_eq!(p.offset_ms(), Some(50));
        meter.sample(&[], 1, 1600);
        assert_eq!(p.offset_ms(), None);
        assert!(meter.window.is_empty());
    }

    /// Video and audio placed through the same mapping measure 0. Audio 200 ms
    /// late (at an output instant it carries older source time than the picture)
    /// measures +200.
    #[test]
    fn a_locked_source_measures_zero_and_a_slip_measures_the_slip() {
        let cadence = multiview_core::time::Rational::new(30, 1);
        for (slip_ms, want) in [(0i64, 0i64), (200, 200)] {
            let id = format!("av-test-{slip_ms}");
            let p = probe(&id);
            // Video: raw 100 s + k/30 at output 10 s + k/30.
            for k in 0..300i64 {
                let at = 10_000_000_000 + k * 1_000_000_000 / 30;
                record_video(
                    &p,
                    multiview_core::time::MediaTime::from_nanos(at),
                    Some(100_000_000_000 + k * 1_000_000_000 / 30),
                );
            }
            // Audio: raw 100 s minus the slip at output 10 s, so the sound is late.
            p.audio
                .placed(480_000, 480_000, 100_000_000_000 - slip_ms * 1_000_000);
            let mut m = AvMeter::new(cadence, 48_000);
            let ids = vec![id.clone()];
            for tick in 330..390u64 {
                let frame = i64::try_from(tick * 1_600).unwrap();
                m.sample(&ids, tick, frame);
            }
            m.flush();
            assert_eq!(p.offset_ms(), Some(want), "slip {slip_ms}");
        }
    }
}
