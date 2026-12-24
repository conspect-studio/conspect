#![allow(clippy::unwrap_used, clippy::float_cmp)] // reason: samples are copied, never computed, so they must be bit-equal

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use proptest::prelude::*;

use super::*;
use crate::format::{AudioBlock, AudioFormat, ChannelLayout};
use crate::store::AudioStore;

/// The rules the pages must reproduce, with one plain buffer per window.
#[derive(Default)]
struct Model {
    base: i64,
    samples: Vec<f32>,
    written: Vec<bool>,
}

impl Model {
    fn head(&self) -> i64 {
        self.base + i64::try_from(self.written.len()).unwrap()
    }

    fn replace(&mut self, base: i64, samples: &[f32], channels: usize) {
        self.base = base;
        self.samples = samples.to_vec();
        self.written = vec![true; samples.len() / channels];
    }

    fn place(&mut self, at: i64, samples: &[f32], channels: usize, capacity: usize) {
        let end = at + frames_in(samples, channels);
        let head = self.head().max(end);
        let base = self
            .base
            .min(at)
            .max(head - i64::try_from(capacity).unwrap());
        let frames = usize::try_from(head - base).unwrap();
        let mut next = vec![0.0; frames * channels];
        let mut written = vec![false; frames];
        let old = (self.base, std::mem::take(&mut self.samples));
        let known_before = std::mem::take(&mut self.written);
        for (start, source, known) in [
            (old.0, old.1.as_slice(), known_before.as_slice()),
            (at, samples, &vec![true; samples.len() / channels]),
        ] {
            for (index, frame) in source.chunks(channels).enumerate() {
                let Ok(to) = usize::try_from(start + i64::try_from(index).unwrap() - base) else {
                    continue;
                };
                if known[index] {
                    next[to * channels..(to + 1) * channels].copy_from_slice(frame);
                    written[to] = true;
                }
            }
        }
        (self.base, self.samples, self.written) = (base, next, written);
    }

    fn covered(&self) -> Vec<(i64, i64)> {
        let mut spans: Vec<(i64, i64)> = Vec::new();
        for (index, _) in self.written.iter().enumerate().filter(|(_, w)| **w) {
            let at = self.base + i64::try_from(index).unwrap();
            match spans.last_mut() {
                Some(last) if last.1 == at => last.1 = at + 1,
                _ => spans.push((at, at + 1)),
            }
        }
        spans
    }

