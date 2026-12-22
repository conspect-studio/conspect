//! Clock harness for the UDP chaos tests (`chaos_flood.rs`, `stall_witness.rs`,
//! loaded with `#[path = "common/witness.rs"] mod common;`):
//! the REAL engine tick loop (`EngineRuntime` + `RealtimePacer` +
//! `MonotonicTimeSource`) on its own "program" runtime, a per-tick record, and
//! the **stall witness** (issue #321).
//!
//! Why the witness: the engine absorbs a stall it cannot prevent (the whole
//! process descheduled by the host) by emitting last-good repeats under fresh
//! ticks (ADR-T018); that is the design working. Asserting `repeats == 0`
//! asserted that the CI host never stalls the process for more than a period,
//! which no code under test can promise (macOS run 43192931229: one ~104 ms
//! process stall, three repeats, door off). The witness is a plain std thread
//! that sleeps 1 ms in a loop on the same time base as the tick deadlines and
//! records every sleep longer than [`MIN_GAP_NS`]: while it was not running, the
//! process was not running. Each gap is stamped *inside* the sleep (the clock
//! read just before `sleep` and just after it returns), so it holds only time
//! the witness was blocked; a gap counts from [`MIN_GAP_NS`] (5 ms, five
//! sleeps: a real deschedule, not timer jitter).
//!
//! What needs explaining is a **repeat**: the engine's "tick behind"
//! (ADR-T018, `frames_repeated`, the metric issue #289 asserts). A fresh tick
//! that runs a little past a period carries its own tick and PTS (asserted
//! exactly for every tick) and is not behind; the slice-1 suite never asserted
//! on it either. A repeat is **explained** only when its
//! lateness minus the witness-observed stall time inside its `[deadline,
//! emit]` window is less than one period: without the time the process was
//! seen not running, the tick would not have been a period late. The excuse is
//! proportional, never a whole-period pass for any overlap, so a slip the code
//! under test caused (the program runtime blocked or starved while the process
//! ran) stays unexplained even when a stall sits next to it (review PR 333),
//! while a host that deschedules the witness and the clock thread at slightly
//! different moments (macOS CI run 43324610127: gaps of 43.6/76.5 ms against
//! repeats 50/103 ms late) is not blamed on the code. The controls in
//! `stall_witness.rs` prove both.
#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::print_stderr,
    clippy::doc_markdown
)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use multiview_compositor::blend::LinearRgba;
use multiview_compositor::pipeline::{CanvasColor, Nv12Image};
use multiview_core::color::ColorInfo;
use multiview_core::layout::{Canvas, Cell, FitMode, Layout};
use multiview_core::time::{MediaTime, Rational};
use multiview_engine::{
    CompositedFrame, CompositorDrive, EnginePublisher, EngineRuntime, MonotonicTimeSource,
    OutputClock, RealtimePacer, StopSignal, TimeSource,
};
use multiview_framestore::TileStore;

/// 30 fps: an exact rational cadence.
pub const FPS: (i64, i64) = (30, 1);
/// The tick period in whole nanoseconds (for gap thresholds only; expected
/// PTS values come from `MediaTime::from_tick`).
pub const PERIOD_NS: i64 = 1_000_000_000 * FPS.1 / FPS.0;

pub fn cadence() -> Rational {
    Rational::new(FPS.0, FPS.1)
}

pub fn build_drive() -> CompositorDrive<Nv12Image> {
    let mut stores = HashMap::new();
    stores.insert(
        "cam-a".to_owned(),
        Arc::new(TileStore::<Nv12Image>::with_defaults("cam-a")),
    );
    CompositorDrive::new(
        Arc::new(Layout {
            name: "chaos".to_owned(),
            canvas: Canvas {
                width: 64,
                height: 36,
                fps_num: 30,
                fps_den: 1,
            },
            cells: vec![Cell {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
                z: 0,
                fit: FitMode::Contain,
                source: Some("cam-a".to_owned()),
                ..Cell::default()
            }],
        }),
        stores,
        Nv12Image::solid(
            64,
            36,
            16,
            128,
            128,
            ColorInfo::default().resolve_defaults(1920, 1080),
        )
        .unwrap(),
        CanvasColor::default(),
        LinearRgba::TRANSPARENT,
    )
    .unwrap()
}

