// Mix-minus returns (#1070): the program minus a set of sources, summed in the
// same pass as the program. Each source carries its own tone; Goertzel energy
// per frequency proves what each return contains.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_precision_loss,
    clippy::as_conversions,
    clippy::cast_possible_truncation
)]

use std::sync::Arc;

use multiview_audio::format::{AudioBlock, AudioFormat, ChannelLayout};
use multiview_audio::program::{ProgramBus, MAX_RETURN_BUSES};
use multiview_audio::store::AudioStore;
use multiview_core::time::Rational;

const RATE: u32 = 48_000;
// Whole multiples of 25 Hz: orthogonal over any whole number of 40 ms ticks.
const A_HZ: f64 = 450.0;
const B_HZ: f64 = 700.0;
const C_HZ: f64 = 1_100.0;
const D_HZ: f64 = 1_500.0;
const AMP: f32 = 0.2;

fn fmt() -> AudioFormat {
    AudioFormat::new(RATE, ChannelLayout::Stereo)
}

/// A timeline store carrying `hz` at `AMP` for ten seconds of output time.
fn tone_store(hz: f64) -> Arc<AudioStore> {
    let frames = 10 * RATE as usize;
    let store = Arc::new(AudioStore::timeline(fmt(), frames));
    let mut samples = Vec::with_capacity(frames * 2);
    for n in 0..frames {
        let v = AMP * (2.0 * std::f64::consts::PI * hz * n as f64 / f64::from(RATE)).sin() as f32;
        samples.push(v);
        samples.push(v);
    }
    store
        .publish_at(0, &AudioBlock::from_interleaved(fmt(), samples).unwrap())
        .unwrap();
    store
}

/// Goertzel amplitude of `hz` in the left channel of `block` (1.0 = full-scale sine).
fn level(block: &AudioBlock, hz: f64) -> f64 {
    let left: Vec<f64> = block
        .interleaved()
        .chunks(2)
        .map(|c| f64::from(c[0]))
        .collect();
    goertzel(&left, hz)
}