    fn copy(&self, start: i64, frames: usize, channels: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|index| {
                let at = start + i64::try_from(index).unwrap() - self.base;
                let from = usize::try_from(at).ok().map(|at| at * channels);
                (0..channels).map(move |c| {
                    from.and_then(|from| self.samples.get(from + c))
                        .copied()
                        .unwrap_or(0.0)
                })
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
enum Op {
    /// Write this many frames at the live edge.
    Append(usize),
    /// Write frames at this distance from the live edge.
    Place(i64, usize),
    /// Replace the window with frames at this distance from the live edge.
    Replace(i64, usize),
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    let frames = prop_oneof![0..40_usize, 1_000..5_000_usize, Just(2_048_usize)];
    let near = prop_oneof![
        -9_000..9_000_i64,
        -40_i64..40,
        Just(-2_048_i64),
        Just(30_000)
    ];
    proptest::collection::vec(
        prop_oneof![
            4 => frames.clone().prop_map(Op::Append),
            5 => (near.clone(), frames.clone()).prop_map(|(d, n)| Op::Place(d, n)),
            1 => (near, frames).prop_map(|(d, n)| Op::Replace(d, n)),
        ],
        1..24,
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    /// Late, overlapping, far-ahead, appended and replaced audio reads back as it
    /// would from one plain buffer, with the same edges and coverage.
    #[test]
    fn pages_read_back_like_one_buffer(
        ops in ops(),
        channels in 1..=3_usize,
        capacity in prop_oneof![1..50_usize, 1_500..12_000_usize],
        origin in prop_oneof![Just(0_i64), 0..100_000_i64],
    ) {
        let mut model = Model::default();
        let mut window = Window::empty();
        let mut next = 0.0_f32;
        let mut take = |frames: usize| -> Vec<f32> {
            (0..frames * channels).map(|_| { next += 1.0; next }).collect()
        };
        let first = take(3);
        model.place(origin, &first, channels, capacity);
        window = window.placed(origin, &first, channels, capacity);
        for op in ops {
            let head = model.head();
            match op {
                Op::Append(frames) => {
                    let samples = take(frames);
                    model.place(head, &samples, channels, capacity);
                    window = window.placed(window.head(), &samples, channels, capacity);
                }
                Op::Place(distance, frames) => {
                    let (at, samples) = ((head + distance).max(0), take(frames.max(1)));
                    model.place(at, &samples, channels, capacity);
                    window = window.placed(at, &samples, channels, capacity);
                }
                Op::Replace(distance, frames) => {
                    let (at, samples) = ((head + distance).max(0), take(frames.max(1)));
                    model.replace(at, &samples, channels);
                    window.replace(at, &samples, channels);
                }
            }
            prop_assert_eq!((window.base(), window.head()), (model.base, model.head()));
            prop_assert_eq!(window.covered(), model.covered());
            let start = model.base - 7;
            let frames = model.written.len() + 14;
            let mut out = vec![0.0; frames * channels];
            window.copy_to(start, &mut out, channels);
            prop_assert!(out == model.copy(start, frames, channels), "samples differ");
            if !window.is_flat() {
                prop_assert!(window.backing_frames(channels) <= capacity + 2 * 2_048);
            }
        }
    }
}

fn pages(window: &Window) -> Vec<&Page> {
    match &window.pcm {
        Pcm::Flat(_) => Vec::new(),
        Pcm::Pages { pages, .. } => pages.iter().flatten().collect(),
    }
}

/// Frames of page storage in `next` that `before` does not share.
fn new_frames(before: &Window, next: &Window) -> usize {
    let old: HashSet<*const Vec<f32>> = pages(before).into_iter().map(Arc::as_ptr).collect();
    pages(next)
        .into_iter()
        .filter(|page| !old.contains(&Arc::as_ptr(page)))
        .count()
        * 2_048
}

/// #780: what a publish writes follows its own length, not what is retained.
#[test]
fn a_publish_writes_the_same_amount_whatever_the_window_holds() {
    for channels in [2, 6] {
        for (frames, limit) in [(48, 2), (1_024, 2), (2_400, 3)] {
            let block = vec![0.5; frames * channels];
            let mut worst = Vec::new();
            for seconds in [1, 5, 10, 30] {
                let capacity = seconds * 48_000;
                let full = vec![0.25; capacity * channels];
                let mut window = Window::empty().placed(0, &full, channels, capacity);
                let mut most = 0;
                for _ in 0..200 {
                    let next = window.placed(window.head(), &block, channels, capacity);
                    most = most.max(new_frames(&window, &next));
                    window = next;
                }
                // A late block well inside the window costs the same.
                let next = window.placed(window.head() - 30_001, &block, channels, capacity);
                most = most.max(new_frames(&window, &next));
                worst.push(most);
            }
            assert!(
                worst.iter().all(|most| *most <= limit * 2_048),
                "{channels} channels, {frames} frames: {worst:?}"
            );
            println!("{channels} ch, {frames} frames at 1/5/10/30 s: {worst:?} frames written");
        }
    }
}

/// Readers that stop mid-read keep what they saw, and only that: the writer runs
/// on, and all other pages are freed.
#[test]
fn stalled_readers_keep_their_window_and_nothing_else() {
    const CAPACITY: usize = 48_000;
    const STEP: usize = 480;
    let mut window = Window::empty();
    let mut held: Vec<(Window, i64)> = Vec::new();
    let mut seen: Vec<Weak<Vec<f32>>> = Vec::new();
    let mut known: HashSet<*const Vec<f32>> = HashSet::new();
    for step in 0..2_000_u16 {
        let block = vec![f32::from(step); STEP * 2];
        let at = i64::from(step) * 480;
        let next = window.placed(at, &block, 2, CAPACITY);
        for page in pages(&next) {
            if known.insert(Arc::as_ptr(page)) {
                seen.push(Arc::downgrade(page));
            }
        }
        let old = std::mem::replace(&mut window, next);
        if step % 500 == 499 {
            held.push((old, at));
        } else {
            drop(old);
        }
        seen.retain(|page| page.strong_count() > 0);
        known = seen.iter().map(Weak::as_ptr).collect();
        let per_window = CAPACITY / 2_048 + 2;
        assert!(
            seen.len() <= per_window * (held.len() + 1),
            "step {step}: {} pages live with {} held windows",
            seen.len(),
            held.len()
        );
    }
    for (window, end) in &held {
        assert_eq!(window.head(), *end);
        let mut out = vec![-1.0; CAPACITY * 2];
        window.copy_to(end - 48_000, &mut out, 2);
        for (index, block) in out.chunks(STEP * 2).enumerate() {
            let step = end / 480 - 100 + i64::try_from(index).unwrap();
            let want = f32::from(u16::try_from(step).unwrap());
            assert!(block.iter().all(|sample| *sample == want), "step {step}");
        }
    }
    drop(held);
    seen.retain(|page| page.strong_count() > 0);
    assert!(seen.len() <= CAPACITY / 2_048 + 2);
}

/// Invariants #1 and #10: while one writer appends, places late audio and starts
/// over, every read returns at once with a full block, and each block holds only
/// values the writer put at those frames.
#[test]
fn reads_stay_whole_while_the_writer_never_stops() {
    let format = AudioFormat::new(48_000, ChannelLayout::Stereo);
    let store = AudioStore::timeline(format, 48_000);
    let stop = AtomicBool::new(false);
    let head = AtomicU64::new(0);
    // The value at a frame says which frame it is.
    let value = |frame: u64| f32::from(u16::try_from(frame % 60_000).unwrap()) + 1.0;
    let block = |at: u64, frames: u64| {
        let samples = (at..at + frames)
            .flat_map(|f| [value(f), -value(f)])
            .collect();
        AudioBlock::from_interleaved(format, samples).unwrap()
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut at = 0_u64;
            while !stop.load(Ordering::Acquire) {
                for frames in [48, 1_024, 2_400] {
                    store
                        .publish_at(i64::try_from(at).unwrap(), &block(at, frames))
                        .unwrap();
                    at += frames;
                }
                let late = at.saturating_sub(9_000);
                store
                    .publish_at(i64::try_from(late).unwrap(), &block(late, 700))
                    .unwrap();
                if at % 11 == 0 {
                    let start = i64::try_from(at).unwrap();
                    store.publish_window(start, &[]).unwrap();
                }
                head.store(at, Ordering::Release);
            }
        });
        let mut audible = 0_usize;
        for _ in 0..20_000 {
            let start = head.load(Ordering::Acquire).saturating_sub(5_000);
            let out = store.peek(i64::try_from(start).unwrap(), 1_600);
            assert_eq!(out.frame_count(), 1_600);
            for (frame, pair) in (start..).zip(out.interleaved().chunks(2)) {
                if pair != [0.0, 0.0] {
                    assert_eq!(pair, [value(frame), -value(frame)], "frame {frame}");
                    audible += 1;
                }
            }
        }
        stop.store(true, Ordering::Release);
        assert!(audible > 0, "the reader never saw audio");
    });
}
