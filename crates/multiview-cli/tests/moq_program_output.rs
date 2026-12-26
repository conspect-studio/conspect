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

/// The tone's own edge (ms after `mark_us`) in the spliced fixture audio
/// alone, decoded with each AAC frame at its sender time: the AAC frame and
/// its overlap smear the cut, so a perfect chain measures this, not 0.
fn fixture_sound_edge_ms(dir: &Path, mark_us: u64) -> f64 {
    let raw = |tone: bool| {
        let stream = std::fs::read(dir.join(format!("a-{tone}.aac"))).unwrap();
        let mut out = Vec::new();
        let mut i = 0;
        while i + 7 <= stream.len() {
            let len = (usize::from(stream[i + 3] & 3) << 11)
                | (usize::from(stream[i + 4]) << 3)
                | usize::from(stream[i + 5] >> 5);
            if len < 7 || i + len > stream.len() {
                break;
            }
            out.push(stream[i..i + len].to_vec());
            i += len;
        }
        out
    };
    let (tone, silent) = (raw(true), raw(false));
    let spliced: Vec<u8> = (0..tone.len().min(silent.len()))
        .flat_map(|a| {
            let pts = (a as u64) * 1_024_000_000 / 48_000;
            if pts >= mark_us {
                silent[a].clone()
            } else {
                tone[a].clone()
            }
        })
        .collect();
    let path = dir.join("spliced.aac");
    std::fs::write(&path, spliced).unwrap();
    let pcm = program_audio(&path);
    let last = pcm.iter().rposition(|s| s.abs() > 0.05).expect("tone") + 1;
    last as f64 / 48.0 - mark_us as f64 / 1000.0
}

struct Fixture {
    video: Vec<Vec<u8>>,
    audio: Vec<Vec<u8>>,
}

/// A white picture (Y 235) at 640x360/25 and a 1 kHz AAC-LC 48 kHz stereo
/// tone, as elementary streams.
fn fixture(dir: &Path, seconds: u64) -> Option<Fixture> {
    fixture_of(dir, seconds, "white", true)
}

/// A `colour` picture and a 1 kHz tone (`tone`) or silence, as elementary
/// streams with the same encoder settings (so streams can be spliced at an
/// IDR).
fn fixture_of(dir: &Path, seconds: u64, colour: &str, tone: bool) -> Option<Fixture> {
    let h264 = dir.join(format!("v-{colour}.h264"));
    let aac = dir.join(format!("a-{tone}.aac"));
    let frames = (seconds * FPS).to_string();
    let colour_src = format!("color=c={colour}:s=640x360:r=25");
    let amp = if tone { "1" } else { "0" };
    let ok = ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &colour_src,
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
        "-af",
        &format!("volume={amp}"),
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

/// A stream's `start_time` (s) in the programme TS: the PTS its first
/// decoded sample or frame belongs to.
fn stream_start(ts: &Path, stream: &str) -> f64 {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", stream, "-show_entries"])
        .args(["stream=start_time", "-of", "csv=p=0"])
        .arg(ts)
        .output()
        .expect("ffprobe");
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find_map(|l| l.trim().trim_end_matches(',').parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "start_time of {stream}: {text:?} {:?}",
                String::from_utf8_lossy(&out.stderr)
            )
        })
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

/// The real path: a moq-tokio publisher over QUIC/HTTP3 on `protocol` into
/// the front door, the hub, the decode loop and programme output. The
/// publisher stalls `stall` once (its writes are held, then the backlog is
/// written at once, as a phone's stack does when the radio returns). With
/// the source's lead at 250 ms, returns (heard dropout in ms, the A/V offset
/// in ms of an edge marked on both 1.5 s after the stall: sound minus
/// picture).
async fn real_path_stall(protocol: &'static str, stall: Duration) -> Measured {
    real_path(protocol, stall, false).await
}

/// [`real_path_stall`]; `early` dials before the programme starts (the
/// engine still building), as a phone left connected over a restart does.
/// One real-path run, measured (all in ms).
#[allow(clippy::struct_field_names)] // reason: every field is a duration in ms.
struct Measured {
    /// Silence heard between the first tone and the edge (ms).
    dropout_ms: f64,
    /// Raw A/V of the marked edge (ms, + = sound after picture).
    av_ms: f64,
    /// `av_ms` minus the fixture's own sound edge (ms).
    placed_ms: f64,
    /// The longest gap between two audio writes as the publisher sent them
    /// (ms): the stall as injected, not as nominal.
    sent_gap_ms: f64,
    /// The engine's audio cushion (the placer's own gauge) when the stall
    /// began (ms); for no stall, at the same sender time.
    cushion_ms: f64,
}

