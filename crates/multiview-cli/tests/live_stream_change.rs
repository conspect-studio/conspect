//! A live stream that moves its picture to another stream part-way through, as
//! an ad break with its own PIDs and timestamps does (#734), keeps showing new
//! pictures. Feature `ffmpeg`.
#![cfg(feature = "ffmpeg")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::Write as _;
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use multiview_cli::pipeline::Pipeline;
use multiview_config::MultiviewConfig;

/// Seconds of each half: a dark picture, then a bright one on other PIDs.
const HALF: u32 = 12;

/// A transport stream of one flat colour whose streams start at PID `pid`.
fn clip(path: &Path, colour: &str, pid: &str, offset: &str) -> Vec<u8> {
    let status = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!(
            "color={colour}:size=160x120:rate=25:duration={HALF}"
        ))
        .args(["-c:v", "mpeg2video", "-b:v", "500k", "-minrate", "500k"])
        .args(["-maxrate", "500k", "-bufsize", "250k", "-g", "12"])
        .args(["-mpegts_start_pid", pid, "-output_ts_offset", offset])
        .args(["-f", "mpegts"])
        .arg(path)
        .status()
        .expect("spawn ffmpeg");
    assert!(status.success());
    std::fs::read(path).expect("read clip")
}

#[tokio::test]
async fn the_picture_follows_a_live_stream_onto_other_pids() {
    let dir = tempfile::tempdir().expect("tempdir");
    let halves = [
        clip(&dir.path().join("a.ts"), "black", "0x100", "7000"),
        clip(&dir.path().join("b.ts"), "white", "0x200", "40"),
    ];
    let listener = TcpListener::bind("[::1]:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    std::thread::spawn(move || {
        // One connection carries both halves; a later one gets the second half,
        // as a viewer who reconnects during the break would.
        for connection in 0.. {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let halves = halves.clone();
            std::thread::spawn(move || {
                let start = Instant::now();
                let halves = &halves[usize::from(connection > 0)..];
                for (index, bytes) in halves.iter().enumerate() {
                    for (n, slice) in bytes.chunks(bytes.len().div_ceil(240)).enumerate() {
                        let due = Duration::from_secs(u64::from(HALF))
                            * u32::try_from(index).unwrap()
                            + Duration::from_millis(50) * u32::try_from(n).unwrap();
                        std::thread::sleep(due.saturating_sub(start.elapsed()));
                        if socket.write_all(slice).is_err() {
                            return;
                        }
                    }
                }
            });
        }
    });

    let playlist = dir.path().join("out/index.m3u8");
    let config = format!(
        r##"
schema_version = 1
[canvas]
width = 160
height = 120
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
id = "stream_change"
kind = "ts"
url = "tcp://[::1]:{port}"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "stream_change"
[[outputs]]
kind = "hls"
path = "{}"
codec = "mpeg2video"
segment_ms = 1000
"##,
        playlist.display()
    );
    let config = MultiviewConfig::load_from_toml(&config).expect("config");
    let mut pipeline = Pipeline::build(&config).expect("pipeline");
    let report = pipeline.run_for(750).await.expect("run");
    assert_eq!(report.frames, 750);

    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(dir.path().join("out/program.ts"))
        .args(["-vf", "crop=80:40:40:20,signalstats,metadata=print:file=-"])
        .args(["-an", "-f", "null", "-"])
        .output()
        .expect("spawn ffmpeg signalstats");
    assert!(
        out.status.success(),
        "ffmpeg could not measure the picture (it needs signalstats and metadata): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let luma: Vec<f64> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split("signalstats.YAVG=").nth(1)?.trim().parse().ok())
        .collect();
    // Against the dark first half: labels drawn on the tile move both levels.
    let dark = luma.get(150).expect("a frame of the first half");
    let bright = luma.iter().filter(|at| **at > dark + 80.0).count();
    assert!(
        bright > 50,
        "the second half's picture was shown for only {bright} frames"
    );
}