/// One emitted tick.
#[derive(Debug, Clone, Copy)]
pub struct TickRecord {
    pub index: u64,
    pub pts: MediaTime,
    /// Its deadline on the time source.
    pub deadline: i64,
    /// When `state_of` saw it, on the same time source.
    pub emit: i64,
    pub repeat: bool,
}

impl TickRecord {
    pub fn lateness(&self) -> i64 {
        self.emit - self.deadline
    }
}

#[derive(Debug, Clone)]
pub struct ClockRun {
    pub ticks: Vec<TickRecord>,
    pub expected: u64,
    pub repeats: u64,
    /// Witness gaps `[start, end]` (time-source nanoseconds).
    pub gaps: Vec<(i64, i64)>,
}

/// Whether the witness can attribute a stall on this platform. Linux: yes
/// (build host and ubuntu CI record 0 gaps in an idle 3 s run, and the
/// controls in `stall_witness.rs` show it never excuses a starved clock).
/// macOS: no. On macOS CI (run 43331219140) the witness recorded 255-302 gaps
/// of at least 5 ms in 3 s with no stall injected, and a 136 ms gap while
/// another thread merely spun (headless processes there get coalesced
/// timers), so it can neither prove nor excuse anything; there the suite
/// asserts consecutive indices and exact PTS, and prints the wall-clock tick
/// count and repeats without judging them (whole-process pause vs output budget
/// failure is not distinguishable there).
/// The production target (mda001) is Linux.
pub const WITNESS_RELIABLE: bool = cfg!(target_os = "linux");

/// The shortest witness sleep that counts as a gap: five times the 1 ms sleep.
pub const MIN_GAP_NS: i64 = 5_000_000;

/// The witness thread: sleeps 1 ms in a loop and records every sleep that
/// took at least [`MIN_GAP_NS`], stamped inside the sleep.
struct Witness {
    stop: Arc<AtomicBool>,
    gaps: Arc<Mutex<Vec<(i64, i64)>>>,
    thread: std::thread::JoinHandle<()>,
}

impl Witness {
    fn start(time: Arc<dyn TimeSource>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let gaps = Arc::new(Mutex::new(Vec::new()));
        let (s, g) = (Arc::clone(&stop), Arc::clone(&gaps));
        let thread = std::thread::Builder::new()
            .name("stall-witness".to_owned())
            .spawn(move || {
                while !s.load(Ordering::Relaxed) {
                    let before = time.now_nanos();
                    std::thread::sleep(Duration::from_millis(1));
                    let after = time.now_nanos();
                    if after - before >= MIN_GAP_NS {
                        g.lock().unwrap().push((before, after));
                    }
                }
            })
            .unwrap();
        Self { stop, gaps, thread }
    }

    fn stop(self) -> Vec<(i64, i64)> {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
        let g = self.gaps.lock().unwrap().clone();
        g
    }
}

/// Run the real engine tick loop for `duration` on a 2-worker program runtime.
/// `on_tick(index)` runs inside the tick's `state_of` (on the program runtime):
/// the negative control blocks there.
pub fn run_clock(duration: Duration, on_tick: impl FnMut(u64) + Send + 'static) -> ClockRun {
    run_clock_with_setup_delay(duration, Duration::ZERO, on_tick)
}

