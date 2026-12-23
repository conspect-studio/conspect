//! DVB subtitles carried inside a **live network stream** are drawn on the tile,
//! and stay right when the stream reconnects with other tracks (#1039). Features
//! `ffmpeg` + `overlay`.
//!
//! A local TCP server plays an MPEG-TS clip in real time to each connection and
//! then closes it, so the engine reconnects:
//!
//! 1. a subtitle track,
//! 2. no subtitle track: the first connection's caption must not come back,
//! 3. a subtitle track on another PID, with timestamps that start far from zero.
#![cfg(all(feature = "ffmpeg", feature = "overlay"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Write as _;
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use multiview_cli::pipeline::Pipeline;
use multiview_config::MultiviewConfig;

/// How long each clip lasts.
const CLIP: Duration = Duration::from_secs(5);

fn ffmpeg(args: &[&str]) {
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .status()
        .expect("spawn ffmpeg");
    assert!(status.success(), "ffmpeg {args:?}");
}

/// Send one clip to each connection in turn, evenly over [`CLIP`], then close it.
///
/// Paced here and not by `ffmpeg -re`: 8.0.1, which CI runners have, counts a
/// subtitle stream with no packets yet as being at time zero, and then waits
/// until the clock reaches its first packet, hours away in the third clip.
fn serve(listener: TcpListener, clips: Vec<String>) {
    std::thread::spawn(move || {
        for clip in clips {
            let bytes = std::fs::read(clip).expect("read clip");
            let (mut socket, _) = listener.accept().expect("accept");
            let start = Instant::now();
            for (index, slice) in bytes.chunks(bytes.len().div_ceil(100)).enumerate() {
                let due = CLIP / 100 * u32::try_from(index).expect("100 slices");
                std::thread::sleep(due.saturating_sub(start.elapsed()));
                // The engine may leave first; that ends this connection too.
                if socket.write_all(slice).is_err() {
                    break;
                }
            }
        }
    });
}

fn config_text(port: u16, playlist: &Path) -> String {
    format!(
        r##"
schema_version = 1

[canvas]
width = 320
height = 240
fps = "25/1"
pixel_format = "nv12"
background = "#101014"
[canvas.color]
profile = "sdr-bt709-limited"

[layout]
kind = "grid"
columns = ["1fr"]
rows = ["1fr"]
areas = ["a"]

[[sources]]
id = "live_captions"
kind = "ts"
url = "tcp://[::1]:{port}"
[sources.captions]
mode = "auto"

[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "live_captions"

[[outputs]]
kind = "hls"
path = "{playlist}"
codec = "mpeg2video"
segment_ms = 1000
"##,
        playlist = playlist.display(),
    )
}

/// Average luma of the caption band for every frame of `path`.
fn caption_band(path: &Path) -> Vec<f64> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args([
            "-vf",
            "crop=180:40:70:165,signalstats,metadata=print:file=-",
        ])
        .args(["-an", "-f", "null", "-"])
        .output()
        .expect("spawn ffmpeg signalstats");
    assert!(
        out.status.success(),
        "ffmpeg could not measure the picture (it needs signalstats and metadata): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split("signalstats.YAVG=").nth(1)?.trim().parse().ok())
        .collect()
}

#[tokio::test]
async fn captions_in_a_live_stream_survive_reconnects_and_track_changes() {
    // 48 s @ 25 fps. The third caption shows at about 26 s on the development host.
    const TICKS: u64 = 1_200;

    let dir = tempfile::tempdir().expect("tempdir");
    let path = |name: &str| dir.path().join(name).display().to_string();
    let (whole, first, plain, moved) = (path("whole.ts"), path("1.ts"), path("2.ts"), path("3.ts"));
    multiview_ffmpeg::test_fixtures::generate_dvbsub_ts(Path::new(&whole)).expect("fixture");
    ffmpeg(&["-i", &whole, "-map", "0", "-c", "copy", "-t", "5", &first]);
    ffmpeg(&["-i", &whole, "-map", "0:v", "-c", "copy", "-t", "5", &plain]);
    ffmpeg(&[
        "-i",
        &whole,
        "-map",
        "0:s",
        "-map",
        "0:v",
        "-c",
        "copy",
        "-t",
        "5",
        "-streamid",
        "0:777",
        "-output_ts_offset",
        "40000",
        &moved,
    ]);

    let listener = TcpListener::bind("[::1]:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    serve(listener, vec![first, plain, moved]);

    let playlist = dir.path().join("out/index.m3u8");
    let config = MultiviewConfig::load_from_toml(&config_text(port, &playlist)).expect("config");
    config.validate().expect("valid");
    let mut pipeline = Pipeline::build(&config).expect("pipeline");
    let report = pipeline.run_for(TICKS).await.expect("run");
    assert_eq!(report.frames, TICKS);

    let band = caption_band(&dir.path().join("out/program.ts"));
    let mut shown: Vec<(bool, usize)> = Vec::new();
    for bright in band.iter().map(|luma| *luma > 120.0) {
        match shown.last_mut() {
            Some((last, frames)) if *last == bright => *frames += 1,
            _ => shown.push((bright, 1)),
        }
    }
    // The second connection plays for 5 s and has no captions. Each connection's
    // timeline restarts, so a cue left from the first would show on it, and a cue
    // from the third could show on its last picture while that is still held.
    // Either would add a stretch to this list.
    let [(false, _), (true, _), (false, between), (true, _)] = shown.as_slice() else {
        panic!("expected exactly two captions; (caption shown, frames): {shown:?}");
    };
    assert!(
        *between > 125,
        "no caption during the second connection; (caption shown, frames): {shown:?}"
    );
}
