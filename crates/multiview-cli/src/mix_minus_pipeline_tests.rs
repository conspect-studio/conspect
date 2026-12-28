//! Mix-minus returns (#1070) through the real pipeline and the `MoQ` window
//! path: each contributor carries a distinct tone, every output is attached
//! through the production `AuthorizedFeedFactory`, and the AAC packets of
//! the converted windows are decoded and measured per frequency (Goertzel).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::as_conversions,
    clippy::too_many_lines,
    clippy::print_stderr,
    clippy::many_single_char_names
)]

use super::*;
use multiview_control::auth::{Principal, Role};
use multiview_control::moq::MoqReject;
use multiview_control::preview::WhepScope;
use multiview_engine::{CooperativePacer, ManualTimeSource, StopSignal, TimeSource};
use multiview_moq::provider::Fence;
use std::collections::BTreeMap;

const RATE: u32 = 48_000;
const AMP: f32 = 0.2;
/// Integer-Hz tones: orthogonal over any whole number of seconds.
const A_HZ: f64 = 450.0;
const B_HZ: f64 = 700.0;
const C_HZ: f64 = 1_100.0;
/// Contributor A's tone after it drops and reconnects on a new store.
const D_HZ: f64 = 1_500.0;
/// Four phases of four seconds (100 ticks at 25 fps).
const PHASE_TICKS: u64 = 100;
const TICKS: u64 = 4 * PHASE_TICKS;

fn config() -> String {
    let output = |id: &str, audio: &str| {
        format!(
            "[[outputs]]\nid = \"{id}\"\nkind = \"hls\"\npath = \"/tmp/multiview-mix-minus/{id}/index.m3u8\"\n\
             codec = \"h264\"\nsegment_ms = 1000\n{audio}\n"
        )
    };
    let mut text = r##"
schema_version = 1
[canvas]
width = 64
height = 64
fps = "25/1"
pixel_format = "nv12"
background = "#101014"
[canvas.color]
profile = "sdr-bt709-limited"
[layout]
kind = "grid"
columns = ["1fr", "1fr", "1fr"]
rows = ["1fr"]
areas = ["a b c"]
[[sources]]
id = "phone_a"
kind = "test"
[[sources]]
id = "phone_b"
kind = "test"
[[sources]]
id = "studio"
kind = "test"
[[sources]]
id = "idle"
kind = "test"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "phone_a"
[[cells]]
id = "cell_b"
area = "b"
[cells.source]
input_id = "phone_b"
[[cells]]
id = "cell_c"
area = "c"
[cells.source]
input_id = "studio"
"##
    .to_owned();
    text.push_str(&output(
        "return_a",
        "[outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\"]",
    ));
    text.push_str(&output(
        "return_b",
        "[outputs.audio]\nmode = \"program\"\nexclude = [\"phone_b\"]",
    ));
    text.push_str(&output(
        "return_idle",
        "[outputs.audio]\nmode = \"program\"\nexclude = [\"idle\"]",
    ));
    text.push_str(&output("prog", ""));
    text.push_str(
        r#"
[audio]
sample_rate_hz = 48000
[[audio.routes]]
input_id = "phone_a"
channels = { kind = "stereo" }
include_in_program_bus = true
[[audio.routes]]
input_id = "phone_b"
channels = { kind = "stereo" }
include_in_program_bus = true
[[audio.routes]]
input_id = "studio"
channels = { kind = "stereo" }
include_in_program_bus = true
"#,
    );
    text
}

/// A timeline store carrying `hz` at `AMP` for the whole run plus margin.
fn tone_store(hz: f64) -> Arc<multiview_audio::store::AudioStore> {
    use multiview_audio::{AudioBlock, AudioFormat, ChannelLayout};
    let format = AudioFormat::new(RATE, ChannelLayout::Stereo);
    let frames = 20 * RATE as usize;
    let store = Arc::new(multiview_audio::store::AudioStore::timeline(format, frames));
    let mut samples = Vec::with_capacity(frames * 2);
    for n in 0..frames {
        let v = AMP * (2.0 * std::f64::consts::PI * hz * n as f64 / f64::from(RATE)).sin() as f32;
        samples.push(v);
        samples.push(v);
    }
    store
        .publish_at(0, &AudioBlock::from_interleaved(format, samples).unwrap())
        .unwrap();
    store
}

/// The test harness replaces the configured runners in config order and
/// names their bindings `test-sink-<index>`.
fn sink(id: &str) -> String {
    let index = ["return_a", "return_b", "return_idle", "prog"]
        .iter()
        .position(|candidate| *candidate == id)
        .unwrap();
    format!("test-sink-{index}")
}

fn principal(outputs: Option<Vec<String>>) -> Principal {
    Principal {
        key_id: "mix-minus-test".to_owned(),
        role: Role::Operator,
        scoped_object_ids: None,
        scoped_output_ids: outputs,
        scoped_discovery_domains: None,
    }
}

/// What one healthy `MoQ` subscriber received: per audio packet its PTS
/// (microseconds) and payload, and every video PTS.
#[derive(Default)]
struct Received {
    audio: BTreeMap<u64, Vec<u8>>,
    audio_tracks: std::collections::BTreeSet<String>,
    video_pts: Vec<u64>,
}

/// Drain a fence promptly on its own thread (a healthy viewer).
fn drain(
    mut rx: tokio::sync::mpsc::Receiver<multiview_moq::av::AvWindow>,
) -> std::thread::JoinHandle<Received> {
    std::thread::spawn(move || {
        let mut received = Received::default();
        while let Some(window) = rx.blocking_recv() {
            for packet in &window.video.packets {
                received.video_pts.push(packet.pts_us);
            }
            for (name, packets) in &window.audio {
                if !packets.is_empty() {
                    received.audio_tracks.insert(name.clone());
                }
                for packet in packets {
                    received
                        .audio
                        .insert(packet.pts_us, packet.payload.to_vec());
                }
            }
        }
        received
    })
}

