//! WHIP (`webrtc`) ingest into programme OUTPUT: picture against sound.
//!
//! A WHIP publisher is fed through the production rendezvous (the
//! `WhipRegistry` the control plane writes to) with real RTP: H.264 as
//! STAP-A and an Opus 1 kHz tone, in real time. The programme `program.ts`
//! is decoded and the first frame with the picture is compared with the
//! first tone. Both a publisher present at engine start and one that joins
//! late are measured.
//!
//! Needs the `ffmpeg` CLI with libx264 for the fixture (skips loudly, or
//! fails under `CONSPECT_REQUIRE_FFMPEG_CLI=1`).
#![cfg(feature = "webrtc-native")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::as_conversions,
    clippy::print_stderr
)]

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use multiview_cli::pipeline::Pipeline;
use multiview_cli::webrtc_ingest::{WhipPublisher, WhipRegistry};
use multiview_config::MultiviewConfig;
use multiview_webrtc::transport::{ReceivedRtp, RtpRing};

const FPS: u64 = 25;
const PUBLISH: Duration = Duration::from_secs(5);
const VIDEO_PT: u8 = 96;
const AUDIO_PT: u8 = 111;

fn missing(what: &str) {
    assert!(
        std::env::var("CONSPECT_REQUIRE_FFMPEG_CLI").as_deref() != Ok("1"),
        "{what}, and CONSPECT_REQUIRE_FFMPEG_CLI=1 requires it"
    );
    eprintln!("SKIPPED: {what}");
}

fn tool(name: &str) -> bool {
    Command::new(name)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ffmpeg(args: &[&str]) -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .status()
        .is_ok_and(|s| s.success())
}

/// The fixture's H.264 access units, each as the NALs (no start codes, AUD
/// dropped) of one STAP-A payload.
/// Black for `onset` seconds, then white.
fn stap_a_units(dir: &Path, seconds: u64, onset: u64) -> Option<Vec<Vec<u8>>> {
    let h264 = dir.join("v.h264");
    let frames = (seconds * FPS).to_string();
    let ok = ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &format!(
            "color=c=black:s=640x360:r=25,\
             drawbox=c=white:t=fill:enable='gte(t,{onset})'"
        ),
        "-frames:v",
        &frames,
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-x264-params",
        "aud=1:keyint=25:bframes=0:repeat-headers=1",
        "-f",
        "h264",
        h264.to_str().unwrap(),
    ]);
    if !ok {
        return None;
    }
    let stream = std::fs::read(h264).unwrap();
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 < stream.len() {
        if stream[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut units: Vec<Vec<u8>> = Vec::new();
    for (n, &s) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(stream.len(), |next| next - 3);
        while end > s && stream[end - 1] == 0 {
            end -= 1;
        }
        let nal = &stream[s..end];
        if nal.first().map(|b| b & 0x1f) == Some(9) {
            units.push(vec![0x78]); // STAP-A header, NRI 3
            continue;
        }
        let unit = units.last_mut().expect("AUD first");
        unit.extend_from_slice(&u16::try_from(nal.len()).unwrap().to_be_bytes());
        unit.extend_from_slice(nal);
    }
    Some(units)
}

/// Silence for `onset` seconds, then a 1 kHz stereo tone, as 20 ms Opus
/// packets.
fn opus_tone(seconds: u64, onset: u64) -> Vec<Vec<u8>> {
    let mut encoder =
        multiview_ffmpeg::OpusEncoder::new(multiview_ffmpeg::PROGRAM_OPUS_BIT_RATE).unwrap();
    let samples: Vec<f32> = (0..seconds * 48_000)
        .flat_map(|n| {
            let on = if n >= onset * 48_000 { 0.5 } else { 0.0 };
            let v = (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / 48_000.0).sin() * on;
            [v, v]
        })
        .collect();
    let mut packets = Vec::new();
    for chunk in samples.chunks(960 * 2) {
        encoder.push_interleaved_f32(chunk).unwrap();
        while let Some(p) = encoder.receive_packet().unwrap() {
            packets.push(p.payload().unwrap().to_vec());
        }
    }
    packets
}

