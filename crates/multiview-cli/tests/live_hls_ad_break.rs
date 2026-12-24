//! A live, encrypted HLS source with an ad break on other PIDs and an earlier
//! clock, as the production feed of #734 has: the picture follows into the break
//! and back without a reconnect, and the sound plays through. The break holds two
//! ads that start the same clock again. Feature `ffmpeg`.
//!
//! Three sources play it at once. One is read through the engine's own segment
//! fetcher. The second's playlist has a tag the fetcher does not take, so libav
//! reads the origin itself, as the production log of #734 shows. The break of the
//! third has another video codec, which its decoder cannot carry on with: that
//! one reconnects, at most twice at each end.
#![cfg(feature = "ffmpeg")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use multiview_cli::pipeline::Pipeline;
use multiview_config::MultiviewConfig;

const SEGMENT_S: u64 = 5;
/// Segments of the break; the programme is on either side.
const BREAK: std::ops::Range<u64> = 5..11;
const SEGMENTS: u64 = 18;
/// Segments of one ad.
const AD: u64 = 3;
/// Segments listed at once.
const WINDOW: u64 = 6;
const KEY: [u8; 16] = *b"multiview-test-k";

fn segment(path: &Path, n: u64, ad_codec: &str) -> Vec<u8> {
    let (codec, colour, pid, at) = if BREAK.contains(&n) {
        (
            ad_codec,
            "white",
            "0x200",
            10 + (n - BREAK.start) % AD * SEGMENT_S,
        )
    } else {
        ("mpeg2video", "black", "0x100", 7_000 + n * SEGMENT_S)
    };
    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
    };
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
            "color={colour}:size=160x120:rate=25:duration={SEGMENT_S}"
        ))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration={SEGMENT_S}"))
        .args(["-c:v", codec, "-g", "25", "-c:a", "mp2", "-ac", "2"])
        .args(["-mpegts_start_pid", pid])
        .args(["-output_ts_offset", &at.to_string(), "-f", "mpegts"])
        .args([
            "-encryption_key",
            &hex(&KEY),
            "-encryption_iv",
            &hex(&[0; 16]),
        ])
        .arg(format!("crypto:{}", path.display()))
        .status()
        .expect("spawn ffmpeg");
    assert!(status.success());
    std::fs::read(path).expect("read segment")
}

/// The live window `elapsed` after the start: a segment appears each time one
/// would have played.
///
/// The one named `direct` has a delta-update tag: the fetcher declines it, libav
/// ignores it.
fn playlist(elapsed: Duration, name: &str) -> String {
    // Only one segment ahead of the picture, the hard case: a new connection starts
    // three back, before the break, when the break has only just begun.
    let end = (1 + elapsed.as_secs() / SEGMENT_S).min(SEGMENTS);
    let first = end.saturating_sub(WINDOW);
    let splice = |n: u64| (BREAK.start..=BREAK.end).step_by(3).any(|at| at == n);
    let crossed = |n: u64| (0..n).filter(|n| splice(*n)).count();
    let mut out = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{SEGMENT_S}\n\
         #EXT-X-MEDIA-SEQUENCE:{first}\n#EXT-X-DISCONTINUITY-SEQUENCE:{}\n\
         #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x{:032x}\n",
        crossed(first),
        0
    );
    let kind = if name == "codec" { "c" } else { "" };
    if name == "direct" {
        out.push_str("#EXT-X-SKIP:SKIPPED-SEGMENTS=0\n");
    }
    for n in first..end {
        if splice(n) {
            out.push_str("#EXT-X-DISCONTINUITY\n");
        }
        let _ = write!(out, "#EXTINF:{SEGMENT_S}.0,\n{kind}{n}.ts\n");
    }
    out
}

