//! `MoQ` ingest into programme OUTPUT: pixels and tone after the compositor
//! and the program-audio mix, decoded from the on-disk `program.ts`.
//!
//! The production `Pipeline` (config with a `kind = "moq"` source) runs under
//! its realtime pacer while a publisher feeds its `IngestHub` through the
//! transport-free claim seam (the QUIC leg is proven separately in
//! `multiview-control/tests/moq_ingest.rs`). The publisher connects LATE (well
//! after the bus started reading), the case a phone in a show always hits.
//! Needs the `ffmpeg` CLI with libx264 for the fixture. Without it the test
//! skips loudly, unless `CONSPECT_REQUIRE_FFMPEG_CLI=1` (set by the CI job
//! that owns it), which makes a missing encoder a failure.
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
use std::time::{Duration, Instant, SystemTime};

use multiview_cli::pipeline::Pipeline;
use multiview_config::MultiviewConfig;
use multiview_moq::ingest::{
    AudioCodec, AudioTrack, Grants, IngestHub, IngestUnit, LeaseRequest, Tracks, UnitKind,
    VideoTrack,
};

const FPS: u64 = 25;
const TICKS: u64 = 10 * FPS;
/// The publisher connects this long after the engine starts.
const LATE: Duration = Duration::from_secs(3);
/// Then publishes for this long.
const PUBLISH: Duration = Duration::from_secs(5);

/// A missing fixture tool: a failure where the tool is required, else a
/// loud skip.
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

/// Annex-B access units split at AUD NALs (the fixture carries `aud=1`).
fn access_units(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 4 < stream.len() {
        if stream[i..i + 4] == [0, 0, 0, 1] && stream[i + 4] & 0x1f == 9 {
            starts.push(i);
        }
        i += 1;
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &s)| stream[s..starts.get(n + 1).copied().unwrap_or(stream.len())].to_vec())
        .collect()
}

/// Raw AAC frames from an ADTS stream (headers stripped).
fn adts_frames(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 7 <= stream.len() {
        let len = (usize::from(stream[i + 3] & 3) << 11)
            | (usize::from(stream[i + 4]) << 3)
            | usize::from(stream[i + 5] >> 5);
        let header = if stream[i + 1] & 1 == 0 { 9 } else { 7 };
        if len < header || i + len > stream.len() {
            break;
        }
        out.push(stream[i + header..i + len].to_vec());
        i += len;
    }
    out
}

struct Fixture {
    video: Vec<Vec<u8>>,
    audio: Vec<Vec<u8>>,
}

/// A white picture (Y 235) at 640x360/25 and a 1 kHz AAC-LC 48 kHz stereo
/// tone, as elementary streams.
fn fixture(dir: &Path, seconds: u64) -> Option<Fixture> {
    let h264 = dir.join("v.h264");
    let aac = dir.join("a.aac");
    let frames = (seconds * FPS).to_string();
    let ok = ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=white:s=640x360:r=25",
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
    ]) && ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &format!("sine=frequency=1000:sample_rate=48000:duration={seconds}"),
        "-ac",
        "2",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-f",
        "adts",
        aac.to_str().unwrap(),
    ]);
    ok.then(|| Fixture {
        video: access_units(&std::fs::read(h264).unwrap()),
        audio: adts_frames(&std::fs::read(aac).unwrap()),
    })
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
id = "phone"
kind = "moq"
token = "test-token-0123456789abcdef0123456789"

[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "phone"

[[outputs]]
kind = "hls"
path = "{playlist}"
codec = "mpeg2video"
segment_ms = 1000
"##,
        playlist = playlist.display(),
    )
}