/// Expected tick count of a run: whole periods from the clock's seed (tick 0's
/// deadline) to the moment the run returned, on the clock's own time source
/// (issue #638). Measuring from a separate wall-clock instant taken after the
/// seed charged any setup time between the two (a test thread preempted on a
/// loaded 2-core runner) to the clock as "extra" ticks: CI job 141398135459
/// counted 183 ticks against 180 expected with tick 0 78.9 ms late.
pub fn expected_ticks(seed: i64, end: i64) -> u64 {
    ((end - seed).max(0) / PERIOD_NS) as u64
}

/// [`run_clock`] with `setup_delay` of harness time spent after the runtime
/// is seeded and before its loop starts: the setup control in
/// `stall_witness.rs` (issue #638) uses it to prove the expected count is
/// anchored to the seed, not to an instant read after it.
pub fn run_clock_with_setup_delay(
    duration: Duration,
    setup_delay: Duration,
    on_tick: impl FnMut(u64) + Send + 'static,
) -> ClockRun {
    let program_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("program")
        .enable_all()
        .build()
        .unwrap();
    let time: Arc<dyn TimeSource> = Arc::new(MonotonicTimeSource::new());
    let witness = Witness::start(Arc::clone(&time));
    let mut on_tick = on_tick;
    let (records, expected, repeats) = program_rt.block_on(async move {
        let clock = OutputClock::new(cadence()).unwrap();
        let mut runtime =
            EngineRuntime::new(clock, build_drive(), Arc::clone(&time), RealtimePacer);
        let seed = runtime.seed_nanos();
        let deadline_clock = OutputClock::new(cadence()).unwrap();
        let publisher: Arc<EnginePublisher<u64, u64>> = Arc::new(EnginePublisher::new(8));
        let records = Arc::new(Mutex::new(Vec::<TickRecord>::with_capacity(4096)));
        let rec = Arc::clone(&records);
        let ts = Arc::clone(&time);
        let end_time = Arc::clone(&time);
        let time_at_entry = Arc::clone(&time);
        let stop = StopSignal::new();
        let stop2 = stop.clone();
        let repeats = runtime.frames_repeated_counter();
        let phases = runtime.phases();
        std::thread::sleep(setup_delay);
        let entered = time_at_entry.now_nanos();
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(duration).await;
            stop2.stop();
        });
        runtime
            .run(
                &publisher,
                &stop,
                move |f: &CompositedFrame| {
                    let emit = ts.now_nanos();
                    let record = TickRecord {
                        index: f.tick.index,
                        pts: f.tick.pts,
                        deadline: deadline_clock.deadline_nanos(f.tick.index, seed),
                        emit,
                        repeat: f.repeat,
                    };
                    if let Ok(mut r) = rec.lock() {
                        r.push(record);
                    }
                    on_tick(f.tick.index);
                    f.tick.index
                },
                |_| None,
            )
            .await
            .unwrap();
        let end = end_time.now_nanos();
        stopper.await.unwrap();
        let r = records.lock().unwrap().clone();
        // Where a late run lost its time (#722): Linux CI failures all start at
        // tick 1, so name the part of the first tick that was slow.
        if r.iter().any(|t| t.repeat) {
            let p = phases.snapshot();
            let ms = |ns: u64| ns as f64 / 1e6;
            eprintln!(
                "late run: loop entered {:.1} ms after the seed, tick 0 emitted {:.1} ms late; \
                 slowest wake {:.1}, hook {:.1}, composite {:.1}, after {:.1}, publish {:.1} ms",
                (entered - seed) as f64 / 1e6,
                r.first().map_or(0, TickRecord::lateness) as f64 / 1e6,
                ms(p.wake.max_ns),
                ms(p.hook.max_ns),
                ms(p.composite.max_ns),
                ms(p.after.max_ns),
                ms(p.project.max_ns),
            );
        }
        (
            r,
            expected_ticks(seed, end),
            repeats.load(Ordering::Relaxed),
        )
    });
    let gaps = witness.stop();
    ClockRun {
        ticks: records,
        expected,
        repeats,
        gaps,
    }
}

