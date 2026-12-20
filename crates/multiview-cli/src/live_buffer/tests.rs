#![allow(clippy::expect_used, clippy::unwrap_used, clippy::indexing_slicing)]
use super::*;

#[test]
fn report_reflects_the_source_stats() {
    let src = SourceBuffer::new(BufferConfig::default(), 10 * SEC);
    src.stats.target_ms.store(18_000, Ordering::Relaxed);
    src.stats.underruns.store(2, Ordering::Relaxed);
    let r = src.report();
    assert_eq!(r["mode"], "auto");
    assert_eq!(r["target_ms"], 18_000);
    assert_eq!(r["underruns"], 2);
    let replacement = SourceBuffer::new(BufferConfig::default(), 10 * SEC);
    assert_eq!(replacement.report()["underruns"], 0);
}

#[test]
fn timing_owner_counts_a_late_burst_and_saturates_without_repeating_a_stamp() {
    let mut src = SourceBuffer::new(BufferConfig::default(), 3 * SEC);
    let mut play = Playout::new(P);
    let first = src.place(&mut play, 0, 0, 0);
    let late = src.place(&mut play, P, 12 * SEC, 12 * SEC);
    assert!(late.at > first.at);
    assert_eq!(src.report()["underruns"], 1);
    assert!(src.target() >= 12 * SEC);
    let last = src.place(&mut play, 2 * P, i64::MAX, i64::MAX);
    assert_eq!(last.at, i64::MAX);
    assert!(!src.place(&mut play, 3 * P, i64::MAX, i64::MAX).publish);
}

const P: i64 = 40 * MS; // 25 fps

/// cnn-usa shape: 5.6 s segments (140 frames) that arrive whole, each
/// after a fetch of `fetch(i)` seconds once the previous one finished.
fn run_segments(
    segments: usize,
    mut fetch: impl FnMut(usize) -> i64,
    cfg: &BufferConfig,
) -> (Vec<Placed>, DelayHistogram) {
    let mut hist = DelayHistogram::new(140.0);
    let mut play = Playout::new(P);
    let mut out = Vec::new();
    let mut arrival = 0_i64;
    let mut now = 0_i64;
    let mut pts = 0_i64;
    for i in 0..segments {
        arrival += fetch(i);
        for _ in 0..140 {
            let target = target_delay(cfg, &hist, 6 * SEC);
            now = now.max(arrival);
            let placed = play.place(pts, arrival, now, target, &mut hist);
            // The ingest thread waits for the release instant.
            now = now.max(placed.release);
            out.push(placed);
            pts += P;
        }
    }
    (out, hist)
}

fn stamps_strictly_increase(placed: &[Placed]) -> bool {
    let shown: Vec<i64> = placed.iter().filter(|p| p.publish).map(|p| p.at).collect();
    shown.windows(2).all(|w| w[1] > w[0])
}

#[test]
fn a_steady_bursty_source_converges_and_stops_underrunning() {
    // Fetches of 3..12 s for 5.6 s segments, averaging just under real time
    // would never be steady; use a source that keeps up on average (5.6 s)
    // with jitter of +-3 s.
    let jitter = [
        5_600, 8_600, 2_600, 5_600, 7_000, 4_200, 5_600, 8_000, 3_200, 5_600,
    ];
    let (placed, hist) = run_segments(
        60,
        |i| jitter[i % jitter.len()] * MS,
        &BufferConfig::default(),
    );
    assert!(stamps_strictly_increase(&placed));
    let late: Vec<usize> = placed
        .iter()
        .enumerate()
        .filter(|(_, p)| p.adjust == Adjust::Underrun)
        .map(|(i, _)| i)
        .collect();
    // Early underruns teach the histogram; none in the last half.
    assert!(
        late.iter().all(|&i| i < placed.len() / 2),
        "late underruns at {late:?}"
    );
    let p95 = hist.quantile(0.95).expect("samples");
    assert!((5 * SEC..=12 * SEC).contains(&p95), "p95 {p95}");
}