/// Publish the fixture in real time: video at 25 fps, audio at 1024/48000 s
/// per frame, both on the publisher's own µs clock starting at 0.
fn publish(hub: &IngestHub, fixture: &Fixture, duration: Duration) {
    let lease = hub
        .issue(
            "phone",
            LeaseRequest {
                identity: "phone-installation".into(),
                grants: Grants {
                    camera: true,
                    mic: true,
                },
                expires_at: SystemTime::now() + Duration::from_secs(600),
                grant_id: None,
            },
        )
        .unwrap();
    let claim = hub
        .claim("phone", Some(&format!("ticket={}", lease.ticket)))
        .unwrap();
    claim.publish_tracks(
        hub,
        Tracks {
            video: Some(VideoTrack {
                name: "video".into(),
                inline: true,
                description: None,
                coded: Some((640, 360)),
                quarter_turns: 0,
                flip: false,
            }),
            audio: Some(AudioTrack {
                name: "audio".into(),
                // AAC-LC, 48 kHz (index 3), stereo.
                codec: AudioCodec::Aac {
                    asc: bytes::Bytes::from_static(&[0x11, 0x90]),
                },
                sample_rate: 48_000,
                channels: 2,
            }),
        },
    );
    let start = Instant::now();
    let (mut v, mut a) = (0usize, 0usize);
    while start.elapsed() < duration {
        let now_us = start.elapsed().as_micros() as u64;
        while v < fixture.video.len() && (v as u64) * 40_000 <= now_us {
            let au = &fixture.video[v];
            let _ = claim.ring().try_push(IngestUnit {
                kind: UnitKind::Video,
                keyframe: multiview_moq::ingest::au_is_idr(au, true),
                data: bytes::Bytes::from(au.clone()),
                pts_us: v as u64 * 40_000,
                discontinuity: v == 0,
            });
            v += 1;
        }
        while a < fixture.audio.len() && (a as u64) * 1_024_000_000 / 48_000 <= now_us {
            let _ = claim.ring().try_push(IngestUnit {
                kind: UnitKind::Audio,
                keyframe: false,
                data: bytes::Bytes::from(fixture.audio[a].clone()),
                pts_us: (a as u64) * 1_024_000_000 / 48_000,
                discontinuity: a == 0,
            });
            a += 1;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    claim.ring().close();
    drop(claim);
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

/// A phone that connects 3 s after the engine started shows its picture AND
/// its tone in the programme output, and the tone is not late by the whole
/// buffer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_late_phone_reaches_programme_pixels_and_tone() {
    if !tool("ffmpeg") {
        missing("ffmpeg CLI unavailable");
        return;
    }
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let Some(fixture) = fixture(dir.path(), PUBLISH.as_secs() + 1) else {
        missing("ffmpeg cannot encode the H.264/AAC fixture (libx264?)");
        return;
    };
    let playlist = dir.path().join("out/index.m3u8");
    let config = MultiviewConfig::load_from_toml(&config_text(&playlist)).expect("config");
    config.validate().expect("config validates");
    let mut pipeline = Pipeline::build(&config).expect("pipeline");
    pipeline.enable_program_audio();
    let hub = pipeline.moq_ingest();
    let publisher = std::thread::spawn(move || {
        std::thread::sleep(LATE);
        publish(&hub, &fixture, PUBLISH);
    });
    let report = pipeline.run_for(TICKS).await.expect("bounded run");
    publisher.join().unwrap();
    assert_eq!(report.frames, TICKS, "N ticks, N frames (invariant #1)");
    assert!(!report.faltered, "the publisher never falters the output");

    let ts = dir.path().join("out/program.ts");
    if let Ok(keep) = std::env::var("MOQ_E2E_KEEP") {
        std::fs::copy(&ts, keep).unwrap();
    }
    let luma = program_centre_luma(&ts);
    let pcm = program_audio(&ts);
    let second = |s: f64| {
        let at = (s * 48_000.0) as usize;
        &pcm[at.min(pcm.len())..(at + 48_000).min(pcm.len())]
    };
    let frame_at = |s: f64| luma.get((s * FPS as f64) as usize).copied().unwrap_or(0.0);

    // The engine's first tick lands some time after the publisher thread
    // starts (pipeline start-up), so the timeline is measured from the first
    // programme frame showing the picture.
    let first_picture = luma
        .iter()
        .position(|&y| y > 200.0)
        .expect("picture appears") as f64
        / FPS as f64;
    // Late: the bus had read at least a second before the phone connected
    // (a session anchored at store frame 0 is never heard).
    assert!(
        first_picture >= 1.0,
        "the phone connected late: {first_picture:.2} s"
    );
    let before = first_picture - 1.0;
    assert!(
        frame_at(before) < 100.0,
        "no picture before connect: {}",
        frame_at(before)
    );
    assert!(
        rms(second(before - 0.5)) < 0.01,
        "silence before connect: {}",
        rms(second(before - 0.5))
    );

    // While it publishes: white picture and a 1 kHz tone.
    for s in [first_picture + 1.0, first_picture + 2.5] {
        assert!(
            frame_at(s) > 200.0,
            "programme picture at {s} s: luma {}",
            frame_at(s)
        );
        let audio = second(s);
        assert!(
            rms(audio) > 0.05,
            "programme tone at {s} s: rms {}",
            rms(audio)
        );
        let hz = zero_crossing_hz(audio);
        assert!(
            (hz - 1000.0).abs() < 30.0,
            "programme tone frequency at {s} s: {hz} Hz"
        );
    }

    // A/V offset: the first programme frame with the picture versus the first
    // audio with the tone, either way at most one frame plus 20 ms, whatever
    // the bus cursor was at connect: the picture waits the same lead the
    // sound is placed ahead of the bus.
    let first_tone = pcm
        .chunks(480)
        .position(|c| rms(c) > 0.05)
        .expect("tone appears") as f64
        * 0.01;
    eprintln!("first picture {first_picture:.3} s, first tone {first_tone:.3} s");
    assert!(
        (first_tone - first_picture).abs() <= 0.04 + 0.02,
        "A/V offset at connect: picture {first_picture:.3} s, tone {first_tone:.3} s"
    );
}