fn goertzel(x: &[f64], hz: f64) -> f64 {
    let n = x.len() as f64;
    let w = 2.0 * std::f64::consts::PI * hz / f64::from(RATE);
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &v in x {
        let s0 = v + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    2.0 * power.sqrt() / n
}

/// One tick of program plus every return.
fn tick(bus: &mut ProgramBus) -> (AudioBlock, Vec<AudioBlock>) {
    let program = bus.tick();
    let returns = bus.take_returns(program.frame_count());
    (program, returns)
}

/// Several ticks concatenated (40 ms ticks at 25 fps; 0.4 s total).
fn ticks(bus: &mut ProgramBus, n: usize) -> (AudioBlock, Vec<AudioBlock>) {
    let mut program = Vec::new();
    let mut returns: Vec<Vec<f32>> = vec![Vec::new(); bus.return_count()];
    for _ in 0..n {
        let (p, r) = tick(bus);
        assert_eq!(r.len(), returns.len());
        for (acc, block) in returns.iter_mut().zip(&r) {
            assert_eq!(
                block.frame_count(),
                p.frame_count(),
                "a return matches its tick"
            );
            acc.extend_from_slice(block.interleaved());
        }
        program.extend_from_slice(p.interleaved());
    }
    (
        AudioBlock::from_interleaved(fmt(), program).unwrap(),
        returns
            .into_iter()
            .map(|r| AudioBlock::from_interleaved(fmt(), r).unwrap())
            .collect(),
    )
}

fn present(block: &AudioBlock, hz: f64, expected: f64) {
    let got = level(block, hz);
    assert!(
        (got - expected).abs() < 0.01,
        "{hz} Hz: expected {expected:.3}, measured {got:.4}"
    );
}

fn absent(block: &AudioBlock, hz: f64) {
    let got = level(block, hz);
    assert!(got < 1e-3, "{hz} Hz must be absent, measured {got:.5}");
}

fn three_sources() -> (ProgramBus, [multiview_audio::mixer::RoutePoint; 3]) {
    let mut bus = ProgramBus::new(fmt(), Rational::new(25, 1));
    let a = bus.add_source("phone_a", tone_store(A_HZ), 1.0);
    let b = bus.add_source("phone_b", tone_store(B_HZ), 1.0);
    let c = bus.add_source("studio", tone_store(C_HZ), 1.0);
    (bus, [a, b, c])
}

#[test]
fn two_contributors_each_get_the_program_minus_themselves() {
    let (mut bus, _) = three_sources();
    let ra = bus.add_return(&["phone_a".to_owned()]).unwrap();
    let rb = bus.add_return(&["phone_b".to_owned()]).unwrap();
    assert_eq!(bus.return_exclusion(ra), Some(&["phone_a".to_owned()][..]));
    assert_eq!(bus.return_exclusion(rb + 1), None);
    let (program, returns) = ticks(&mut bus, 10);
    for hz in [A_HZ, B_HZ, C_HZ] {
        present(&program, hz, f64::from(AMP));
    }
    absent(&returns[ra], A_HZ);
    present(&returns[ra], B_HZ, f64::from(AMP));
    present(&returns[ra], C_HZ, f64::from(AMP));
    absent(&returns[rb], B_HZ);
    present(&returns[rb], A_HZ, f64::from(AMP));
    present(&returns[rb], C_HZ, f64::from(AMP));
}

#[test]
fn excluding_a_source_not_on_the_bus_is_the_program_bit_for_bit() {
    let (mut bus, _) = three_sources();
    let r = bus.add_return(&["not_routed".to_owned()]).unwrap();
    for _ in 0..5 {
        let (program, returns) = tick(&mut bus);
        assert_eq!(program.interleaved(), returns[r].interleaved());
    }
}

#[test]
fn mute_and_gain_changes_apply_to_the_return_on_the_same_samples() {
    let (mut bus, [_, b, c]) = three_sources();
    let ra = bus.add_return(&["phone_a".to_owned()]).unwrap();
    let _ = ticks(&mut bus, 2);
    // Mute B, halve C, with a ramp that finishes inside the next tick.
    bus.set_program_gain_ramped(b, 0.0, 480).unwrap();
    bus.set_program_gain_ramped(c, 0.5, 480).unwrap();
    let _ = ticks(&mut bus, 1);
    let (program, returns) = ticks(&mut bus, 10);
    absent(&program, B_HZ);
    absent(&returns[ra], B_HZ);
    present(&returns[ra], C_HZ, f64::from(AMP) * 0.5);
    absent(&returns[ra], A_HZ);
    // Unmute: B is back in A's return.
    bus.set_program_gain_ramped(b, 1.0, 0).unwrap();
    let (_, returns) = ticks(&mut bus, 10);
    present(&returns[ra], B_HZ, f64::from(AMP));
}

#[test]
fn the_return_follows_a_ramp_sample_for_sample() {
    // During a ramp the return equals program minus the excluded strip exactly:
    // a source-free reference bus with only B and C, ramped identically.
    let (mut bus, [_, b, _]) = three_sources();
    let ra = bus.add_return(&["phone_a".to_owned()]).unwrap();
    let mut reference = ProgramBus::new(fmt(), Rational::new(25, 1));
    let rb = reference.add_source("phone_b", tone_store(B_HZ), 1.0);
    let _ = reference.add_source("studio", tone_store(C_HZ), 1.0);
    bus.set_program_gain_ramped(b, 0.1, 3_000).unwrap();
    reference.set_program_gain_ramped(rb, 0.1, 3_000).unwrap();
    for _ in 0..4 {
        let (_, returns) = tick(&mut bus);
        let expected = reference.tick();
        assert_eq!(returns[ra].interleaved(), expected.interleaved());
    }
}

#[test]
fn a_hot_swapped_contributor_stays_excluded_through_the_crossfade() {
    let (mut bus, [a, _, _]) = three_sources();
    let ra = bus.add_return(&["phone_a".to_owned()]).unwrap();
    let rb = bus.add_return(&["phone_b".to_owned()]).unwrap();
    let _ = ticks(&mut bus, 2);
    // Phone A reconnects on a new store (a different tone, D).
    bus.repoint_crossfade(a, tone_store(D_HZ), 2_400).unwrap();
    for _ in 0..3 {
        let (_, returns) = tick(&mut bus);
        absent(&returns[ra], A_HZ);
        absent(&returns[ra], D_HZ);
    }
    let (program, returns) = ticks(&mut bus, 10);
    present(&program, D_HZ, f64::from(AMP));
    absent(&program, A_HZ);
    absent(&returns[ra], D_HZ);
    present(&returns[rb], D_HZ, f64::from(AMP));
}

#[test]
fn source_loss_and_return_keep_each_return_correct() {
    let (mut bus, [_, b, _]) = three_sources();
    let ra = bus.add_return(&["phone_a".to_owned()]).unwrap();
    let rb = bus.add_return(&["phone_b".to_owned()]).unwrap();
    let _ = ticks(&mut bus, 2);
    // B leaves the bus: B's return is now the program, A's loses B.
    bus.remove_source(b);
    let (program, returns) = ticks(&mut bus, 10);
    assert_eq!(program.interleaved(), returns[rb].interleaved());
    absent(&returns[ra], B_HZ);
    present(&returns[ra], C_HZ, f64::from(AMP));
    // B comes back.
    let _ = bus.add_source("phone_b", tone_store(B_HZ), 1.0);
    let (_, returns) = ticks(&mut bus, 10);
    present(&returns[ra], B_HZ, f64::from(AMP));
    absent(&returns[rb], B_HZ);
    present(&returns[rb], A_HZ, f64::from(AMP));
}

#[test]
fn returns_are_shared_by_exclusion_set_and_bounded() {
    let mut bus = ProgramBus::new(fmt(), Rational::new(25, 1));
    let first = bus
        .add_return(&["b".to_owned(), "a".to_owned(), "a".to_owned()])
        .unwrap();
    assert_eq!(
        bus.add_return(&["a".to_owned(), "b".to_owned()]),
        Some(first)
    );
    for i in 1..MAX_RETURN_BUSES {
        assert!(bus.add_return(&[format!("s{i}")]).is_some());
    }
    assert_eq!(bus.return_count(), MAX_RETURN_BUSES);
    assert_eq!(bus.add_return(&["one_too_many".to_owned()]), None);
}

#[test]
fn an_untaken_return_is_bounded_and_a_catch_up_tick_keeps_its_length() {
    let (mut bus, _) = three_sources();
    let ra = bus.add_return(&["phone_a".to_owned()]).unwrap();
    // A stalled consumer: 100 ticks (4 s) mixed, never taken.
    for _ in 0..100 {
        let _ = bus.tick();
    }
    let returns = bus.take_returns(1_920);
    assert_eq!(returns[ra].frame_count(), 1_920);
    // A shed catch-up (tick_to over three ticks) is one longer block.
    let program = bus.tick_to(103);
    assert_eq!(program.frame_count(), 3 * 1_920);
    let returns = bus.take_returns(program.frame_count());
    assert_eq!(returns[ra].frame_count(), program.frame_count());
    absent(&returns[ra], A_HZ);
}

#[test]
fn a_bus_without_returns_takes_nothing() {
    let (mut bus, _) = three_sources();
    let _ = bus.tick();
    assert_eq!(bus.take_returns(1_920).len(), 0);
}
