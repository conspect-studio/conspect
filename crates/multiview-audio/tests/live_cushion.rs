//! The live-audio cushion under network stalls: a phone sends 20 ms audio
//! frames in real time; the network stalls for `stall` ms, then delivers the
//! backlog in one burst (as QUIC does after a stall). The program bus reads
//! the store one tick per 40 ms. Each sample carries its sender frame number,
//! so the bus output shows what was heard, what was dropped and whether
//! anything played twice.
//!
//! Prints the stall × lead table (`--nocapture`): heard dropout, repeats and
//! the A/V offset after the stall. Pictures are shown `lead` after arrival
//! (`PictureDelay`), so the sound is in sync with them when it plays at the
//! session's anchor (sender time + lead). The offset is the heard frame's
//! sender time minus where the anchor says it should be.
#![allow(
    clippy::unwrap_used,
    clippy::print_stderr,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::as_conversions,
    clippy::indexing_slicing
)]

use multiview_audio::format::{AudioBlock, AudioFormat, ChannelLayout};
use multiview_audio::live_place::LiveAudioPlacer;
use multiview_audio::store::AudioStore;

const RATE: i64 = 48_000;
/// Bus tick (25 fps).
const TICK: i64 = 1_920;
/// Opus frame: 20 ms.
const FRAME: i64 = 960;
/// Frame `n` is the sample value `BASE + n * STEP` (exact in f32). Any
/// fade (gain < 1) brings a sample below `BASE`, so faded samples can never
/// pass for another frame's: only unfaded samples are decoded.
const BASE: f32 = 0.75;
const STEP: f32 = 1.0 / 1_048_576.0;

/// What the bus heard.
#[derive(Debug, Default, Clone)]
struct Heard {
    /// Frames of silence after audio started, in ms (the heard dropout).
    dropout_ms: i64,
    /// Sender frames heard more than once.
    repeats: usize,
    /// Times a heard frame was older than the one before it.
    order_breaks: usize,
    /// Largest |offset from the session anchor| of a frame heard after
    /// the stall (ms; 0 means in sync with its pictures).
    av_offset_ms: f64,
    /// Sender frames never heard.
    lost_ms: i64,
}

/// One run: 6 s of sender audio; the network stalls `stall_ms` at 2 s.
fn run(lead_ms: i64, stall_ms: i64) -> Heard {
    let format = AudioFormat::new(48_000, ChannelLayout::Mono);
    let store = AudioStore::new(format, 96_000);
    // The bus has been reading silence for a while.
    for _ in 0..25 {
        let _ = store.read(TICK as usize);
    }
    let mut placer = LiveAudioPlacer::with_lead(format, lead_ms * 48);
    let total_frames = 6 * RATE / FRAME; // 300 sender frames
    let stall_at = 2 * RATE; // sender sample time the stall starts
    let stall = stall_ms * 48;
    // Arrival (in bus samples since start) of each sender frame.
    let arrival = |n: i64| -> i64 {
        let sent = n * FRAME + FRAME; // available once captured
        if sent > stall_at && sent <= stall_at + stall {
            stall_at + stall // the burst at the stall's end
        } else {
            sent
        }
    };
    let mut heard = Vec::<(i64, f32)>::new(); // (bus sample, value)
    let mut now = 0i64; // bus samples since start
    let mut next_frame = 0i64;
    let end = 6 * RATE + 2 * RATE;
    let mut anchor: Option<i64> = None; // bus position of sender sample 0
    while now < end {
        // Deliver everything that arrived by now (a burst arrives at once).
        while next_frame < total_frames && arrival(next_frame) <= now {
            let base = BASE + next_frame as f32 * STEP;
            let samples = vec![base; FRAME as usize];
            let block = AudioBlock::from_interleaved(format, samples).unwrap();
            let pts_us = next_frame * 20_000;
            let placement = placer.place(&store, pts_us, &block, false).unwrap();
            if anchor.is_none() {
                anchor = Some(placement.at - store.read_cursor() + now - next_frame * FRAME);
            }
            next_frame += 1;
        }
        let read = store.read(TICK as usize);
        for (i, s) in read.interleaved().iter().enumerate() {
            heard.push((now + i as i64, *s));
        }
        now += TICK;
    }
    let anchor = anchor.unwrap();
    // Decode what was heard. A sample of frame n is exactly BASE + n*STEP;
    // faded (below BASE) and interpolated samples are skipped.
    let mut out = Heard::default();
    let first = heard.iter().position(|(_, v)| *v != 0.0).unwrap();
    let last = heard.iter().rposition(|(_, v)| *v != 0.0).unwrap();
    out.dropout_ms = heard[first..=last]
        .iter()
        .filter(|(_, v)| *v == 0.0)
        .count() as i64
        * 1000
        / RATE;
    let mut samples = std::collections::BTreeMap::<i64, i64>::new();
    let mut first_heard = std::collections::BTreeMap::<i64, i64>::new();
    let mut prev = -1i64;
    for (t, v) in &heard {
        if *v < BASE {
            continue;
        }
        let n = ((v - BASE) / STEP).round() as i64;
        if (v - (BASE + n as f32 * STEP)).abs() > STEP / 4.0 {
            continue;
        }
        if n < prev {
            out.order_breaks += 1;
        }
        prev = n;
        *samples.entry(n).or_default() += 1;
        first_heard.entry(n).or_insert(*t);
    }
    // The clock correction stretches a 960-frame block by a frame or two;
    // a repeat is a frame heard twice.
    out.repeats = samples.values().filter(|c| **c > FRAME + FRAME / 2).count();
    out.lost_ms = (total_frames - samples.len() as i64) * 20;
    for (n, t) in &first_heard {
        if n * FRAME > stall_at {
            // Where it played vs where the anchor says (a trimmed or
            // faded-in frame starts later by its cut; at most one frame).
            let off = (t - anchor - n * FRAME) as f64 * 1000.0 / RATE as f64;
            out.av_offset_ms = out.av_offset_ms.max(off.abs());
        }
    }
    out
}