/// The classification of every tick that needed help.
#[derive(Debug, Clone, Default)]
pub struct Classification {
    /// Repeats (the engine's ticks behind).
    pub needing_explanation: usize,
    /// Of those, explained by the witness (see [`classify`]).
    pub explained: usize,
    /// The rest: slips the code under test is responsible for.
    pub unexplained: Vec<(u64, i64, bool)>,
}

pub fn classify(run: &ClockRun) -> Classification {
    let mut c = Classification::default();
    for t in &run.ticks {
        if !t.repeat {
            continue;
        }
        c.needing_explanation += 1;
        if t.lateness() - stalled_within(&run.gaps, t.deadline, t.emit) < PERIOD_NS {
            c.explained += 1;
        } else {
            c.unexplained
                .push((t.index, t.lateness() / 1_000_000, t.repeat));
        }
    }
    c
}

/// Witness-observed stall time inside `[from, to]`: the length of the union of
/// the gaps' intersections with it (gaps never overlap: one thread records
/// them in order).
pub fn stalled_within(gaps: &[(i64, i64)], from: i64, to: i64) -> i64 {
    gaps.iter()
        .map(|&(start, end)| (end.min(to) - start.max(from)).max(0))
        .sum()
}

/// Lateness attributable to the code under test (issue #722 F722-2): raw
/// lateness minus whatever witnessed stall overlaps `[deadline, emit]`,
/// floored at zero. A witnessed host gap is SUBTRACTED, never substituted —
/// so a door-induced delay that happens to sit next to a short, unrelated
/// gap keeps the part the gap cannot explain, instead of being excused
/// whole merely because some gap overlaps its window at all. Meaningful
/// only where [`WITNESS_RELIABLE`] is true (Linux); macOS's witness records
/// gaps with no stall at all and would falsely zero out real lateness.
pub fn attributable_lateness_ns(t: &TickRecord, gaps: &[(i64, i64)]) -> i64 {
    (t.lateness() - stalled_within(gaps, t.deadline, t.emit)).max(0)
}

/// Count of repeats in `run` whose attributable lateness (after subtracting
/// any witnessed stall) is still positive: a repeat the witness only
/// *partly* explains still counts here, even when the unexplained remainder
/// stays under one period and so would not, by itself, fail
/// [`assert_cadence`]'s per-tick check (issue #722 F722-2: a per-tick pass
/// alone can let many small door-induced repeats through unnoticed; this is
/// compared across arms by the caller instead).
pub fn attributable_repeats(run: &ClockRun) -> usize {
    run.ticks
        .iter()
        .filter(|t| t.repeat && attributable_lateness_ns(t, &run.gaps) > 0)
        .count()
}

/// The highest attributable lateness (ns) across every tick in `run`, fresh
/// or repeat (issue #722 F722-2: the on-vs-control bound).
pub fn max_attributable_lateness_ns(run: &ClockRun) -> i64 {
    run.ticks
        .iter()
        .map(|t| attributable_lateness_ns(t, &run.gaps))
        .max()
        .unwrap_or(0)
}

/// The `pct`th percentile (0-100) of attributable lateness (ns) across
/// `run`'s ticks (issue #722 F722-2: the on-vs-control bound).
pub fn attributable_percentile_ns(run: &ClockRun, pct: f64) -> i64 {
    let mut vals: Vec<i64> = run
        .ticks
        .iter()
        .map(|t| attributable_lateness_ns(t, &run.gaps))
        .collect();
    if vals.is_empty() {
        return 0;
    }
    vals.sort_unstable();
    let idx = (((vals.len() - 1) as f64) * pct / 100.0) as usize;
    vals[idx]
}