async fn real_path(protocol: &'static str, stall: Duration, early: bool) -> Measured {
    use multiview_h3::{EndpointParts, H3Endpoint, H3Limits, WtHandler};
    // Late enough that the cushion gauge (smoothed over 4 s) has settled
    // since the session joined.
    const STALL_AT: Duration = Duration::from_secs(6);
    // The black/silent edge (sender time; an IDR: keyint 25).
    // An early phone sends 5 s before the programme starts: its edge and
    // its stall come after that.
    let (mark_us, run, stall_at): (u64, Duration, Duration) = if early {
        (10_000_000, Duration::from_secs(12), Duration::from_secs(8))
    } else {
        (8_000_000, Duration::from_secs(9), STALL_AT)
    };
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let fixture = fixture(dir.path(), run.as_secs() + 1).expect("fixture");
    // From sender time MARK on, the picture is black and the sound silent:
    // one edge on both, whose programme times give the A/V offset.
    let after = fixture_of(dir.path(), run.as_secs() + 1, "black", false).expect("fixture");
    let playlist = dir.path().join("out/index.m3u8");
    let text = config_text(&playlist).replace(
        "token = \"test-token-0123456789abcdef0123456789\"",
        "token = \"test-token-0123456789abcdef0123456789\"\nlead_ms = 250",
    );
    let config = MultiviewConfig::load_from_toml(&text).expect("config");
    config.validate().expect("config validates");
    let mut pipeline = Pipeline::build(&config).expect("pipeline");
    pipeline.enable_program_audio();
    let hub = pipeline.moq_ingest();

    // The front door: a real HTTP/3 endpoint with the ingest handler.
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
    )
    .unwrap();
    let runtime =
        multiview_moq::provider::Runtime::external("https://localhost/moq".into(), protocol)
            .unwrap();
    let wt: std::sync::Arc<dyn WtHandler> = std::sync::Arc::new(
        multiview_control::moq_startup::MoqWt::new(runtime, None)
            .unwrap()
            .with_ingest(std::sync::Arc::clone(&hub), None),
    );
    let socket = std::net::UdpSocket::bind("[::1]:0").unwrap();
    let socket = noq::Runtime::wrap_udp_socket(&noq::TokioRuntime, socket).unwrap();
    let (_signal, watch) = tokio::sync::watch::channel(false);
    let endpoint = H3Endpoint::start(EndpointParts {
        socket,
        endpoint: noq::EndpointConfig::default(),
        incoming: (64, 4 * 1024 * 1024),
        tls: std::sync::Arc::new(tls),
        runtime: tokio::runtime::Handle::current(),
        site: std::sync::Arc::new(multiview_control::h3_site::H3Site::new(
            axum::Router::new(),
            watch,
        )),
        wt: Some(wt),
        limits: H3Limits::default(),
        peers: None,
        refuse_source: None,
        retry_above_handshakes: None,
        retry_counter: None,
    })
    .await
    .unwrap();
    let port = endpoint.local_addr().unwrap().port();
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
    let url = format!(
        "https://[::1]:{port}/moq/ingest/phone?ticket={}",
        lease.ticket
    );

    let running = dir.path().join("out/program.ts");
    let gauge_hub = std::sync::Arc::clone(&hub);
    let publisher = tokio::spawn(async move {
        // A phone joins a programme that is already running (the bus reads
        // its cursor): the lead is then measured from a moving cursor. A
        // phone that dials an engine still starting gets the lead plus the
        // start-up wait (drained at 500 ppm); not what this row measures.
        let waited = Instant::now();
        while !early && std::fs::metadata(&running).map_or(true, |m| m.len() == 0) {
            assert!(
                waited.elapsed() < Duration::from_secs(20),
                "programme starts"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if !early {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        eprintln!("publisher dials after {:?}", waited.elapsed());
        let origin = moq_tokio::origin::spawn();
        let producer = origin.create_broadcast("phone").unwrap();
        producer
            .announce(moq_net::origin::Route::default())
            .unwrap();
        let mut catalog = producer
            .create_track(
                "catalog.json",
                hang::catalog::Catalog::<()>::default_track_info(),
            )
            .unwrap();
        catalog
            .write_frame(
                moq_net::Timestamp::from_millis(0).unwrap(),
                bytes::Bytes::from_static(
                    br#"{"video":{"renditions":{"video":{"codec":"avc3.42c01e","codedWidth":640,"codedHeight":360,"framerate":25.0}}},"audio":{"renditions":{"audio":{"codec":"mp4a.40.2","sampleRate":48000,"numberOfChannels":2,"description":"1190"}}}}"#,
                ),
            )
            .unwrap();
        let video = producer
            .create_track(
                "video",
                hang::container::track_info(hang::catalog::PRIORITY.video),
            )
            .unwrap();
        let audio = producer
            .create_track(
                "audio",
                hang::container::track_info(hang::catalog::PRIORITY.audio),
            )
            .unwrap();
        let mut config = moq_tokio::connect::Config::default();
        config.tls.insecure = Some(true);
        config.bind = Some("[::1]:0".parse().unwrap());
        config.version = vec![protocol.parse().unwrap()];
        let client = config
            .init(moq_tokio::quic::Config::default())
            .unwrap()
            .with_publisher(origin.consume());
        let connection = client
            .with_reconnect(false)
            .connect(url.parse::<url::Url>().unwrap())
            .established()
            .await
            .expect("publisher connects");
        let frame = |pts: u64, payload: &[u8]| {
            let mut wire = bytes::BytesMut::new();
            hang::container::Frame {
                timestamp: hang::container::Timestamp::from_micros(pts).unwrap(),
                payload: bytes::Bytes::copy_from_slice(payload),
            }
            .encode(&mut wire)
            .unwrap();
            (moq_net::Timestamp::from_micros(pts).unwrap(), wire.freeze())
        };
        // One video group per second (keyint 25), audio one group per frame.
        let start = Instant::now();
        let (mut v, mut a) = (0usize, 0usize);
        let mut group: Option<moq_net::group::Producer> = None;
        let stall_from = stall_at;
        let stall_to = stall_at + stall;
        let mut last_audio_write: Option<Duration> = None;
        let mut sent_gap = Duration::ZERO;
        let mut cushion_ms: Option<u64> = None;
        while start.elapsed() < run {
            let now = start.elapsed();
            if now >= stall_from && cushion_ms.is_none() {
                // The cushion the engine holds as the radio goes.
                cushion_ms = gauge_hub
                    .live("phone")
                    .map(|(_, _, status)| status.counters().audio_buffered_ms);
            }
            if now >= stall_from && now < stall_to {
                // The radio is gone: nothing leaves the phone.
                tokio::time::sleep(Duration::from_millis(5)).await;
                continue;
            }
            let now_us = now.as_micros() as u64;
            while v < fixture.video.len() && (v as u64) * 40_000 <= now_us {
                let pts = v as u64 * 40_000;
                let au = if pts >= mark_us {
                    &after.video[v]
                } else {
                    &fixture.video[v]
                };
                if multiview_moq::ingest::au_is_idr(au, true) {
                    if let Some(mut g) = group.take() {
                        let (ts, wire) = frame(pts, &[]);
                        g.write_frame(ts, wire).unwrap();
                        g.finish().unwrap();
                    }
                    group = Some(video.append_group().unwrap());
                }
                if let Some(g) = group.as_mut() {
                    let (ts, wire) = frame(pts, au);
                    g.write_frame(ts, wire).unwrap();
                }
                v += 1;
            }
            while a < fixture.audio.len() && (a as u64) * 1_024_000_000 / 48_000 <= now_us {
                let pts = (a as u64) * 1_024_000_000 / 48_000;
                let mut g = audio.append_group().unwrap();
                let au = if pts >= mark_us {
                    &after.audio[a]
                } else {
                    &fixture.audio[a]
                };
                let (ts, wire) = frame(pts, au);
                g.write_frame(ts, wire).unwrap();
                g.finish().unwrap();
                let wall = start.elapsed();
                if let Some(prev) = last_audio_write {
                    sent_gap = sent_gap.max(wall.saturating_sub(prev));
                }
                last_audio_write = Some(wall);
                a += 1;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(connection);
        (
            sent_gap,
            cushion_ms.expect("the session was live when the stall began"),
        )
    });
    if early {
        // The phone is live and sending for 5 s before the engine's
        // programme starts (its decode loop and the bus idle meanwhile).
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    let run_started = Instant::now();
    let report = pipeline.run_for(24 * FPS).await.expect("bounded run");
    eprintln!("programme ran {:?}", run_started.elapsed());
    let (sent_gap, cushion_ms) = publisher.await.unwrap();
    if let Some(status) = hub.status("phone", &lease.lease_id) {
        eprintln!(
            "{protocol} stall {} ms: hub lead {} ms, audio_late_discarded {} ms, audio_reanchors {}, dropped_units {}",
            stall.as_millis(),
            status.lead_ms,
            status.audio_late_discarded_ms,
            status.audio_reanchors,
            status.dropped_units
        );
    }
    drop(endpoint);
    assert!(!report.faltered, "the publisher never falters the output");

    let ts = dir.path().join("out/program.ts");
    let pcm = program_audio(&ts);
    let luma = program_centre_luma(&ts);
    // Audio: 10 ms windows; the dropout is the silence between the first
    // tone and the marked edge (the last tone).
    let tone: Vec<bool> = pcm.chunks(480).map(|c| rms(c) > 0.05).collect();
    let first = tone.iter().position(|t| *t).expect("tone appears");
    let last = tone.iter().rposition(|t| *t).unwrap();
    let silent: Vec<usize> = (first..=last).filter(|i| !tone[*i]).collect();
    let dropout_ms = silent.len() as f64 * 10.0;
    // The marked edge: the first programme frame that is black after the
    // picture appeared, and the first silent 10 ms after the last tone.
    let lit = luma
        .iter()
        .position(|&y| y > 200.0)
        .expect("picture appears");
    let dark = lit
        + luma[lit..]
            .iter()
            .position(|&y| y < 100.0)
            .expect("picture edge");
    // On the programme's own timestamps: each stream from its start PTS.
    let (audio_start, video_start) = (stream_start(&ts, "a:0"), stream_start(&ts, "v:0"));
    let picture_edge_ms = video_start * 1000.0 + dark as f64 * 1000.0 / FPS as f64;
    // The exact sample where the tone stops (within its last 10 ms).
    let edge_sample = (last * 480..(last + 1) * 480)
        .rev()
        .find(|i| pcm[*i].abs() > 0.05)
        .map_or((last + 1) * 480, |i| i + 1);
    let sound_edge_ms = audio_start * 1000.0 + edge_sample as f64 / 48.0;
    eprintln!(
        "{protocol} stall {} ms: audio starts at {:.1} ms, video at {:.1} ms (PTS)",
        stall.as_millis(),
        audio_start * 1000.0,
        video_start * 1000.0
    );
    let av_ms = sound_edge_ms - picture_edge_ms;
    let content_ms = fixture_sound_edge_ms(dir.path(), mark_us);
    eprintln!(
        "{protocol} stall {} ms: placement A/V {:+.1} ms (fixture's own sound edge {content_ms:+.1} ms)",
        stall.as_millis(),
        av_ms - content_ms
    );
    eprintln!(
        "{protocol} stall {} ms, lead 250 ms: heard dropout {dropout_ms} ms; edge: picture {picture_edge_ms:.1} ms, sound {sound_edge_ms:.1} ms, A/V {av_ms:+.1} ms (+: sound after picture)",
        stall.as_millis()
    );
    let sent_gap_ms = sent_gap.as_secs_f64() * 1000.0;
    eprintln!(
        "{protocol} stall {} ms: sent gap {sent_gap_ms:.1} ms, cushion at the stall {cushion_ms} ms, heard dropout {dropout_ms} ms",
        stall.as_millis()
    );
    Measured {
        dropout_ms,
        av_ms,
        placed_ms: av_ms - content_ms,
        sent_gap_ms,
        cushion_ms: cushion_ms as f64,
    }
}

/// The cushion table's 250 and 500 ms rows through the real path, on both
/// wire versions: a stall costs what the cushion held at that moment could
/// not cover, the cushion stays within its bound, and the tone returns on
/// its timeline.
///
/// The heard dropout is the stall as sent minus the cushion held when it
/// began. A fixed 250 +- 60 ms for the 500 ms row assumed a fixed cushion;
/// the cushion varies inside its allowance (below), so both are measured:
/// the dropout against the measured gap and the engine's cushion gauge, and
/// the gauge against a fixed range.
///
/// Dropout tolerance 52.6 ms: the worst error of (gap - smoothed cushion)
/// over every phase of the 40 ms bus read and the 21.3 ms block, at leads of
/// 40/250/1000 ms and stalls of 250/500/1000 ms, is 42.6 ms
/// (multiview-audio `live_cushion::a_stall_costs_exactly_what_its_phases_predict`,
/// which holds the exact phase-derived value to 2.5 ms), plus this test's
/// 10 ms analysis window. The 250 ms row keeps its 40 ms bound (see the
/// test).
///
/// The cushion's range at a lead L: L .. L + 101.3 ms (block 21.3 ms + one
/// 40 ms bus read + one late tick). The stall starts 6 s after the session
/// joined, past the gauge's 4 s smoothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stall_through_the_real_path_costs_stall_minus_lead() {
    const LEAD_MS: f64 = 250.0;
    const CUSHION_ALLOWANCE_MS: f64 = 21.3 + 40.0 + 40.0;
    if !tool("ffmpeg") {
        missing("ffmpeg CLI unavailable");
        return;
    }
    for protocol in ["moq-transport-16", "moq-transport-18"] {
        let still = real_path_stall(protocol, Duration::ZERO).await;
        eprintln!("{protocol}: A/V with no stall {:+.1} ms", still.av_ms);
        let short = real_path_stall(protocol, Duration::from_millis(250)).await;
        let long = real_path_stall(protocol, Duration::from_millis(500)).await;
        for (row, run) in [(0, &still), (250, &short), (500, &long)] {
            assert!(
                (LEAD_MS..=LEAD_MS + CUSHION_ALLOWANCE_MS + 1.0).contains(&run.cushion_ms),
                "{protocol}: {row} ms stall: cushion {} ms outside {LEAD_MS}..{} ms",
                run.cushion_ms,
                LEAD_MS + CUSHION_ALLOWANCE_MS
            );
        }
        // The stall as injected must be a stall of that row (a loaded host
        // may stretch it a little; never shorten it).
        assert!(short.sent_gap_ms >= 250.0 && long.sent_gap_ms >= 500.0);
        for (row, run) in [(250, &short), (500, &long)] {
            // Heard: what the cushion held at the stall could not cover,
            // within the phase sweep's worst 42.6 ms and the 10 ms window.
            let expected = (run.sent_gap_ms - run.cushion_ms).max(0.0);
            assert!(
                (run.dropout_ms - expected).abs() <= 52.6,
                "{protocol}: {row} ms stall: {} ms heard, expected {expected:.0} ms (sent gap {:.0} ms - cushion {} ms)",
                run.dropout_ms,
                run.sent_gap_ms,
                run.cushion_ms
            );
        }
        // The 250 ms row, unchanged from before: a cushion of at least the
        // 250 ms lead covers it. Derived: gap - cushion <= sent gap - 250
        // (<= ~20 ms of scheduling), plus the sweep's 18.8 ms worst at this
        // lead and stall: under 40 ms.
        assert!(
            short.dropout_ms <= 40.0,
            "{protocol}: 250 ms stall under a 250 ms lead: {} ms heard",
            short.dropout_ms
        );
        let (still_placed, short_placed, long_placed) =
            (still.placed_ms, short.placed_ms, long.placed_ms);
        let av = long.av_ms;
        // Two bounds. The raw A/V of the measured edges keeps its 60 ms
        // bound (below). In addition, the placement A/V (the raw value minus
        // the fixture's own sound edge, which the AAC frame and overlap put
        // ~19 ms after the mark, measured by decoding the spliced fixture
        // alone) is bounded at half a 25 fps frame + 5 ms: the picture is on
        // the output tick nearest its sound.
        for (row, placed) in [(0, still_placed), (250, short_placed), (500, long_placed)] {
            assert!(
                placed.abs() <= 25.0,
                "{protocol}: {row} ms stall: placement A/V {placed:+.1} ms"
            );
        }
        // A/V after the stall within one frame + 20 ms.
        assert!(
            av.abs() <= 60.0,
            "{protocol}: A/V after the stall: {av:+} ms"
        );
    }
}

/// A phone that dials while the engine is still starting plays at its
/// configured lead from the programme's first ticks, not late by the
/// start-up wait (lead review point 1): its sound and picture meet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phone_dialled_before_the_programme_starts_plays_at_its_lead() {
    if !tool("ffmpeg") {
        missing("ffmpeg CLI unavailable");
        return;
    }
    let Measured {
        av_ms: av,
        placed_ms: placed,
        ..
    } = real_path("moq-transport-16", Duration::ZERO, true).await;
    assert!(av.abs() <= 60.0, "A/V of an early phone: {av:+.1} ms");
    // In addition to the raw 60 ms bound: the placement A/V (raw minus the
    // fixture's own sound edge), at half a 25 fps frame + 5 ms.
    assert!(
        placed.abs() <= 25.0,
        "placement A/V of an early phone: {placed:+.1} ms"
    );
}