/// Where the tone of `packets` starts (s) when decoded alone, by the same
/// rule as the programme measurement: the fixture's own onset (encoder
/// delay, pre-roll), to be subtracted from the measured A/V.
fn fixture_tone_onset_s(packets: &[Vec<u8>]) -> f64 {
    let mut decoder = multiview_ffmpeg::OpusDecoder::new(multiview_core::time::Rational::new(
        1,
        i64::from(multiview_ffmpeg::OPUS_SAMPLE_RATE),
    ))
    .unwrap();
    let mut mono = Vec::new();
    for packet in packets {
        decoder.push(packet, None).unwrap();
        while let Some(block) = decoder.receive_block().unwrap() {
            let channels = usize::from(block.channels.max(1));
            mono.extend(block.interleaved.chunks(channels).map(|c| c[0]));
        }
    }
    mono.chunks(480)
        .position(|c| rms(c) > 0.05)
        .expect("fixture tone") as f64
        * 0.01
}

fn config_text(playlist: &Path) -> String {
    format!(
        r##"
schema_version = 1

[canvas]
width = 640
height = 360
fps = "25/1"
pixel_format = "nv12"
background = "#000000"
[canvas.color]
profile = "sdr-bt709-limited"

[layout]
kind = "grid"
columns = ["1fr"]
rows = ["1fr"]
areas = ["a"]

[[sources]]
id = "cam"
kind = "webrtc"
token = "whip-token-0123456789abcdef"
audio = true

[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "cam"

[[outputs]]
kind = "hls"
path = "{playlist}"
codec = "mpeg2video"
segment_ms = 1000
"##,
        playlist = playlist.display(),
    )
}

/// Publish in real time on the sender's RTP clocks (90 kHz video, 48 kHz
/// Opus), both starting at an arbitrary offset like a real sender.
fn publish(registry: &WhipRegistry, video: &[Vec<u8>], audio: &[Vec<u8>], duration: Duration) {
    let ring = RtpRing::new();
    registry.publish(
        "cam",
        WhipPublisher {
            ring: ring.clone(),
            video_payload_type: Some(VIDEO_PT),
            audio_payload_type: Some(AUDIO_PT),
        },
    );
    let (v_base, a_base) = (0x1234_5678u32, 0x0abc_def0u32);
    let start = Instant::now();
    let (mut v, mut a) = (0usize, 0usize);
    while start.elapsed() < duration {
        let now_us = start.elapsed().as_micros() as u64;
        while v < video.len() && (v as u64) * 40_000 <= now_us {
            ring.push(ReceivedRtp {
                payload_type: VIDEO_PT,
                sequence: v as u16,
                timestamp: v_base.wrapping_add((v as u32) * 3_600),
                marker: true,
                ssrc: 0x1111,
                payload: video[v].clone(),
                received: None,
            });
            v += 1;
        }
        while a < audio.len() && (a as u64) * 20_000 <= now_us {
            ring.push(ReceivedRtp {
                payload_type: AUDIO_PT,
                sequence: a as u16,
                timestamp: a_base.wrapping_add((a as u32) * 960),
                marker: false,
                ssrc: 0x2222,
                payload: audio[a].clone(),
                received: None,
            });
            a += 1;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    ring.close();
}

/// Program audio decoded to mono f32 at 48 kHz.
fn program_audio(ts: &Path) -> Vec<f32> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(ts)
        .args([
            "-map", "a:0", "-f", "f32le", "-ac", "1", "-ar", "48000", "pipe:1",
        ])
        .output()
        .expect("decode program audio");
    assert!(out.status.success(), "decode program audio");
    out.stdout
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

/// Mean luma of each program frame's centre 64x64 (gray8 decode).
fn program_centre_luma(ts: &Path) -> Vec<f64> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(ts)
        .args([
            "-map",
            "v:0",
            "-vf",
            "crop=64:64:288:148",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "gray",
            "pipe:1",
        ])
        .output()
        .expect("decode program video");
    assert!(out.status.success(), "decode program video");
    out.stdout
        .chunks_exact(64 * 64)
        .map(|f| f.iter().map(|&y| f64::from(y)).sum::<f64>() / (64.0 * 64.0))
        .collect()
}

fn rms(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / samples.len() as f64).sqrt()
}

fn zero_crossing_hz(samples: &[f32]) -> f64 {
    let crossings = samples
        .windows(2)
        .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
        .count();
    crossings as f64 / (2.0 * samples.len() as f64 / 48_000.0)
}

/// Runs the engine for `ticks`; the publisher starts `late` after the run
/// starts. Returns (first picture s, first tone s), programme time.
async fn measure(late: Duration, onset: u64, ticks: u64) -> Option<(f64, f64, f64)> {
    if !tool("ffmpeg") {
        missing("ffmpeg CLI unavailable");
        return None;
    }
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let Some(video) = stap_a_units(dir.path(), PUBLISH.as_secs() + 1, onset) else {
        missing("ffmpeg cannot encode the H.264 fixture (libx264?)");
        return None;
    };
    let audio = opus_tone(PUBLISH.as_secs() + 1, onset);
    let audio_fixture = audio.clone();
    let playlist = dir.path().join("out/index.m3u8");
    let config = MultiviewConfig::load_from_toml(&config_text(&playlist)).expect("config");
    config.validate().expect("config validates");
    let mut pipeline = Pipeline::build(&config).expect("pipeline");
    pipeline.enable_program_audio();
    let registry = pipeline.webrtc_registry();
    let publisher = std::thread::spawn(move || {
        std::thread::sleep(late);
        publish(&registry, &video, &audio, PUBLISH);
    });
    let report = pipeline.run_for(ticks).await.expect("bounded run");
    publisher.join().unwrap();
    assert_eq!(report.frames, ticks, "N ticks, N frames (invariant #1)");
    let ts = dir.path().join("out/program.ts");
    let luma = program_centre_luma(&ts);
    let pcm = program_audio(&ts);
    let first_picture = luma
        .iter()
        .position(|&y| y > 200.0)
        .expect("picture appears") as f64
        / FPS as f64;
    let first_tone = pcm
        .chunks(480)
        .position(|c| rms(c) > 0.05)
        .expect("tone appears") as f64
        * 0.01;
    // While it publishes the tone is the tone.
    let at = ((first_picture + 1.0) * 48_000.0) as usize;
    let second = &pcm[at.min(pcm.len())..(at + 48_000).min(pcm.len())];
    assert!(rms(second) > 0.05, "programme tone: rms {}", rms(second));
    assert!(
        (zero_crossing_hz(second) - 1000.0).abs() < 30.0,
        "programme tone frequency {}",
        zero_crossing_hz(second)
    );
    // The fixture's own sound edge against its picture edge (the picture
    // turns white at exactly `onset` s, the first frame at sender time 0).
    let own = fixture_tone_onset_s(&audio_fixture) - onset as f64;
    Some((first_picture, first_tone, own))
}

/// A WHIP publisher present at engine start, and one joining 3 s late:
/// picture and sound meet within one frame + 20 ms either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_whip_publishers_picture_meets_its_sound() {
    // At start: connected as the engine comes up (0.5 s) and in steady
    // state when the content turns from black/silent to white/tone 2 s
    // later, so the measurement is the running offset, not the connect.
    for (label, late, onset, ticks) in [
        ("at start", Duration::from_millis(500), 2, 8 * FPS),
        ("late", Duration::from_secs(3), 0, 10 * FPS),
    ] {
        let Some((picture, tone, own)) = measure(late, onset, ticks).await else {
            return;
        };
        eprintln!(
            "WHIP {label}: first picture {picture:.3} s, first tone {tone:.3} s, offset {:+.0} ms; placement {:+.0} ms (fixture's own edge {:+.0} ms)",
            (tone - picture) * 1000.0,
            (tone - picture - own) * 1000.0,
            own * 1000.0
        );
        assert!(
            (tone - picture).abs() <= 0.04 + 0.02,
            "WHIP {label}: A/V offset: picture {picture:.3} s, tone {tone:.3} s"
        );
    }
}