#[test]
fn the_first_frame_waits_the_target_so_one_slow_segment_is_covered() {
    let mut hist = DelayHistogram::new(140.0);
    let mut play = Playout::new(P);
    let first = play.place(0, 0, 0, 8 * SEC, &mut hist);
    assert_eq!(first.adjust, Adjust::Anchor);
    assert_eq!(first.at, 8 * SEC);
    assert_eq!(first.release, 8 * SEC - LIVE_HOLD);
    assert_eq!(first.playout_delay, 8 * SEC);
    // The rest of the first segment arrived with it; the ingest thread
    // releases each frame on time.
    let mut now = first.release;
    for k in 1..140 {
        let placed = play.place(k * P, 0, now, 8 * SEC, &mut hist);
        // Within a burst the fastest arrival moves to the newest frame, so
        // a fixed target may trim single frames; nothing steps.
        assert!(matches!(placed.adjust, Adjust::None | Adjust::Shrink));
        now = now.max(placed.release);
    }
    // The next segment arrives 7 s after the first (a slow fetch for 5.6 s
    // of media) and is still on time: no underrun, no step.
    let next = play.place(140 * P, 7 * SEC, now.max(7 * SEC), 8 * SEC, &mut hist);
    assert!(
        matches!(next.adjust, Adjust::None | Adjust::Shrink),
        "{:?}",
        next.adjust
    );
    assert!(next.at >= now + MIN_LEAD, "still ahead of output time");
}

#[test]
fn growth_is_one_period_per_held_frame() {
    let mut hist = DelayHistogram::new(140.0);
    let mut play = Playout::new(P);
    let target = 10 * SEC;
    let mut prev = play.place(0, 0, 0, 3 * SEC, &mut hist);
    let mut now = prev.release;
    for k in 1..400 {
        let placed = play.place(k * P, now, now, target, &mut hist);
        let step = placed.at - prev.at;
        match placed.adjust {
            Adjust::Grow => assert_eq!(step, 2 * P, "one held frame"),
            Adjust::None => assert_eq!(step, P),
            other => panic!("unexpected {other:?}"),
        }
        now = placed.release.max(now);
        prev = placed;
    }
}

#[test]
fn shrinking_drops_single_frames_and_never_repeats_a_stamp() {
    let mut hist = DelayHistogram::new(140.0);
    let mut play = Playout::new(P);
    // Start with a large delay, then ask for a small one.
    play.place(0, 0, 0, 13 * SEC, &mut hist);
    let mut placed = Vec::new();
    let mut now = 0;
    for k in 1..1_000 {
        let p = play.place(k * P, now, now, 3 * SEC, &mut hist);
        now = now.max(p.release);
        placed.push(p);
    }
    let drops = placed.iter().filter(|p| !p.publish).count();
    assert!((35..=40).contains(&drops), "one per 25 frames: {drops}");
    assert!(stamps_strictly_increase(&placed));
}

#[test]
fn a_stall_is_one_underrun_step_then_steady() {
    let mut hist = DelayHistogram::new(140.0);
    let mut play = Playout::new(P);
    let t = 4 * SEC;
    let first = play.place(0, 0, 0, t, &mut hist);
    // Frame 1 arrives 10 s late.
    let late = play.place(P, 10 * SEC, 10 * SEC, t, &mut hist);
    assert_eq!(late.adjust, Adjust::Underrun);
    assert_eq!(
        late.at,
        10 * SEC + LIVE_HOLD + MIN_LEAD,
        "half of 4 s is below the floor"
    );
    assert!(late.at > first.at);
    let next = play.place(2 * P, 10 * SEC, 10 * SEC, t, &mut hist);
    assert_eq!(next.at - late.at, P);
    assert_eq!(next.adjust, Adjust::None);
}

#[test]
fn a_hole_in_the_source_plays_through_contiguously() {
    let mut hist = DelayHistogram::new(140.0);
    let mut play = Playout::new(P);
    let a = play.place(0, 0, 0, 4 * SEC, &mut hist);
    let b = play.place(5_600 * MS, 0, 0, 4 * SEC, &mut hist);
    assert_eq!(b.adjust, Adjust::GapClose);
    assert_eq!(b.at - a.at, P);
    let c = play.place(5_640 * MS, 0, 0, 4 * SEC, &mut hist);
    assert_eq!(c.at - b.at, P);
}

