//! One store on several strips of the program bus (#772). Every source has its
//! own strip, so routing another channel to it puts its store on two.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_precision_loss
)]

use std::sync::Arc;

use multiview_audio::program::ProgramBus;
use multiview_audio::store::AudioStore;
use multiview_audio::{AudioBlock, AudioFormat, ChannelLayout, RoutePoint};
use multiview_core::time::Rational;

const FORMAT: AudioFormat = AudioFormat::new(48_000, ChannelLayout::Mono);
/// Frames of one output tick at 25 fps.
const TICK: usize = 1_920;
/// The value step per frame, exact in `f32` for these lengths.
const STEP: f32 = 1.0 / 1_048_576.0;

/// A store holding `frames` frames whose values count up from `first`.
fn numbered(first: usize, frames: usize) -> Arc<AudioStore> {
    let store = Arc::new(AudioStore::new(FORMAT, 480_000));
    let samples = (first..first + frames).map(|n| n as f32 * STEP).collect();
    store
        .publish(&AudioBlock::from_interleaved(FORMAT, samples).unwrap())
        .unwrap();
    store
}

fn bus() -> ProgramBus {
    ProgramBus::new(FORMAT, Rational::new(25, 1))
}

/// The frame numbers a strip played in the last tick.
fn track(bus: &ProgramBus, id: &str) -> Vec<usize> {
    let tracks = bus.input_tracks();
    let (_, block) = tracks.iter().find(|(name, _)| *name == id).unwrap();
    numbers(block)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn numbers(block: &AudioBlock) -> Vec<usize> {
    block
        .interleaved()
        .iter()
        .map(|s| (s / STEP).round() as usize)
        .collect()
}

fn span(tick: usize) -> Vec<usize> {
    (tick * TICK..(tick + 1) * TICK).collect()
}

/// `a` at zero gain takes `b`'s audio while `b` keeps its own strip, as after a
/// route take in production.
fn breakaway(ramp: usize) -> (ProgramBus, RoutePoint, Arc<AudioStore>) {
    let (a, b) = (numbered(0, 48_000), numbered(0, 48_000));
    let mut bus = bus();
    let point = bus.add_source("a", a, 1.0);
    bus.add_source("b", Arc::clone(&b), 0.0);
    let _ = bus.tick_to(1);
    bus.repoint_crossfade(point, Arc::clone(&b), ramp).unwrap();
    (bus, point, b)
}

#[test]
fn a_store_on_two_strips_plays_every_frame_once_on_each() {
    let (mut bus, ..) = breakaway(0);
    for tick in 1..10 {
        let program = bus.tick_to(tick as u64 + 1);
        assert_eq!(numbers(&program), span(tick), "program, tick {tick}");
        assert_eq!(track(&bus, "a"), span(tick), "a, tick {tick}");
        assert_eq!(track(&bus, "b"), span(tick), "b, tick {tick}");
    }
}

#[test]
fn a_cross_faded_store_continues_where_its_other_strip_is() {
    let (mut bus, ..) = breakaway(480);
    for tick in 1..10 {
        let _ = bus.tick_to(tick as u64 + 1);
        assert_eq!(track(&bus, "b"), span(tick), "tick {tick}");
    }
}

/// The same at a cadence whose ticks have different lengths.
#[test]
fn shared_reads_hold_at_a_fractional_cadence() {
    let store = numbered(0, 96_000);
    let mut bus = ProgramBus::new(FORMAT, Rational::new(30_000, 1001));
    bus.add_source("a", Arc::clone(&store), 1.0);
    bus.add_source("b", store, 0.0);
    let mut next = 0;
    for tick in 1..50 {
        let program = numbers(&bus.tick_to(tick));
        assert_eq!(program, (next..next + program.len()).collect::<Vec<_>>());
        next += program.len();
    }
}

/// Taking the source a channel already plays changes nothing: no jump, and no
/// fade between two copies of the same audio, which would raise its level.
#[test]
fn taking_the_source_a_channel_already_plays_changes_nothing() {
    for ramp in [0, 480] {
        let store = numbered(0, 48_000);
        let mut bus = bus();
        let point = bus.add_source("a", Arc::clone(&store), 1.0);
        for tick in 0..5 {
            assert_eq!(numbers(&bus.tick_to(tick as u64 + 1)), span(tick));
            bus.repoint_crossfade(point, Arc::clone(&store), ramp)
                .unwrap();
        }
        assert_eq!(bus.live_strip_count(), 1);
    }
}

/// A to B and back before the first fade has ended.
#[test]
fn a_quick_take_and_return_skips_nothing() {
    let (a, b) = (numbered(0, 96_000), numbered(0, 96_000));
    let mut bus = bus();
    let point = bus.add_source("a", Arc::clone(&a), 1.0);
    let _ = bus.tick_to(1);
    let long = TICK * 3;
    bus.repoint_crossfade(point, b, long).unwrap();
    let _ = bus.tick_to(2);
    bus.repoint_crossfade(point, a, long).unwrap();
    for tick in 2..12 {
        let _ = bus.tick_to(tick as u64 + 1);
        for (id, block) in bus.input_tracks() {
            assert_eq!(numbers(block).len(), TICK, "{id}");
        }
        assert_eq!(track(&bus, "a"), span(tick), "tick {tick}");
    }
    assert_eq!(bus.live_strip_count(), 1, "the fades are retired");
}

/// A store of a constant level.
fn level(value: f32) -> Arc<AudioStore> {
    let store = Arc::new(AudioStore::new(FORMAT, 480_000));
    store
        .publish(&AudioBlock::from_interleaved(FORMAT, vec![value; 96_000]).unwrap())
        .unwrap();
    store
}

/// A quick return fades back from where the first fade had got to: the same
/// audio is never on two strips of one channel, which would add up.
#[test]
fn a_quick_return_neither_boosts_nor_jumps() {
    let tone = level(0.5);
    let mut bus = bus();
    let point = bus.add_source("a", Arc::clone(&tone), 1.0);
    let mut out = bus.tick_to(1).interleaved().to_vec();
    bus.repoint_crossfade(point, level(0.0), TICK * 3).unwrap();
    out.extend_from_slice(bus.tick_to(2).interleaved());
    bus.repoint_crossfade(point, tone, TICK * 3).unwrap();
    for tick in 3..10 {
        out.extend_from_slice(bus.tick_to(tick).interleaved());
    }
    let loudest = out.iter().copied().fold(0.0, f32::max);
    assert!(loudest <= 0.5 + 1e-6, "boosted to {loudest}");
    let step = out
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max);
    assert!(step < 0.001, "jumped by {step}");
    assert!(
        (out[out.len() - 1] - 0.5).abs() < 1e-6,
        "back at full level"
    );
}

/// A take during a gain fade keeps the gain the fade was going to.
#[test]
fn a_take_during_a_mute_leaves_the_channel_muted() {
    let mut bus = bus();
    let point = bus.add_source("a", level(0.5), 1.0);
    let _ = bus.tick_to(1);
    bus.set_program_gain_ramped(point, 0.0, TICK * 3).unwrap();
    let _ = bus.tick_to(2);
    bus.repoint_crossfade(point, level(0.25), 480).unwrap();
    for tick in 3..10 {
        let _ = bus.tick_to(tick);
    }
    let block = bus.tick_to(10);
    assert!(block.interleaved().iter().all(|s| *s == 0.0));
    assert_eq!(bus.program_gain(point), Some(0.0));
}