#[test]
fn a_stall_costs_one_clean_dropout_no_repeats_and_keeps_sync() {
    let leads = [100i64, 250, 500];
    let stalls = [100i64, 250, 500, 1000];
    eprintln!("stall_ms lead_ms | dropout_ms lost_ms repeats order_breaks av_offset_ms");
    let mut failures = Vec::new();
    for stall in stalls {
        for lead in leads {
            let h = run(lead, stall);
            eprintln!(
                "{stall:>8} {lead:>7} | {:>10} {:>7} {:>7} {:>12} {:>12.1}",
                h.dropout_ms, h.lost_ms, h.repeats, h.order_breaks, h.av_offset_ms
            );
            if h.repeats != 0 || h.order_breaks != 0 {
                failures.push(format!("{stall}/{lead}: repeated or reordered audio {h:?}"));
            }
            // A/V within one video frame (40 ms) + 20 ms.
            if h.av_offset_ms > 60.0 {
                failures.push(format!("{stall}/{lead}: A/V offset {h:?}"));
            }
            // The dropout is never longer than the stall itself (plus a
            // tick of bus granularity) and absent when the lead covers it.
            if h.dropout_ms > stall + 40 {
                failures.push(format!(
                    "{stall}/{lead}: dropout longer than the stall {h:?}"
                ));
            }
            if stall + 40 < lead && h.dropout_ms > 0 {
                failures.push(format!("{stall}/{lead}: the lead should cover it {h:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// Change a running session's lead from `from_ms` to `to_ms` at 2 s, with
/// steady real-time arrival. Returns (silence heard after audio began, ms;
/// sender audio never heard, ms; repeated frames; order breaks; frames
/// sent after the change whose offset from the NEW anchor exceeds one
/// frame).
fn change(from_ms: i64, to_ms: i64) -> (i64, i64, usize, usize, usize) {
    let format = AudioFormat::new(48_000, ChannelLayout::Mono);
    let store = AudioStore::new(format, 96_000);
    for _ in 0..25 {
        let _ = store.read(TICK as usize);
    }
    let mut placer = LiveAudioPlacer::with_lead(format, from_ms * 48);
    let total = 6 * RATE / FRAME;
    let mut heard = Vec::<(i64, f32)>::new();
    let (mut now, mut next) = (0i64, 0i64);
    let mut anchor = None;
    let mut changed = false;
    while now < 8 * RATE {
        if !changed && now >= 2 * RATE {
            let delta = placer.set_lead(to_ms * 48);
            anchor = anchor.map(|a: i64| a + delta);
            changed = true;
        }
        while next < total && (next + 1) * FRAME <= now {
            let samples = vec![BASE + next as f32 * STEP; FRAME as usize];
            let block = AudioBlock::from_interleaved(format, samples).unwrap();
            let placement = placer.place(&store, next * 20_000, &block, false).unwrap();
            if anchor.is_none() {
                anchor = Some(placement.at - store.read_cursor() + now - next * FRAME);
            }
            next += 1;
        }
        let read = store.read(TICK as usize);
        for (i, s) in read.interleaved().iter().enumerate() {
            heard.push((now + i as i64, *s));
        }
        now += TICK;
    }
    let anchor = anchor.unwrap();
    let first = heard.iter().position(|(_, v)| *v != 0.0).unwrap();
    let last = heard.iter().rposition(|(_, v)| *v != 0.0).unwrap();
    let silence = heard[first..=last]
        .iter()
        .filter(|(_, v)| *v == 0.0)
        .count() as i64
        * 1000
        / RATE;
    let mut counts = std::collections::BTreeMap::<i64, i64>::new();
    let mut breaks = 0;
    let mut off = 0;
    let mut prev = -1;
    for (t, v) in &heard {
        if *v < BASE {
            continue;
        }
        let n = ((v - BASE) / STEP).round() as i64;
        if n < prev {
            breaks += 1;
        }
        prev = n;
        let c = counts.entry(n).or_default();
        // Audio sent after the change plays on the new anchor (audio
        // already placed plays out where it was, as queued pictures do).
        if *c == 0 && n * FRAME >= 2 * RATE && (t - anchor - n * FRAME).abs() > FRAME {
            off += 1;
        }
        *c += 1;
    }
    let repeats = counts.values().filter(|c| **c > FRAME + FRAME / 2).count();
    let unheard = (total - counts.len() as i64) * 20;
    (silence, unheard, repeats, breaks, off)
}

#[test]
fn a_live_lead_change_never_repeats_and_moves_sound_with_pictures() {
    for (from, to) in [(100i64, 250i64), (250, 100), (100, 1000), (500, 40)] {
        let (silence, unheard, repeats, breaks, off) = change(from, to);
        eprintln!(
            "lead {from} -> {to} ms: heard silence {silence} ms, skipped {unheard} ms, repeats {repeats}, order breaks {breaks}, off-anchor {off}"
        );
        assert_eq!((repeats, breaks, off), (0, 0, 0), "{from} -> {to}");
        if to > from {
            // Raising: one marked hole of the difference (+ fades), nothing lost.
            assert!(
                silence >= to - from - 5 && silence <= to - from + 10,
                "{from} -> {to}: {silence}"
            );
            assert_eq!(unheard, 0, "{from} -> {to}");
        } else {
            // Lowering: the difference of unheard audio is skipped, no hole
            // longer than the splice fades.
            assert!(silence <= 10, "{from} -> {to}: {silence}");
            assert!(
                (unheard - (from - to)).abs() <= 20,
                "{from} -> {to}: skipped {unheard}"
            );
        }
    }
}

/// AAC block (`MoQ` ingest): 1024 frames, 21.3 ms.
const BLOCK: i64 = 1_024;
/// The store's fade length (frames): a seam's provisional tail and fade-in.
const FADE: i64 = multiview_audio::live_place::FADE_FRAMES as i64;

/// One phase of the sweep, measured.
#[derive(Debug)]
struct Phase {
    /// Zero samples heard between the first and last audio (frames).
    silent: i64,
    /// Exact expectation from the phases: the bus cursor when the backlog
    /// was placed minus the end of the audio written before the stall,
    /// less the fade tail that is heard (frames, ≥ 0).
    expected: i64,
    /// Arrival of the first block after the stall minus the last before
    /// it (frames): the stall as the publisher sent it.
    gap: i64,
    /// The smoothed cushion the placer reported when the stall began.
    cushion: i64,
    repeats: usize,
    order_breaks: usize,
}

/// A 1024-frame sender (AAC), bus reads of one 25 fps tick; the stall
/// starts `phase` frames after 5 s (the cushion's 4 s smoothing has
/// settled) and lasts `stall` frames; synthetic time only.
fn sweep_run(lead: i64, stall: i64, phase: i64) -> Phase {
    let format = AudioFormat::new(48_000, ChannelLayout::Mono);
    let store = AudioStore::new(format, 4 * 48_000);
    for _ in 0..25 {
        let _ = store.read(TICK as usize);
    }
    let mut placer = LiveAudioPlacer::with_lead(format, lead);
    let stall_from = 5 * RATE + phase;
    let end = stall_from + stall + RATE + RATE / 4;
    let arrival = |n: i64| -> i64 {
        let captured = (n + 1) * BLOCK;
        if captured > stall_from && captured <= stall_from + stall {
            stall_from + stall
        } else {
            captured
        }
    };
    let total = end / BLOCK;
    let (mut now, mut next) = (0i64, 0i64);
    let mut heard = Vec::<f32>::new();
    let mut seam: Option<(i64, i64, i64, i64)> = None; // (cursor, written, gap, cushion)
    let mut last_arrival = 0i64;
    while now < end {
        while next < total && arrival(next) <= now {
            let a = arrival(next);
            if stall > 0 && seam.is_none() && a - last_arrival > BLOCK {
                seam = Some((
                    store.read_cursor(),
                    placer.clock().written().unwrap(),
                    a - last_arrival,
                    placer.clock().cushion().unwrap(),
                ));
            }
            last_arrival = a;
            let block = AudioBlock::from_interleaved(
                format,
                vec![BASE + next as f32 * STEP; BLOCK as usize],
            )
            .unwrap();
            placer
                .place(&store, next * BLOCK * 1_000_000 / RATE, &block, false)
                .unwrap();
            next += 1;
        }
        heard.extend_from_slice(store.read(TICK as usize).interleaved());
        now += TICK;
    }
    let first = heard.iter().position(|v| *v != 0.0).unwrap();
    let last = heard.iter().rposition(|v| *v != 0.0).unwrap();
    let silent = heard[first..=last].iter().filter(|v| **v == 0.0).count() as i64;
    let (mut counts, mut prev, mut order_breaks) = (std::collections::BTreeMap::new(), -1i64, 0);
    for v in &heard {
        if *v < BASE {
            continue;
        }
        let n = ((v - BASE) / STEP).round() as i64;
        if n < prev {
            order_breaks += 1;
        }
        prev = n;
        *counts.entry(n).or_insert(0i64) += 1;
    }
    let repeats = counts.values().filter(|c| **c > BLOCK + BLOCK / 2).count();
    let (expected, gap, cushion) = seam.map_or((0, 0, 0), |(cursor, written, gap, cushion)| {
        ((cursor - written - FADE).max(0), gap, cushion)
    });
    Phase {
        silent,
        expected,
        gap,
        cushion,
        repeats,
        order_breaks,
    }
}

/// The precision the real-time stall test cannot hold: across every phase
/// of the 40 ms bus read and the 21.3 ms block, at stalls of 0, 250, 500 and
/// 1000 ms and leads of 40, 250 and 1000 ms, the silence heard is exactly
/// what the phases predict (bus cursor at the backlog − end of the audio
/// before the stall − the fade tail), within one fade (2.5 ms). One extra
/// lost bus read (40 ms) fails it. Nothing repeats or plays out of order.
///
/// It also reports the largest error of the operator's prediction, stall
/// as sent − the smoothed cushion: the real-time test's tolerance.
#[test]
fn a_stall_costs_exactly_what_its_phases_predict() {
    let mut worst_exact = 0i64;
    let mut worst_predicted = 0i64;
    let mut failures = Vec::new();
    for lead_ms in [40i64, 250, 1_000] {
        for stall_ms in [0i64, 250, 500, 1_000] {
            let mut row_worst = 0i64;
            // 128 frames is gcd(1024, 1920): every reachable pair of block
            // and read phases, over their common period (15 360 frames).
            for phase in (0..15_360).step_by(128) {
                let p = sweep_run(lead_ms * 48, stall_ms * 48, phase);
                if p.repeats != 0 || p.order_breaks != 0 {
                    failures.push(format!("{lead_ms}/{stall_ms}/{phase}: repeats {p:?}"));
                }
                let exact = (p.silent - p.expected).abs();
                worst_exact = worst_exact.max(exact);
                if exact > FADE {
                    failures.push(format!("{lead_ms}/{stall_ms}/{phase}: {p:?}"));
                }
                if stall_ms > 0 {
                    let predicted = (p.gap - p.cushion).max(0);
                    let err = (p.silent - predicted).abs();
                    row_worst = row_worst.max(err);
                    worst_predicted = worst_predicted.max(err);
                }
            }
            eprintln!(
                "lead {lead_ms:>4} ms stall {stall_ms:>4} ms: worst |heard - (gap - cushion)| {:.1} ms",
                row_worst as f64 / 48.0
            );
        }
    }
    eprintln!(
        "worst |heard - exact| {:.2} ms; worst |heard - (gap - smoothed cushion)| {:.1} ms",
        worst_exact as f64 / 48.0,
        worst_predicted as f64 / 48.0
    );
    assert!(
        failures.is_empty(),
        "{} failures: {:#?}",
        failures.len(),
        &failures[..failures.len().min(8)]
    );
}