/// Decode the AAC packets in PTS order: `(first pts in µs, left channel)`.
fn decode(received: &Received) -> (u64, Vec<f64>) {
    let reference = multiview_output::AudioRenditionEncoder::new(
        &multiview_output::AudioEncodeConfig::aac(RATE, 2, 128_000),
    )
    .unwrap();
    let mut decoder = multiview_ffmpeg::StreamAudioDecoder::from_codec_parameters(
        reference.codec_params(),
        reference.time_base(),
    )
    .unwrap();
    let first = *received.audio.keys().next().expect("audio packets");
    let mut left = Vec::new();
    for payload in received.audio.values() {
        let raw = ffmpeg_next::codec::packet::Packet::copy(payload);
        let packet = multiview_ffmpeg::EncodedPacket::from_audio_packet(raw);
        let pcm = decoder.decode_interleaved(&packet).unwrap();
        left.extend(pcm.chunks(2).map(|c| f64::from(c[0])));
    }
    (first, left)
}

fn goertzel(x: &[f64], hz: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * hz / f64::from(RATE);
    let coeff = 2.0 * w.cos();
    let (mut s1, mut s2) = (0.0f64, 0.0f64);
    for &v in x {
        let s0 = v + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    2.0 * (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt() / x.len() as f64
}

/// Tone levels over media seconds `[from, from + 2)` of a decoded stream.
fn levels(decoded: &(u64, Vec<f64>), from: f64) -> [f64; 4] {
    let (first_us, left) = decoded;
    let start = ((from - *first_us as f64 / 1e6) * f64::from(RATE)).round() as usize;
    let span = &left[start..start + 2 * RATE as usize];
    [A_HZ, B_HZ, C_HZ, D_HZ].map(|hz| goertzel(span, hz))
}

fn report(name: &str, phase: usize, l: [f64; 4]) {
    eprintln!(
        "{name} phase {phase}: A(450)={:.4} B(700)={:.4} C(1100)={:.4} D(1500)={:.4}",
        l[0], l[1], l[2], l[3]
    );
}

/// A tone is present at > 0.02 and absent below 1% of the loudest one.
fn check(name: &str, phase: usize, l: [f64; 4], present: &[usize], absent: &[usize]) {
    report(name, phase, l);
    let loudest = l.iter().copied().fold(0.0, f64::max);
    for &i in present {
        assert!(l[i] > 0.02, "{name} phase {phase}: tone {i} missing: {l:?}");
    }
    for &i in absent {
        assert!(
            l[i] < loudest * 0.01,
            "{name} phase {phase}: tone {i} must be absent: {l:?}"
        );
    }
}

#[test]
fn mix_minus_returns_reach_moq_viewers_without_their_own_contributor() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let config = MultiviewConfig::load_from_toml(&config()).unwrap();
        config.validate().unwrap();
        let mut pipeline = Pipeline::build(&config).unwrap();
        pipeline.enable_program_audio();
        pipeline.set_test_audio_store("phone_a", tone_store(A_HZ));
        pipeline.set_test_audio_store("phone_b", tone_store(B_HZ));
        pipeline.set_test_audio_store("studio", tone_store(C_HZ));
        let factory = pipeline.moq_feed_factory();
        let slot = pipeline.window_subscriptions();
        let audio_route = pipeline.audio_route_slot();
        let mut routing = config.audio.clone().unwrap();
        let runners: Vec<TestSinkRunner> = (0..4)
            .map(|_| -> TestSinkRunner {
                Box::new(|rx: Receiver<EncodedPacket>| {
                    let mut frames = 0;
                    while rx.recv().is_ok() {
                        frames += 1;
                    }
                    TestSinkOutcome { frames }
                })
            })
            .collect();
        let clock = Arc::new(ManualTimeSource::new());
        let driver_clock = Arc::clone(&clock);
        let stop_clock = Arc::new(AtomicBool::new(false));
        let stop_driver = Arc::clone(&stop_clock);
        // The test's own paced clock. At each phase boundary it applies the
        // phase's live change through the run's audio control handle:
        // 1 -> 2: mute B, studio to -6 dB; 2 -> 3: A is lost;
        // 3 -> 4: A reconnects on a new store with tone D.
        let ticks = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&ticks);
        let controller = std::thread::spawn(move || {
            let mut applied = 0_u64;
            while !stop_driver.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(40));
                let emitted = observed.load(Ordering::Acquire);
                let phase = emitted / PHASE_TICKS;
                if let (Some(handle), true) = (audio_route.load(), phase > applied) {
                    applied = phase;
                    if phase == 1 {
                        for route in &mut routing.routes {
                            match route.input_id.as_str() {
                                "phone_b" => route.mute = true,
                                "studio" => route.gain_db = -6.0206,
                                _ => {}
                            }
                        }
                        let _ = handle.request_routing(&routing);
                    } else if phase == 2 {
                        assert!(handle.remove_source("phone_a"));
                    } else if phase == 3 {
                        assert!(handle.set_source_audio("phone_a", Some(tone_store(D_HZ))));
                    }
                }
                driver_clock.advance(Duration::from_millis(40));
            }
        });
        let driver = std::thread::spawn(move || {
            let runner = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let time: Arc<dyn TimeSource> = clock;
            runner.block_on(pipeline.drive_streaming_for_test(
                StreamTestParams {
                    time,
                    pacer: CooperativePacer,
                    max_ticks: Some(TICKS),
                    policy: SendPolicy::BlockForExact,
                    runners,
                    hot_tick_observer: Some(ticks),
                    consumer_fault_after_ticks: None,
                    shed_at_tick: None,
                },
                &StopSignal::new(),
            ))
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        // Each H.264 binding is admitted at its own first keyframe window.
        while slot.load().is_none_or(|subs| subs.admitted().len() < 4) {
            assert!(!driver.is_finished(), "{:?}", driver.join().unwrap().err());
            assert!(
                tokio::time::Instant::now() < deadline,
                "factory unavailable"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let global = principal(None);
        let mut feeds = Vec::new();
        let mut drains = BTreeMap::new();
        for id in ["return_a", "return_b", "return_idle", "prog"] {
            let (fence, rx) = Fence::channel(64);
            feeds.push(
                factory
                    .attach(&global, &WhepScope::Output(sink(id)), fence)
                    .unwrap_or_else(|e| panic!("attach {id}: {e:?}")),
            );
            drains.insert(id, drain(rx));
        }
        // Per-object authorization is unchanged: a principal scoped to
        // `return_a` gets its return, never another contributor's.
        let scoped = principal(Some(vec![sink("return_a"), "program:main".to_owned()]));
        let (fence, _rx) = Fence::channel(4);
        assert!(matches!(
            factory.attach(&scoped, &WhepScope::Output(sink("return_b")), fence),
            Err(MoqReject::Forbidden)
        ));
        let (fence, _scoped_rx) = Fence::channel(4);
        feeds.push(
            factory
                .attach(&scoped, &WhepScope::Output(sink("return_a")), fence)
                .expect("scoped to its own return"),
        );
        // A return viewer that never reads: its bounded fence fills and is
        // revoked; the engine and every other viewer carry on.
        let (stalled, stalled_rx) = Fence::channel(1);
        feeds.push(
            factory
                .attach(
                    &global,
                    &WhepScope::Output(sink("return_a")),
                    stalled.clone(),
                )
                .unwrap(),
        );

        let result = tokio::task::spawn_blocking(move || driver.join().unwrap())
            .await
            .unwrap()
            .expect("drive streaming");
        stop_clock.store(true, Ordering::Release);
        controller.join().unwrap();
        assert_eq!(result.report.frames, TICKS, "every tick emitted");
        assert!(stalled.revocation().is_revoked(), "stalled viewer fenced");
        assert!(
            stalled_rx.len() <= 1,
            "stalled viewer holds at most its bound"
        );
        drop(feeds);
        let received: BTreeMap<&str, Received> = drains
            .into_iter()
            .map(|(id, join)| (id, join.join().unwrap()))
            .collect();

        for (id, got) in &received {
            assert_eq!(got.audio_tracks.len(), 1, "{id}: one program-slot stream");
            // No added jitter: one AAC frame (1024 samples) per PTS step and
            // one video frame per 40 ms tick, end to end.
            let pts: Vec<u64> = got.audio.keys().copied().collect();
            assert!(pts.len() > 600, "{id}: {} audio packets", pts.len());
            for pair in pts.windows(2) {
                let step = pair[1] - pair[0];
                assert!((21_333..=21_334).contains(&step), "{id}: audio step {step}");
            }
            for pair in got.video_pts.windows(2) {
                assert_eq!(pair[1] - pair[0], 40_000, "{id}: video step");
            }
        }

        // Excluding a source that is not on the bus is the program, encoded
        // byte for byte (same PCM, same normaliser state, same encoder).
        let (idle, prog) = (&received["return_idle"].audio, &received["prog"].audio);
        let common: Vec<_> = idle.keys().filter(|pts| prog.contains_key(pts)).collect();
        assert!(common.len() > 600, "{} common packets", common.len());
        for pts in common {
            assert_eq!(idle[pts], prog[pts], "return_idle == program at {pts}");
        }

        let decoded: BTreeMap<&str, (u64, Vec<f64>)> = received
            .iter()
            .map(|(id, got)| (*id, decode(got)))
            .collect();
        let (a, b, c, d) = (0, 1, 2, 3);
        let starts = [1.0, 5.0, 9.0, 13.0];
        let at = |id: &str, phase: usize| levels(&decoded[id], starts[phase]);

        // Phase 1: everyone live.
        check("prog", 1, at("prog", 0), &[a, b, c], &[d]);
        check("return_a", 1, at("return_a", 0), &[b, c], &[a, d]);
        check("return_b", 1, at("return_b", 0), &[a, c], &[b, d]);
        // Phase 2: B muted, studio at -6 dB.
        check("prog", 2, at("prog", 1), &[a, c], &[b, d]);
        check("return_a", 2, at("return_a", 1), &[c], &[a, b, d]);
        let l = at("return_b", 1);
        check("return_b", 2, l, &[a, c], &[b, d]);
        let ratio = l[c] / l[a];
        eprintln!("return_b phase 2: studio/phone_a = {ratio:.3} (expected 0.5)");
        assert!((0.45..0.55).contains(&ratio), "gain change ratio {ratio}");
        // Phase 3: A is lost.
        check("return_a", 3, at("return_a", 2), &[c], &[a, b, d]);
        check("return_b", 3, at("return_b", 2), &[c], &[a, b, d]);
        // Phase 4: A reconnects on a new store (tone D) and stays excluded
        // from its own return.
        check("prog", 4, at("prog", 3), &[c, d], &[a, b]);
        check("return_a", 4, at("return_a", 3), &[c], &[a, b, d]);
        check("return_b", 4, at("return_b", 3), &[c, d], &[a, b]);
    });
}

/// Opus round trip of interleaved stereo PCM at the WHEP preview settings
/// (96 kbit/s, 20 ms frames): the left channel as decoded.
fn opus_round_trip(pcm: &[f32]) -> Vec<f64> {
    let mut encoder = multiview_ffmpeg::OpusEncoder::new(96_000).unwrap();
    let mut decoder =
        multiview_ffmpeg::OpusDecoder::new(multiview_core::time::Rational::new(1, 48_000)).unwrap();
    let mut left = Vec::new();
    let mut take = |encoder: &mut multiview_ffmpeg::OpusEncoder| {
        while let Ok(Some(packet)) = encoder.receive_packet() {
            decoder
                .push(packet.payload().unwrap(), packet.pts())
                .unwrap();
            while let Some(block) = decoder.receive_block().unwrap() {
                left.extend(block.interleaved.chunks(2).map(|c| f64::from(c[0])));
            }
        }
    };
    for chunk in pcm.chunks(1920 * 2) {
        encoder.push_interleaved_f32(chunk).unwrap();
        take(&mut encoder);
    }
    left
}

/// The WHEP fallback: the same run publishes one bounded tap per return,
/// keyed by configured output id; the consumer pushes each return's
/// post-loudnorm block there. Draining them like the WHEP encode pump and
/// crossing the real Opus boundary, each output hears its own return.
#[test]
fn mix_minus_returns_reach_the_whep_fallback_taps_through_opus() {
    const WHEP_TICKS: u64 = 150;
    let config = MultiviewConfig::load_from_toml(&config()).unwrap();
    let mut pipeline = Pipeline::build(&config).unwrap();
    pipeline.enable_program_audio();
    pipeline.set_test_audio_store("phone_a", tone_store(A_HZ));
    pipeline.set_test_audio_store("phone_b", tone_store(B_HZ));
    pipeline.set_test_audio_store("studio", tone_store(C_HZ));
    let taps = crate::preview::ReturnAudioTaps::default();
    pipeline.set_return_audio_previews(taps.clone());
    let program = crate::preview::ProgramAudioSlot::new();
    pipeline.set_program_audio_preview(program.clone());
    let stop = Arc::new(AtomicBool::new(false));
    // The WHEP encode pump's role: drain each tap off the consumer thread.
    let drainer = {
        let (taps, program, stop) = (taps.clone(), program.clone(), Arc::clone(&stop));
        std::thread::spawn(move || {
            let mut heard: BTreeMap<&str, Vec<f32>> = BTreeMap::new();
            let mut lost = 0_usize;
            while !stop.load(Ordering::Acquire) {
                for id in ["return_a", "return_b", "return_idle", "prog"] {
                    let slot = if id == "prog" {
                        Some(program.clone())
                    } else {
                        taps.for_output(id)
                    };
                    if let Some(slot) = slot {
                        lost = lost.max(slot.len());
                        while let Some(block) = slot.pop() {
                            heard.entry(id).or_default().extend(block.interleaved());
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            (heard, lost, taps.slots().len())
        })
    };
    let runners: Vec<TestSinkRunner> = (0..4)
        .map(|_| -> TestSinkRunner {
            Box::new(|rx: Receiver<EncodedPacket>| {
                let mut frames = 0;
                while rx.recv().is_ok() {
                    frames += 1;
                }
                TestSinkOutcome { frames }
            })
        })
        .collect();
    let clock = Arc::new(ManualTimeSource::new());
    let driver_clock = Arc::clone(&clock);
    let stop_clock = Arc::clone(&stop);
    let ticker = std::thread::spawn(move || {
        while !stop_clock.load(Ordering::Acquire) {
            // Real-time pacing: a faster clock only measures machine load.
            std::thread::sleep(Duration::from_millis(40));
            driver_clock.advance(Duration::from_millis(40));
        }
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let time: Arc<dyn TimeSource> = clock;
    let result = runtime
        .block_on(pipeline.drive_streaming_for_test(
            StreamTestParams {
                time,
                pacer: CooperativePacer,
                max_ticks: Some(WHEP_TICKS),
                policy: SendPolicy::BlockForExact,
                runners,
                hot_tick_observer: None,
                consumer_fault_after_ticks: None,
                shed_at_tick: None,
            },
            &StopSignal::new(),
        ))
        .expect("drive streaming");
    std::thread::sleep(Duration::from_millis(50));
    stop.store(true, Ordering::Release);
    ticker.join().unwrap();
    let (heard, deepest, published) = drainer.join().unwrap();
    assert_eq!(result.report.frames, WHEP_TICKS);
    // Three declared sets: three taps, each bounded by the preview ring.
    assert_eq!(published, 3);
    assert!(
        deepest <= 8,
        "a tap never holds more than its ring: {deepest}"
    );
    let mut levels_of = BTreeMap::new();
    for (id, pcm) in &heard {
        let left = opus_round_trip(pcm);
        assert!(
            left.len() > 4 * RATE as usize,
            "{id}: {} samples",
            left.len()
        );
        // Two seconds well inside the run (skip start-up and Opus delay).
        let span = &left[RATE as usize..3 * RATE as usize];
        let l = [A_HZ, B_HZ, C_HZ, D_HZ].map(|hz| goertzel(span, hz));
        report(&format!("whep {id}"), 1, l);
        levels_of.insert(*id, l);
    }
    let (a, b, c, d) = (0, 1, 2, 3);
    check("whep prog", 1, levels_of["prog"], &[a, b, c], &[d]);
    check("whep return_a", 1, levels_of["return_a"], &[b, c], &[a, d]);
    check("whep return_b", 1, levels_of["return_b"], &[a, c], &[b, d]);
    check(
        "whep return_idle",
        1,
        levels_of["return_idle"],
        &[a, b, c],
        &[d],
    );
}

/// Hann-windowed single-bin amplitude of `hz` over one short frame: a tone of
/// amplitude `a` reads `a`; a tone five or more bins away leaks below 1e-3.
fn frame_level(x: &[f64], hz: f64) -> f64 {
    let n = x.len() as f64;
    let w = 2.0 * std::f64::consts::PI * hz / f64::from(RATE);
    let (mut re, mut im, mut sum) = (0.0, 0.0, 0.0);
    for (i, &v) in x.iter().enumerate() {
        let hann = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n).cos();
        re += v * hann * (w * i as f64).cos();
        im -= v * hann * (w * i as f64).sin();
        sum += hann;
    }
    2.0 * re.hypot(im) / sum
}

const AAC_SAMPLES: usize = 1024;

#[test]
fn aac_tail_alignment_prevents_a_false_excluded_tone_without_hiding_real_one() {
    let tail = |frames: usize, a: f64| {
        let mut encoder = multiview_output::AudioRenditionEncoder::new(
            &multiview_output::AudioEncodeConfig::aac(RATE, 2, 128_000),
        )
        .unwrap();
        let last_start = (frames - 1) / AAC_SAMPLES * AAC_SAMPLES;
        let samples: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let t = std::f64::consts::TAU * i as f64 / f64::from(RATE);
                // B and C at the steady level of the normalised return. Add A only
                // in the final frame, so a lost tail would miss the positive control.
                let leak = if i >= last_start { a } else { 0.0 };
                let value =
                    leak * (t * A_HZ).sin() + 0.113_44 * ((t * B_HZ).sin() + (t * C_HZ).sin());
                [value as f32; 2]
            })
            .collect();
        let mut packets = encoder.encode_interleaved(&samples, frames).unwrap();
        packets.extend(encoder.finish().unwrap());
        let mut received = Received::default();
        for (index, packet) in packets.iter().enumerate() {
            received
                .audio
                .insert(index as u64, packet.payload().unwrap().to_vec());
        }
        let (_, pcm) = decode(&received);
        pcm[pcm.len() - AAC_SAMPLES..].to_vec()
    };
    let short = 12 * RATE as usize;
    let aligned = 570 * AAC_SAMPLES;
    assert_eq!(short % AAC_SAMPLES, 512);
    // A half-frame AAC flush can read as A even when only B and C were fed.
    let clean = tail(short, 0.0);
    let contaminated = tail(short, 0.01);
    assert!(frame_level(&clean, A_HZ) > 0.002);
    // Measure the known 512 valid samples, not the codec padding. A real
    // leak confined to those samples must still trip the original threshold.
    let valid = short % AAC_SAMPLES;
    let absent = frame_level(&clean[..valid], A_HZ);
    let present = frame_level(&contaminated[..valid], A_HZ);
    eprintln!(
        "partial tail: padded negative {}, valid negative {absent}, valid positive {present}",
        frame_level(&clean, A_HZ)
    );
    assert!(absent < 0.002, "partial negative: {absent}");
    assert!(present > 0.002, "partial positive: {present}");
    // Keep the same bound and full-frame analysis for negative and positive controls.
    assert!(frame_level(&tail(aligned, 0.0), A_HZ) < 0.002);
    assert!(frame_level(&tail(aligned, 0.01), A_HZ) > 0.002);
}

/// Review F4: operator takes on a return output, through the real pipeline,
/// the routed-audio manager and the `MoQ` window path. `return_a` (excluding
/// `phone_a`) is taken to `Source(phone_a)` (its own source: silence), to
/// `Source(studio)` and back to `Program` (its return), each with the routed
/// crossfade. Every decoded AAC frame of `return_a`, crossfades and the move
/// back to the shared return stage included, is measured: `phone_a` never
/// sounds, while `prog` carries it throughout.
#[test]
fn takes_on_a_return_output_never_deliver_its_excluded_source_in_any_frame() {
    // At 25 fps each tick supplies 1920 samples; 16 ticks make exactly 30 AAC
    // frames. Stop on this grid so a partial AAC flush cannot leak B/C into A's bin.
    const TAKE_TICKS: u64 = 304;
    const END_SAMPLE: u64 = TAKE_TICKS * RATE as u64 / 25;
    assert_eq!(END_SAMPLE % AAC_SAMPLES as u64, 0);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let config = MultiviewConfig::load_from_toml(&config()).unwrap();
        config.validate().unwrap();
        let mut pipeline = Pipeline::build(&config).unwrap();
        pipeline.enable_program_audio();
        pipeline.set_test_audio_store("phone_a", tone_store(A_HZ));
        pipeline.set_test_audio_store("phone_b", tone_store(B_HZ));
        pipeline.set_test_audio_store("studio", tone_store(C_HZ));
        let factory = pipeline.moq_feed_factory();
        let slot = pipeline.window_subscriptions();
        let routing = pipeline.output_routing();
        let runners: Vec<TestSinkRunner> = (0..4)
            .map(|_| -> TestSinkRunner {
                Box::new(|rx: Receiver<EncodedPacket>| {
                    let mut frames = 0;
                    while rx.recv().is_ok() {
                        frames += 1;
                    }
                    TestSinkOutcome { frames }
                })
            })
            .collect();
        let clock = Arc::new(ManualTimeSource::new());
        let driver_clock = Arc::clone(&clock);
        let stop_clock = Arc::new(AtomicBool::new(false));
        let stop_driver = Arc::clone(&stop_clock);
        let ticks = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&ticks);
        // At ticks 75, 150 and 225: the three takes on output 0 (return_a).
        let controller = std::thread::spawn(move || {
            let plan = [
                (
                    75,
                    "own-source",
                    crate::output_routing::AudioChoice::Source("phone_a".into()),
                ),
                (
                    150,
                    "studio",
                    crate::output_routing::AudioChoice::Source("studio".into()),
                ),
                (225, "program", crate::output_routing::AudioChoice::Program),
            ];
            let mut next = 0;
            let mut results = Vec::new();
            let mut outcomes = None;
            while !stop_driver.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(40));
                if let Some(handle) = routing.load() {
                    let rx = outcomes.get_or_insert_with(|| handle.outcomes().unwrap());
                    while let Ok(outcome) = rx.try_recv() {
                        results.push(outcome);
                    }
                    if let Some((at, op, choice)) = plan.get(next).cloned() {
                        if observed.load(Ordering::Acquire) >= at {
                            handle
                                .try_take(crate::output_routing::OutputTake {
                                    operation_id: op.into(),
                                    output_index: 0,
                                    bus: None,
                                    audio: Some(choice),
                                    principal: "operator".into(),
                                })
                                .unwrap();
                            next += 1;
                        }
                    }
                }
                driver_clock.advance(Duration::from_millis(40));
            }
            if let Some(rx) = outcomes {
                while let Ok(outcome) = rx.try_recv() {
                    results.push(outcome);
                }
            }
            results
        });
        let driver = std::thread::spawn(move || {
            let runner = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let time: Arc<dyn TimeSource> = clock;
            runner.block_on(pipeline.drive_streaming_for_test(
                StreamTestParams {
                    time,
                    pacer: CooperativePacer,
                    max_ticks: Some(TAKE_TICKS),
                    policy: SendPolicy::BlockForExact,
                    runners,
                    hot_tick_observer: Some(ticks),
                    consumer_fault_after_ticks: None,
                    shed_at_tick: None,
                },
                &StopSignal::new(),
            ))
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while slot.load().is_none_or(|subs| subs.admitted().len() < 4) {
            assert!(!driver.is_finished(), "{:?}", driver.join().unwrap().err());
            assert!(
                tokio::time::Instant::now() < deadline,
                "factory unavailable"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let global = principal(None);
        let mut feeds = Vec::new();
        let mut drains = BTreeMap::new();
        for id in ["return_a", "prog"] {
            let (fence, rx) = Fence::channel(64);
            feeds.push(
                factory
                    .attach(&global, &WhepScope::Output(sink(id)), fence)
                    .unwrap_or_else(|e| panic!("attach {id}: {e:?}")),
            );
            drains.insert(id, drain(rx));
        }
        let result = tokio::task::spawn_blocking(move || driver.join().unwrap())
            .await
            .unwrap()
            .expect("drive streaming");
        stop_clock.store(true, Ordering::Release);
        let outcomes = controller.join().unwrap();
        assert_eq!(result.report.frames, TAKE_TICKS, "every tick emitted");
        for op in ["own-source", "studio", "program"] {
            let o = outcomes
                .iter()
                .find(|o| o.operation_id == op)
                .unwrap_or_else(|| panic!("{op}: no outcome in {outcomes:?}"));
            assert_eq!(
                o.outcome,
                crate::output_routing::TakeResult::Applied,
                "{op}: {o:?}"
            );
        }
        drop(feeds);
        let received: BTreeMap<&str, Received> = drains
            .into_iter()
            .map(|(id, join)| (id, join.join().unwrap()))
            .collect();

        // Per AAC frame (1024 samples), skipping the decoder's priming frame.
        let frames = |id: &str| -> Vec<[f64; 3]> {
            let (_, left) = decode(&received[id]);
            let last_pts_us = *received[id].audio.keys().next_back().unwrap();
            // Window timestamps truncate to microseconds. Recover the nearest sample.
            let last_sample = (last_pts_us * u64::from(RATE) + 500_000) / 1_000_000;
            assert_eq!(last_sample % AAC_SAMPLES as u64, 0, "{id} AAC grid");
            assert!(
                last_sample + AAC_SAMPLES as u64 <= END_SAMPLE,
                "{id} AAC tail exceeds PCM"
            );
            assert_eq!(left.len() % AAC_SAMPLES, 0, "{id} decoded PCM grid");
            left.chunks_exact(AAC_SAMPLES)
                .skip(2)
                .map(|f| [A_HZ, B_HZ, C_HZ].map(|hz| frame_level(f, hz)))
                .collect()
        };
        let ret = frames("return_a");
        let prog = frames("prog");
        assert!(ret.len() > 400, "return_a: {} frames", ret.len());
        for tone in [1, 2] {
            let prev = ret[ret.len() - 2][tone];
            let tail = ret[ret.len() - 1][tone];
            assert!(
                prev > 0.05 && (tail - prev).abs() < prev * 0.1,
                "return_a final frame lost wanted tone {tone}: {tail} vs {prev}"
            );
        }
        let worst_a = ret.iter().map(|l| l[0]).fold(0.0, f64::max);
        let prog_min_a = prog.iter().map(|l| l[0]).fold(f64::MAX, f64::min);
        let silent = ret.iter().filter(|l| l.iter().all(|&v| v < 0.002)).count();
        let studio_only = ret.iter().filter(|l| l[2] > 0.15 && l[1] < 0.002).count();
        let with_b = ret.iter().filter(|l| l[1] > 0.15 && l[2] > 0.15).count();
        eprintln!(
            "return_a: {} frames; phone_a per-frame max {worst_a:.6}; \
             {silent} silent, {studio_only} studio-only, {with_b} return frames; \
             prog phone_a per-frame min {prog_min_a:.4}",
            ret.len()
        );
        // Loudness normalisation sets the program's tones near 0.09, so the
        // excluded bound (0.002) is ~33 dB under phone_a's quietest frame on
        // the program. The takes really happened: the own-source take is
        // silence, the
        // studio take drops phone_b, and the return carries phone_b again.
        assert!(silent > 50, "own-source take is silence: {silent}");
        assert!(studio_only > 50, "studio take: {studio_only}");
        assert!(with_b > 100, "return frames before and after: {with_b}");
        assert!(
            prog_min_a > 0.05,
            "prog carries phone_a in every frame: {prog_min_a}"
        );
        for (i, l) in ret.iter().enumerate() {
            assert!(l[0] < 0.002, "return_a frame {i} carries phone_a: {l:?}");
        }
    });
}

/// #1070 follow-up 2: a `webrtc` output declaring `exclude` carries its
/// return as Opus on its own egress feed (what `POST /api/v1/whep/{id}`
/// serves), next to its video. Through the real pipeline: the feed's audio
/// samples are Opus-decoded in RTP-timestamp order and measured per tone; the
/// stamps sit on the output's 48 kHz timeline (one 20 ms step apart), and a
/// plain `webrtc` output beside it stays video-only as before.
/// Per output: its audio samples (RTP stamp, Opus frame) and video count.
#[cfg(feature = "webrtc-native")]
type Drained = (Vec<(u32, Vec<u8>)>, usize);

/// A browser-like recvonly WHEP offer for video + audio.
#[cfg(feature = "webrtc-native")]
fn viewer_offer() -> String {
    use multiview_webrtc::transport::{Direction, MediaKind, Session, SessionConfig};
    let mut viewer = Session::new(&SessionConfig::default(), std::time::Instant::now());
    viewer
        .add_host_candidate("[::1]:50000".parse().unwrap())
        .unwrap();
    viewer
        .create_offer_with_direction(&[MediaKind::Video, MediaKind::Audio], Direction::RecvOnly)
        .unwrap()
}

#[cfg(feature = "webrtc-native")]
#[test]
fn a_webrtc_return_output_carries_its_return_as_opus_on_its_egress_feed() {
    const RTC_TICKS: u64 = 125;
    let mut text = config();
    text.push_str(
        "[[outputs]]\nid = \"rtc_a\"\nkind = \"webrtc\"\nlabel = \"rtc a\"\ncodec = \"h264\"\n\
         [outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\"]\n\
         [[outputs]]\nid = \"rtc_plain\"\nkind = \"webrtc\"\nlabel = \"rtc plain\"\ncodec = \"h264\"\n\
         [[outputs]]\nid = \"rtc_prog\"\nkind = \"webrtc\"\nlabel = \"rtc prog\"\ncodec = \"h264\"\n\
         [outputs.audio]\nmode = \"program\"\n",
    );
    let config = MultiviewConfig::load_from_toml(&text).unwrap();
    let mut pipeline = Pipeline::build(&config).unwrap();
    pipeline.enable_program_audio();
    pipeline.set_test_audio_store("phone_a", tone_store(A_HZ));
    pipeline.set_test_audio_store("phone_b", tone_store(B_HZ));
    pipeline.set_test_audio_store("studio", tone_store(C_HZ));
    let feeds: BTreeMap<String, multiview_webrtc::egress::EgressFeed> = pipeline
        .egress_registry()
        .entries()
        .into_iter()
        .map(|(id, entry)| (id, entry.feed))
        .collect();
    assert_eq!(feeds.len(), 3);
    // Review finding A: a WHEP answer advertises audio only for an output
    // that really sends it. Negotiated on a real endpoint while the run is
    // live, against a viewer offer with video + audio.
    let (endpoint, whep) = multiview_webrtc::transport::WhepServeEndpoint::bind(
        multiview_webrtc::config::EndpointConfig {
            udp_port: 0,
            advertised_addresses: vec!["2001:db8::1".parse().unwrap()],
            ..multiview_webrtc::config::EndpointConfig::default()
        },
    )
    .unwrap();
    for (id, feed) in &feeds {
        whep.register_output(id, 8, feed.clone());
    }
    // Drain like the WHEP driver: the feed is bounded drop-oldest.
    let stop = Arc::new(AtomicBool::new(false));
    let drainer = {
        let (feeds, stop, whep) = (feeds.clone(), Arc::clone(&stop), whep.clone());
        std::thread::spawn(move || {
            let mut got: BTreeMap<String, Drained> = BTreeMap::new();
            let mut answers: BTreeMap<String, String> = BTreeMap::new();
            loop {
                let done = stop.load(Ordering::Acquire);
                // Once the return output carries audio, answer every output.
                if answers.is_empty() && got.get("rtc_a").is_some_and(|g| g.0.len() > 10) {
                    for id in feeds.keys() {
                        let answer = whep
                            .negotiate(id, &viewer_offer(), whep.produces_audio(id))
                            .unwrap()
                            .answer_sdp;
                        answers.insert(id.clone(), answer);
                    }
                }
                for (id, feed) in &feeds {
                    let entry = got.entry(id.clone()).or_default();
                    while let Some(sample) = feed.pop() {
                        match sample.media {
                            multiview_webrtc::egress::EgressMedia::Audio => {
                                entry.0.push((sample.rtp_timestamp, sample.data));
                            }
                            _ => entry.1 += 1,
                        }
                    }
                }
                if done {
                    return (got, answers);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        })
    };
    // The four HLS outputs run as fakes; the two webrtc outputs run their
    // real egress runners (the cast seam keeps real runners past the fakes).
    let runners: Vec<TestSinkRunner> = (0..4)
        .map(|_| -> TestSinkRunner {
            Box::new(|rx: Receiver<EncodedPacket>| {
                let mut frames = 0;
                while rx.recv().is_ok() {
                    frames += 1;
                }
                TestSinkOutcome { frames }
            })
        })
        .collect();
    let clock = Arc::new(ManualTimeSource::new());
    let driver_clock = Arc::clone(&clock);
    let stop_clock = Arc::clone(&stop);
    let ticker = std::thread::spawn(move || {
        while !stop_clock.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(40));
            driver_clock.advance(Duration::from_millis(40));
        }
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let time: Arc<dyn TimeSource> = clock;
    let result = runtime
        .block_on(pipeline.drive_streaming_with_cast_for_test(
            StreamTestParams {
                time,
                pacer: CooperativePacer,
                max_ticks: Some(RTC_TICKS),
                policy: SendPolicy::BlockForExact,
                runners,
                hot_tick_observer: None,
                consumer_fault_after_ticks: None,
                shed_at_tick: None,
            },
            &StopSignal::new(),
        ))
        .expect("drive streaming");
    std::thread::sleep(Duration::from_millis(200));
    stop.store(true, Ordering::Release);
    ticker.join().unwrap();
    let (got, answers) = drainer.join().unwrap();
    drop(endpoint);
    let audio_direction = |id: &str| {
        let answer = &answers[id];
        let section = &answer[answer.find("m=audio").expect(answer)..];
        let section = section[2..]
            .find("\nm=")
            .map_or(section, |end| &section[..end + 2]);
        ["sendonly", "inactive", "recvonly", "sendrecv"]
            .into_iter()
            .find(|d| section.contains(&format!("a={d}")))
            .unwrap()
    };
    assert_eq!(
        audio_direction("rtc_a"),
        "sendonly",
        "the return output sends audio"
    );
    assert_eq!(
        audio_direction("rtc_plain"),
        "inactive",
        "a plain output sends none"
    );
    assert_eq!(
        audio_direction("rtc_prog"),
        "inactive",
        "mode = program without exclude has no pump: no audio"
    );
    let (prog_audio, _) = &got["rtc_prog"];
    assert!(prog_audio.is_empty(), "and indeed carries none");
    assert_eq!(result.report.frames, RTC_TICKS);
    let (plain_audio, plain_video) = &got["rtc_plain"];
    assert!(
        plain_audio.is_empty(),
        "a plain webrtc output stays video-only"
    );
    assert!(*plain_video > 0);
    let (audio, video) = &got["rtc_a"];
    assert!(*video > 0, "the return output still carries its video");
    // 5 s of 20 ms frames, less the encoder lookahead.
    assert!(audio.len() > 200, "{} audio samples", audio.len());
    for pair in audio.windows(2) {
        assert_eq!(
            pair[1].0.wrapping_sub(pair[0].0),
            960,
            "contiguous 20 ms Opus frames on the 48 kHz timeline"
        );
    }
    let mut decoder =
        multiview_ffmpeg::OpusDecoder::new(multiview_core::time::Rational::new(1, 48_000)).unwrap();
    let mut left = Vec::new();
    for (stamp, data) in audio {
        decoder.push(data, Some(i64::from(*stamp))).unwrap();
        while let Some(block) = decoder.receive_block().unwrap() {
            left.extend(block.interleaved.chunks(2).map(|c| f64::from(c[0])));
        }
    }
    let span = &left[RATE as usize..3 * RATE as usize];
    let l = [A_HZ, B_HZ, C_HZ, D_HZ].map(|hz| goertzel(span, hz));
    let (a, b, c, d) = (0, 1, 2, 3);
    check("webrtc rtc_a", 1, l, &[b, c], &[a, d]);
}

/// #1070 review: WHEP outputs and WHIP lanes are served before the engine
/// starts. An output that will have a return pump advertises its audio from
/// registration: a WHEP offer and a WHIP push offer made after the build,
/// before `drive_streaming`, carry live audio. Without program audio the
/// same `exclude` output can have no pump: inactive / no `m=audio`.
#[cfg(feature = "webrtc-native")]
#[test]
fn a_return_output_advertises_audio_from_registration_before_the_engine_starts() {
    let mut text = config();
    text.push_str(
        "[[outputs]]\nid = \"rtc_a\"\nkind = \"webrtc\"\nlabel = \"rtc a\"\ncodec = \"h264\"\n\
         [outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\"]\n\
         [[outputs]]\nid = \"push_a\"\nkind = \"whip_push\"\nlabel = \"push a\"\n\
         url = \"https://[2001:db8::15]:8443/whip/a\"\n\
         [outputs.audio]\nmode = \"program\"\nexclude = [\"phone_a\"]\n\
         [[outputs]]\nid = \"rtc_plain\"\nkind = \"webrtc\"\nlabel = \"rtc plain\"\ncodec = \"h264\"\n",
    );
    let config = MultiviewConfig::load_from_toml(&text).unwrap();
    let answer_audio = |pipeline: &Pipeline| {
        let registry = pipeline.egress_registry();
        let (endpoint, whep) = multiview_webrtc::transport::WhepServeEndpoint::bind(
            multiview_webrtc::config::EndpointConfig {
                udp_port: 0,
                advertised_addresses: vec!["2001:db8::1".parse().unwrap()],
                ..multiview_webrtc::config::EndpointConfig::default()
            },
        )
        .unwrap();
        let mut out = BTreeMap::new();
        for (id, entry) in registry.entries() {
            let audio = match &entry.policy {
                crate::webrtc_outputs::OutputPolicy::Whep { .. } => {
                    whep.register_output(&id, 8, entry.feed.clone());
                    let sdp = whep
                        .negotiate(&id, &viewer_offer(), whep.produces_audio(&id))
                        .unwrap()
                        .answer_sdp;
                    let section = &sdp[sdp.find("m=audio").unwrap()..];
                    if section.contains("a=sendonly") {
                        "sendonly"
                    } else {
                        "inactive"
                    }
                }
                crate::webrtc_outputs::OutputPolicy::WhipPush { .. } => {
                    let lane = multiview_webrtc::transport::PushLane::new(
                        multiview_webrtc::transport::WhipPushSpec {
                            feed: entry.feed.clone(),
                            host_candidates: vec!["[2001:db8::1]:8189".parse().unwrap()],
                            tcp_candidates: Vec::new(),
                        },
                        crate::webrtc_outputs::build_push_signaller(
                            "https://[2001:db8::15]:8443/whip/a".into(),
                            None,
                        )
                        .unwrap(),
                    );
                    if lane.offer().unwrap().sdp.contains("m=audio") {
                        "m=audio"
                    } else {
                        "no audio"
                    }
                }
            };
            out.insert(id, audio);
        }
        drop(endpoint);
        out
    };
    // Program audio on (as `--program-audio` does before the run).
    let mut pipeline = Pipeline::build(&config).unwrap();
    pipeline.enable_program_audio();
    let got = answer_audio(&pipeline);
    assert_eq!(got["rtc_a"], "sendonly", "{got:?}");
    assert_eq!(got["push_a"], "m=audio", "{got:?}");
    assert_eq!(got["rtc_plain"], "inactive", "{got:?}");
    // No program audio: no pump can start, so nothing advertises audio.
    let pipeline = Pipeline::build(&config).unwrap();
    let got = answer_audio(&pipeline);
    assert_eq!(got["rtc_a"], "inactive", "{got:?}");
    assert_eq!(got["push_a"], "no audio", "{got:?}");
}