/// The `pct`th percentile (0-100) of RAW tick lateness (ns), fresh or
/// repeat, across `run`. Used where the stall witness cannot attribute
/// anything (`!WITNESS_RELIABLE`, issue #722 F722-1): an absolute per-leg
/// bound, never a comparison that depends on another leg's runner-load
/// noise.
pub fn lateness_percentile_ns(run: &ClockRun, pct: f64) -> i64 {
    let mut vals: Vec<i64> = run.ticks.iter().map(TickRecord::lateness).collect();
    if vals.is_empty() {
        return 0;
    }
    vals.sort_unstable();
    let idx = (((vals.len() - 1) as f64) * pct / 100.0) as usize;
    vals[idx]
}

/// The worst RAW tick lateness (ns) across `run`. See
/// [`lateness_percentile_ns`] for when this applies.
pub fn max_lateness_ns(run: &ClockRun) -> i64 {
    run.ticks
        .iter()
        .map(TickRecord::lateness)
        .max()
        .unwrap_or(0)
}

pub fn report(name: &str, r: &ClockRun) {
    let mut late: Vec<i64> = r.ticks.iter().map(TickRecord::lateness).collect();
    late.sort_unstable();
    let max = late.last().copied().unwrap_or(0);
    let c = classify(r);
    let longest_gap = r.gaps.iter().map(|(s, e)| e - s).max().unwrap_or(0);
    eprintln!(
        "chaos {name}: ticks {} (expected {}) repeats {} late>1 period {} max lateness {:.3} ms; \
         witness gaps {} (longest {:.1} ms); needing explanation {}, explained {}, unexplained {:?}",
        r.ticks.len(),
        r.expected,
        r.repeats,
        r.ticks.iter().filter(|t| t.lateness() > PERIOD_NS).count(),
        max as f64 / 1e6,
        r.gaps.len(),
        longest_gap as f64 / 1e6,
        c.needing_explanation,
        c.explained,
        c.unexplained
    );
}

/// The chaos suite's per-arm assertion (issues #289, #321), also used by the
/// `stall_witness.rs` controls: exact indices and PTS on every platform. Linux,
/// where [`WITNESS_RELIABLE`] is true, also checks wall-clock tick count and zero
/// unexplained repeats. Other platforms have shared-runner whole-process pauses,
/// so wall-clock tick count is not attributable there. Absolute, never relative
/// to another arm.
pub fn assert_cadence(name: &str, r: &ClockRun) {
    assert_shape(name, r);
    let c = classify(r);
    if !WITNESS_RELIABLE {
        eprintln!(
            "{name}: {} repeats not judged (the stall witness is unreliable on this platform; \
             see WITNESS_RELIABLE)",
            c.needing_explanation
        );
        return;
    }
    assert!(
        c.unexplained.is_empty(),
        "{name}: {} repeats/slips not explained by a whole-process stall: {:?} (gaps {:?})",
        c.unexplained.len(),
        c.unexplained,
        r.gaps
    );
}

/// Assert emitted-tick shape. Compare the wall-clock tick budget only on
/// platforms where the witness clock is reliable: a host pause can otherwise
/// reduce emitted ticks without showing a cadence defect. Every platform still
/// checks consecutive indices, exact PTS, and repeat-counter consistency.
pub fn assert_shape(name: &str, r: &ClockRun) {
    assert_shape_with_clock_reliable(name, r, WITNESS_RELIABLE);
}