fn serve(listener: TcpListener, segments: Arc<[Vec<Vec<u8>>; 2]>) {
    std::thread::spawn(move || {
        let start = Instant::now();
        while let Ok((mut socket, _)) = listener.accept() {
            let segments = Arc::clone(&segments);
            std::thread::spawn(move || {
                let mut request = [0_u8; 4096];
                let read = socket.read(&mut request).unwrap_or(0);
                let head = String::from_utf8_lossy(request.get(..read).unwrap_or_default());
                let path = head.split_whitespace().nth(1).unwrap_or("/");
                let name = path.trim_start_matches('/').trim_end_matches(".ts");
                let of_codec = name
                    .strip_prefix('c')
                    .filter(|n| n.parse::<usize>().is_ok());
                let number = of_codec.unwrap_or(name).parse::<usize>();
                let body = match (path, number) {
                    ("/fetched.m3u8" | "/direct.m3u8" | "/codec.m3u8", _) => {
                        let name = name.trim_end_matches(".m3u8");
                        playlist(start.elapsed(), name).into_bytes()
                    }
                    ("/key.bin", _) => KEY.to_vec(),
                    (_, Ok(n)) => segments
                        .get(usize::from(of_codec.is_some()))
                        .and_then(|all| all.get(n))
                        .cloned()
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(&body);
            });
        }
    });
}

/// Collects the log, which says when a source moved.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The three sources side by side, written to `playlist`.
fn config(port: u16, playlist: &Path) -> String {
    format!(
        r##"
schema_version = 1
[canvas]
width = 480
height = 120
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
id = "fetched"
kind = "hls"
url = "http://[::1]:{port}/fetched.m3u8"
[[sources]]
id = "direct"
kind = "hls"
url = "http://[::1]:{port}/direct.m3u8"
[[sources]]
id = "codec"
kind = "hls"
url = "http://[::1]:{port}/codec.m3u8"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "fetched"
[[cells]]
id = "cell_b"
area = "b"
[cells.source]
input_id = "direct"
[[cells]]
id = "cell_c"
area = "c"
[cells.source]
input_id = "codec"
[[outputs]]
kind = "hls"
path = "{}"
codec = "mpeg2video"
segment_ms = 1000
"##,
        playlist.display()
    )
}

#[tokio::test]
async fn the_picture_follows_an_hls_ad_break_there_and_back() {
    const TICKS: u64 = 2_000; // 80 s @ 25 fps.
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();

    let dir = tempfile::tempdir().expect("tempdir");
    let segments = ["mpeg2video", "libx264"].map(|codec| {
        (0..SEGMENTS)
            .map(|n| segment(&dir.path().join(format!("{codec}{n}.ts")), n, codec))
            .collect()
    });
    let listener = TcpListener::bind("[::1]:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    serve(listener, Arc::new(segments));

    let playlist = dir.path().join("out/index.m3u8");
    let config = config(port, &playlist);
    let config = MultiviewConfig::load_from_toml(&config).expect("config");
    let mut pipeline = Pipeline::build(&config).expect("pipeline");
    pipeline.enable_program_audio();
    let report = pipeline.run_for(TICKS).await.expect("run");
    assert_eq!(report.frames, TICKS);

    let log = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    for (source, x) in [("fetched", 40), ("direct", 200), ("codec", 360)] {
        let lines = |what: &str| -> Vec<&str> {
            let of_source = format!("source={source} ");
            log.lines()
                .filter(|line| line.contains(what) && line.contains(&of_source))
                .collect()
        };
        assert_eq!(
            lines("hls fetch: not used").is_empty(),
            source != "direct",
            "{source} is read the way this test means it to be"
        );
        let shown = break_shown(&dir.path().join("out/program.ts"), x);
        let moves = lines("the picture moved");
        let summary = format!("{source}: (break shown, frames): {shown:?}; moves: {moves:#?}");
        assert!(
            matches!(shown.as_slice(), [(false, _), (true, 400..), (false, _)]),
            "into the break once and back once; {summary}"
        );
        let followed = moves.iter().filter(|line| line.contains("following it"));
        let followed = followed.count();
        if source == "codec" {
            assert!(
                followed == 0 && (2..=4).contains(&moves.len()),
                "one or two reconnects at each end; {summary}"
            );
        } else {
            assert!(
                (moves.len(), followed) == (2, 2),
                "followed once at each end, without a reconnect; {summary}"
            );
        }
        check_sound(source, &lines("multiview_audio::store"));
        assert_eq!(
            lines("live audio: opening").len(),
            1,
            "{source}: its audio stays connected while the picture reconnects"
        );
    }
}

/// Most of the sound of `source` went on air, by its placement log `lines`.
///
/// The sound of a break from before its picture has reconnected is late. The
/// picture of the fetched source can take two reconnects.
fn check_sound(source: &str, lines: &[&str]) {
    // Seconds of one field over the log's 5 s windows.
    let sound = |field: &str| -> u64 {
        lines
            .iter()
            .filter_map(|line| {
                line.split(field)
                    .nth(1)?
                    .split(' ')
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .sum::<u64>()
            / 48_000
    };
    let (placed, late) = (sound(" placed="), sound(" late="));
    let (least, most) = if source == "direct" {
        (58, 10)
    } else {
        (50, 10)
    };
    assert!(
        placed >= least && late <= most,
        "{source}: sound placed {placed} s, late {late} s; {lines:#?}"
    );
}

/// Whether the break's bright picture shows in the tile whose middle starts at
/// `x`, as runs of frames.
fn break_shown(program: &Path, x: u32) -> Vec<(bool, usize)> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(program)
        .arg("-vf")
        .arg(format!(
            "crop=80:40:{x}:20,signalstats,metadata=print:file=-"
        ))
        .args(["-an", "-f", "null", "-"])
        .output()
        .expect("spawn ffmpeg signalstats");
    assert!(
        out.status.success(),
        "ffmpeg could not measure the picture (it needs signalstats and metadata): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut shown: Vec<(bool, usize)> = Vec::new();
    for luma in String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| line.split("signalstats.YAVG=").nth(1))
        .filter_map(|luma| luma.trim().parse::<f64>().ok())
    {
        let bright = luma > 120.0;
        match shown.last_mut() {
            Some((last, frames)) if *last == bright => *frames += 1,
            _ => shown.push((bright, 1)),
        }
    }
    shown
}
