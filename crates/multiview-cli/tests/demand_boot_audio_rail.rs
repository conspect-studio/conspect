//! Issue #691: a boot-started audio rail must be adopted by the demand
//! manager once the program bus exists, never started a second time.
//!
//! The duplicate left the boot rail feeding a store nothing reads (its cursor
//! parked), so it wedged, tripped the held-stall watchdog and reopened the
//! origin forever. Its own file: thread counts need their own process.
#![cfg(feature = "ffmpeg")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use multiview_cli::pipeline::Pipeline;
use multiview_config::MultiviewConfig;

/// Per-source audio producers and the audio encode worker (Linux truncates
/// `multiview-audio-<id>` to 15 bytes).
fn audio_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|task| std::fs::read_to_string(task.path().join("comm")).ok())
        .filter(|name| name.trim() == "multiview-audio")
        .count()
}

/// The most audio threads alive at once over a run bound to `source`.
async fn peak_audio_threads(source: &str, dir: &std::path::Path) -> usize {
    let doc = format!(
        r##"schema_version = 1
[canvas]
width = 320
height = 180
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
id = "s"
{source}
[[cells]]
id = "cell"
area = "a"
[cells.source]
input_id = "s"
[[outputs]]
kind = "hls"
path = "{}"
codec = "mpeg2video"
segment_ms = 1000
"##,
        dir.join("p.m3u8").display()
    );
    let config = MultiviewConfig::load_from_toml(&doc).expect("fixture parses");
    let mut pipeline = Pipeline::build(&config).expect("builds");
    pipeline.enable_program_audio();
    let done = Arc::new(AtomicBool::new(false));
    let sampler = std::thread::spawn({
        let done = Arc::clone(&done);
        move || {
            let mut peak = 0;
            while !done.load(Ordering::Acquire) {
                peak = peak.max(audio_threads());
                std::thread::sleep(Duration::from_millis(10));
            }
            peak
        }
    });
    pipeline.run_for(75).await.expect("bounded run");
    done.store(true, Ordering::Release);
    sampler.join().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_boot_audio_rail_is_not_started_twice() {
    // An origin that closes every connection: the audio rail stays in its
    // supervised reopen loop for the whole run.
    let listener = TcpListener::bind("[::1]:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || for _stream in listener.incoming() {});

    let dir = tempfile::tempdir().unwrap();
    // `bars` has no audio producer thread: this is the run's own baseline.
    let baseline = peak_audio_threads("kind = \"bars\"", dir.path()).await;
    let with_rail = peak_audio_threads(
        &format!("kind = \"hls\"\nurl = \"http://[::1]:{port}/a.m3u8\""),
        dir.path(),
    )
    .await;
    assert_eq!(
        with_rail,
        baseline + 1,
        "one audio source runs exactly one audio rail (baseline {baseline})"
    );
}