fn assert_shape_with_clock_reliable(name: &str, r: &ClockRun, clock_reliable: bool) {
    let ticks = r.ticks.len() as u64;
    assert!(
        ticks > 0,
        "{name}: clock made no progress: zero ticks captured"
    );
    if clock_reliable {
        assert!(
            ticks + 2 >= r.expected && ticks <= r.expected + 2,
            "{name}: one frame per tick: {ticks} vs expected {}",
            r.expected
        );
    }
    for pair in r.ticks.windows(2) {
        assert_eq!(
            pair[1].index,
            pair[0].index + 1,
            "{name}: consecutive tick indices"
        );
    }
    for t in &r.ticks {
        let expected = MediaTime::from_tick(i64::try_from(t.index).unwrap(), cadence());
        assert_eq!(
            t.pts, expected,
            "{name}: PTS of tick {} from the tick",
            t.index
        );
    }
    // The engine's `frames_repeated` counter must count the exact same set
    // of ticks this harness marks `repeat` (issue #722 F722-2): every
    // `frames_repeated.fetch_add` in `EngineRuntime::run_loop` happens on a
    // tick this harness also records with `repeat: f.repeat` taken straight
    // from the same `CompositedFrame`, INCLUDING the very first tick's
    // compose-deadline placeholder (`CompositorDrive::placeholder_frame`,
    // `repeat: true` unconditionally — it has nothing to repeat yet, but it
    // is still counted in `frames_repeated`). A mismatch here means some
    // increment of the counter is not reflected in the record stream (or
    // vice versa), so every other assertion in this module — which judges
    // only `t.repeat` records — would be judging an incomplete picture of
    // what the counter promises callers (telemetry, the degradation loop).
    let recorded_repeats = r.ticks.iter().filter(|t| t.repeat).count() as u64;
    assert_eq!(
        r.repeats, recorded_repeats,
        "{name}: frames_repeated counter ({}) must equal the number of captured \
         TickRecords marked repeat ({recorded_repeats}): every counter increment is a \
         record's repeat flag, with no exceptions (the first-tick placeholder included)",
        r.repeats
    );
}

/// The assertion #321 retired: "no tick ever repeated". It attributes host
/// stalls (which the clock absorbs by design) to the code under test.
pub fn old_assert_cadence(name: &str, r: &ClockRun) {
    let ticks = r.ticks.len() as u64;
    assert!(
        ticks + 2 >= r.expected && ticks <= r.expected + 2,
        "{name}: one frame per tick"
    );
    assert_eq!(r.repeats, 0, "{name}: no tick fell behind compose");
}

#[cfg(test)]
mod shape_tests {
    use super::{assert_shape_with_clock_reliable, cadence, ClockRun, TickRecord};
    use multiview_core::time::MediaTime;

    fn run(indices: &[u64], expected: u64) -> ClockRun {
        ClockRun {
            ticks: indices
                .iter()
                .map(|&index| TickRecord {
                    index,
                    pts: MediaTime::from_tick(i64::try_from(index).unwrap(), cadence()),
                    deadline: 0,
                    emit: 0,
                    repeat: false,
                })
                .collect(),
            expected,
            repeats: 0,
            gaps: Vec::new(),
        }
    }

    #[test]
    fn unreliable_host_pause_skips_wall_clock_budget_but_keeps_tick_shape() {
        // A real run can be paused by the host and emit fewer frames than its
        // elapsed-time estimate; macOS must not fail that unrelated budget.
        assert_shape_with_clock_reliable("paused host", &run(&[0, 1, 2], 120), false);
    }

    #[test]
    #[should_panic(expected = "clock made no progress")]
    fn unreliable_clock_still_rejects_zero_ticks() {
        assert_shape_with_clock_reliable("stopped", &run(&[], 120), false);
    }

    #[test]
    #[should_panic(expected = "one frame per tick")]
    fn reliable_clock_keeps_expected_count_tolerance() {
        assert_shape_with_clock_reliable("short run", &run(&[0, 1, 2], 120), true);
    }

    #[test]
    #[should_panic(expected = "consecutive tick indices")]
    fn unreliable_clock_still_rejects_index_gap() {
        assert_shape_with_clock_reliable("index gap", &run(&[0, 2], 2), false);
    }

    #[test]
    #[should_panic(expected = "PTS of tick")]
    fn unreliable_clock_still_rejects_wrong_pts() {
        let mut bad = run(&[0, 1], 2);
        bad.ticks[1].pts = MediaTime::from_tick(7, cadence());
        assert_shape_with_clock_reliable("bad pts", &bad, false);
    }
}