#[test]
fn target_respects_floor_cap_and_fixed_mode() {
    let mut hist = DelayHistogram::new(10.0);
    let auto = BufferConfig::default();
    assert_eq!(
        target_delay(&auto, &hist, 6 * SEC),
        12 * SEC,
        "initial estimate counts once, before measured jitter"
    );
    let mut stable = DelayHistogram::new(1.0);
    for _ in 0..100 {
        stable.add(MS);
    }
    assert_eq!(target_delay(&auto, &stable, 6 * SEC), 6 * SEC);
    for _ in 0..1_000 {
        hist.add(50 * SEC);
    }
    assert_eq!(target_delay(&auto, &hist, 6 * SEC), 30 * SEC, "cap");
    let fixed = BufferConfig {
        mode: BufferMode::Fixed,
        target_ms: 12_000,
        ..BufferConfig::default()
    };
    assert_eq!(target_delay(&fixed, &hist, 6 * SEC), 12 * SEC);
    let low_floor = BufferConfig {
        min_ms: Some(0),
        ..fixed
    };
    assert_eq!(target_delay(&low_floor, &hist, 6 * SEC), 12 * SEC);
}

#[test]
fn an_underrun_resumes_at_half_a_large_target() {
    let mut hist = DelayHistogram::new(140.0);
    let mut play = Playout::new(P);
    play.place(0, 0, 0, 12 * SEC, &mut hist);
    let late = play.place(P, 30 * SEC, 30 * SEC, 12 * SEC, &mut hist);
    assert_eq!(late.adjust, Adjust::Underrun);
    assert_eq!(late.at, 36 * SEC);
    assert_eq!(frame_period_ns(30_000, 1_001), 33_366_666);
    assert_eq!(frame_period_ns(0, 1), 33_333_333);
}

/// The startup burst: three segments (16.8 s) arrive at once. Waiting the
/// target on top of them held cnn-usa 26-32 s behind a 10-12 s target.
#[test]
fn a_startup_burst_is_skipped_down_to_the_target_before_anything_shows() {
    let mut hist = DelayHistogram::new(140.0);
    let mut play = Playout::new(P);
    let target = 8 * SEC;
    let newest = 16_800 * MS;
    let mut skipped = 0;
    let mut k = 0;
    while play.skip_backlog(k * P, 0, newest - k * P, target) {
        skipped += 1;
        k += 1;
    }
    assert_eq!(skipped * P, newest - target, "skips exactly the excess");
    let first = play.place(k * P, 0, 0, target, &mut hist);
    assert_eq!(first.adjust, Adjust::Anchor);
    assert!(
        first.at <= LIVE_HOLD + MIN_LEAD,
        "the queue is the cushion: {}",
        first.at
    );
    assert!(
        !play.skip_backlog((k + 1) * P, 0, target * 2, target),
        "only before the anchor"
    );
}

/// Steady frames must not republish the anchor: live-audio was promised a
/// publish per timing change, not per frame.
#[test]
fn the_mapping_is_constant_across_steady_frames_and_moves_on_a_jump() {
    let base = raw_to_output_offset(0, 9 * SEC);
    for k in 1..1_000 {
        let now = raw_to_output_offset(k * P, 9 * SEC + k * P);
        assert!(!mapping_moved(Some(base), Some(now)), "frame {k}");
    }
    // One held frame, and a raw jump the normalizer absorbed.
    let held = raw_to_output_offset(P, 9 * SEC + 2 * P);
    assert!(mapping_moved(Some(base), Some(held)));
    let jump = raw_to_output_offset(90 * SEC, 9 * SEC + P);
    assert!(mapping_moved(Some(base), Some(jump)));
    assert!(!mapping_moved(None, Some(base)));
    assert!(!mapping_moved(Some(base), None));
}

