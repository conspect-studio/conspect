//! Issue #691: a boot-started audio rail must be adopted by the demand
//! manager once the program bus exists, never started a second time.
//!
//! The duplicate left the boot rail feeding a store nothing reads (its cursor
//! parked), so it wedged, tripped the held-stall watchdog and reopened the
//! origin forever. Rail starts are counted by a synchronized, portable seam
//! (`audio_rail_starts`), recorded on the starting thread before the decode
//! thread spawns; the run's shutdown joins the demand worker and drains its
//! in-flight starts, so every start is visible once `run_for` returns.
#![cfg(feature = "ffmpeg")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::TcpListener;

use multiview_cli::audio::audio_rail_starts;
use multiview_cli::pipeline::Pipeline;
use multiview_config::MultiviewConfig;

/// Run a pipeline bound to one audio source `id` for a bounded run.
async fn run_bound(id: &str, source: &str, dir: &std::path::Path) {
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
id = "{id}"
{source}
[[cells]]
id = "cell"
area = "a"
[cells.source]
input_id = "{id}"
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
    pipeline.run_for(75).await.expect("bounded run");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_boot_audio_rail_is_not_started_twice() {
    // An origin that closes every connection: the audio rail stays in its
    // supervised reopen loop for the whole run.
    let listener = TcpListener::bind("[::1]:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || for _stream in listener.incoming() {});

    let dir = tempfile::tempdir().unwrap();
    let id = "boot-audio-691";
    run_bound(
        id,
        &format!("kind = \"hls\"\nurl = \"http://[::1]:{port}/a.m3u8\""),
        dir.path(),
    )
    .await;
    assert_eq!(
        audio_rail_starts(id),
        1,
        "one audio source bound at startup starts exactly one audio rail"
    );
}