#[test]
fn source_override_validates_one_source_and_reports_fixed_mode() {
    let policy = configured_target("fox-news", r#"{"fox-news":15000,"cnn-usa":12000}"#)
        .expect("source override");
    assert_eq!(policy.mode, BufferMode::Fixed);
    assert_eq!(
        target_delay(&policy, &DelayHistogram::new(1.0), 10 * SEC),
        15 * SEC
    );
    assert!(configured_target("other", r#"{"fox-news":15000}"#).is_none());
    assert!(configured_target("fox-news", r#"{"fox-news":2000}"#).is_none());
    assert!(configured_target("fox-news", "bad json").is_none());
}

/// Fox's incident media is 9.176 s per segment, with six-second downloads
/// and a late burst. The output tick never reads a network or ingest lock:
/// this replay advances it independently and checks that late media cannot
/// stop its cadence or leave the tile permanently without a picture.
#[test]
fn fox_segment_replay_preserves_output_cadence_and_bounds_audio_anchor_moves() {
    const SEGMENT: i64 = 9_176 * MS;
    const FETCH: i64 = 6 * SEC;
    const TARGET_DURATION: i64 = 10 * SEC;
    let mut hist = DelayHistogram::new(1.0);
    let mut play = Playout::new(P).with_burst_frames(230);
    let mut available = Vec::new();
    let mut now = 0;
    let mut first_raw = None;
    let mut last_offset = None;
    let mut published = 0;
    let mut video_underrun_ticks = 0;
    let mut anchor_moves = 0;
    let mut underruns = 0;
    let mut skipped = 0;
    let mut last_stamp = None;
    let mut frames = 0;
    for segment in 0..30 {
        // Segment 12 models a late origin burst. Downloads otherwise take
        // six seconds; this does not pretend the media is one second long.
        let arrival =
            i64::from(segment) * SEGMENT + FETCH + if segment == 12 { 11 * SEC } else { 0 };
        let end = (i64::from(segment) + 1) * SEGMENT;
        while frames * P < end {
            let pts = frames * P;
            now = now.max(arrival);
            let target = target_delay(&BufferConfig::default(), &hist, TARGET_DURATION);
            let backlog = end.saturating_sub(pts);
            if play.skip_backlog(pts, arrival, backlog, target) {
                skipped += 1;
                frames += 1;
                continue;
            }
            let p = play.place(pts, arrival, now, target, &mut hist);
            if p.adjust == Adjust::Underrun {
                underruns += 1;
            }
            if p.publish {
                published += 1;
                assert!(last_stamp.is_none_or(|stamp| p.at > stamp));
                let offset = raw_to_output_offset(pts, p.at);
                if mapping_moved(last_offset, Some(offset)) {
                    anchor_moves += 1;
                }
                first_raw.get_or_insert(pts);
                last_offset = Some(offset);
                last_stamp = Some(p.at);
                available.push((p.release, p.at));
                now = now.max(p.release);
            }
            frames += 1;
        }
    }
    let mut last_tile = None;
    let mut fresh_frames = 0;
    let ticks = usize::try_from((now + 10 * SEC) / P).expect("bounded replay");
    let mut next = 0;
    for tick in 0..ticks {
        let stamp = i64::try_from(tick).expect("tick index") * P;
        while next < available.len() && available[next].0 <= stamp && available[next].1 <= stamp {
            next += 1;
        }
        if next > 0 {
            let tile = available[next - 1].1;
            if last_tile != Some(tile) {
                fresh_frames += 1;
            }
            last_tile = Some(tile);
        } else if stamp >= 25 * SEC {
            video_underrun_ticks += 1;
        }
        // This loop is the output clock: exactly one tick per iteration,
        // whether the input supplied a new frame or the last good frame.
        assert!(stamp < 25 * SEC || last_tile.is_some());
    }
    assert_eq!(ticks, usize::try_from((now + 10 * SEC) / P).unwrap());
    assert_eq!(video_underrun_ticks, 0, "the tile starts before 25 seconds");
    assert!(
        fresh_frames > 3_000,
        "fresh pictures keep moving: {fresh_frames}"
    );
    assert!(
        published > 3_000,
        "buffer publishes most source frames: {published}"
    );
    assert!(first_raw.is_some());
    assert!(anchor_moves < 350, "bounded A/V remaps: {anchor_moves}");
    assert!(
        underruns < 5,
        "late burst should not cause repeated reanchors: {underruns}"
    );
    assert!(skipped < 500, "startup discards are bounded: {skipped}");
}

#[test]
fn a_single_late_burst_immediately_raises_the_auto_target() {
    let mut histogram = DelayHistogram::new(1.0);
    for _ in 0..80 {
        histogram.add(50 * MS);
    }
    let before = target_delay(&BufferConfig::default(), &histogram, 10 * SEC);
    histogram.add(12 * SEC);
    let after = target_delay(&BufferConfig::default(), &histogram, 10 * SEC);
    assert!(
        after >= 12 * SEC,
        "a single late 12-second burst must grow target immediately: {before} -> {after}"
    );
}

#[test]
fn late_burst_is_detected_before_next_burst_and_sampled_once() {
    let cfg = BufferConfig::default();
    let mut hist = DelayHistogram::new(1.0);
    let mut play = Playout::new(P).with_burst_frames(3);
    for _ in 0..80 {
        hist.add(50 * MS);
    }
    play.place(0, 0, 0, 10 * SEC, &mut hist);
    let before = hist.samples;
    let late = play.place(P, 12 * SEC, 12 * SEC, 10 * SEC, &mut hist);
    assert!(late.delay >= 11 * SEC);
    assert!(target_delay(&cfg, &hist, 10 * SEC) >= 12 * SEC);
    assert_eq!(hist.samples, before + 1, "the earlier burst closes once");
    play.place(2 * P, 12 * SEC, 12 * SEC, 10 * SEC, &mut hist);
    assert_eq!(hist.samples, before + 1, "the late burst remains open");
    play.place(3 * P, 12 * SEC, 12 * SEC, 10 * SEC, &mut hist);
    assert_eq!(hist.samples, before + 1);
    play.place(4 * P, 12 * SEC, 12 * SEC, 10 * SEC, &mut hist);
    assert_eq!(hist.samples, before + 2, "the late burst closes once");
}

#[test]
fn underrun_is_immediate_evidence_even_when_relative_delay_is_small() {
    let mut hist = DelayHistogram::new(1.0);
    for _ in 0..80 {
        hist.add(50 * MS);
    }
    let mut play = Playout::new(P);
    play.place(0, 0, 0, 10 * SEC, &mut hist);
    let missed = play.place(P, P, 12 * SEC, 10 * SEC, &mut hist);
    assert_eq!(missed.adjust, Adjust::Underrun);
    assert!(target_delay(&BufferConfig::default(), &hist, 10 * SEC) >= 12 * SEC);
}

#[test]
fn immediate_late_guard_respects_cap_fixed_mode_and_override() {
    let mut hist = DelayHistogram::new(1.0);
    hist.add(40 * SEC);
    let cfg = BufferConfig {
        max_ms: 15_000,
        ..BufferConfig::default()
    };
    assert_eq!(target_delay(&cfg, &hist, 10 * SEC), 15 * SEC);
    let fixed = BufferConfig {
        mode: BufferMode::Fixed,
        target_ms: 6_000,
        ..cfg
    };
    assert_eq!(target_delay(&fixed, &hist, 10 * SEC), 6 * SEC);
    let override_floor = BufferConfig {
        min_ms: Some(18_000),
        ..cfg
    };
    assert_eq!(target_delay(&override_floor, &hist, 10 * SEC), 18 * SEC);
}

#[test]
fn late_guard_retires_after_steady_bursts_and_playout_shrinks_slowly() {
    let mut hist = DelayHistogram::new(1.0);
    hist.add(12 * SEC);
    let cfg = BufferConfig::default();
    let initial = target_delay(&cfg, &hist, 10 * SEC);
    let mut play = Playout::new(P);
    play.place(0, 0, 0, initial, &mut hist);
    for _ in 0..80 {
        hist.add(50 * MS);
    }
    assert_eq!(target_delay(&cfg, &hist, 10 * SEC), 10 * SEC);
    let next = play.place(P, P, P, target_delay(&cfg, &hist, 10 * SEC), &mut hist);
    assert!(next.playout_delay >= initial - TARGET_FALL_PER_FRAME);
}

#[test]
fn histogram_forgets_old_behaviour() {
    let mut hist = DelayHistogram::new(10.0);
    for _ in 0..200 {
        hist.add(9 * SEC);
    }
    assert!(hist.quantile(0.95).expect("q") >= 9 * SEC);
    for _ in 0..2_000 {
        hist.add(SEC);
    }
    assert!(hist.quantile(0.95).expect("q") <= 2 * SEC);
}

#[test]
fn extreme_mapping_moves_are_detected_without_signed_overflow() {
    assert!(mapping_moved(Some(i64::MIN), Some(i64::MAX)));
    assert!(mapping_moved(Some(i64::MAX), Some(i64::MIN)));
}
#[test]
fn fastest_reference_cannot_grow_unbounded_within_a_window() {
    let mut window = WindowMin::default();
    for t in 0..100_000 {
        window.push(t, t);
    }
    assert!(window.q.len() <= 16_384);
}
