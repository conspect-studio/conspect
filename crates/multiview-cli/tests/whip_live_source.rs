//! Item 7: WHIP (`webrtc`) sources added live. A live-added webrtc source's
//! decode loop must wait on the shared publisher registry like a boot one
//! (today the live plan has no registry and the loop exits at once, so a
//! publisher's ring is never read).
#![cfg(feature = "webrtc-native")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::Ordering;
use std::time::Duration;

use multiview_cli::live_sources::SourceSpawn;
use multiview_cli::pipeline::Pipeline;
use multiview_config::MultiviewConfig;

const CONFIG: &str = r##"
schema_version = 1
[canvas]
width = 320
height = 240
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
id = "bars"
kind = "bars"
[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "bars"
[[outputs]]
kind = "hls"
path = "unused/index.m3u8"
codec = "mpeg2video"
segment_ms = 1000
"##;

#[test]
fn a_live_added_webrtc_source_waits_for_its_publisher() {
    let config = MultiviewConfig::load_from_toml(CONFIG).expect("config");
    let pipeline = Pipeline::build(&config).expect("pipeline");
    let spawner = pipeline.live_ingest_spawner();
    let registry = pipeline.stop_registry();
    let source: multiview_config::Source = serde_json::from_value(
        serde_json::json!({ "id": "whip", "kind": "webrtc", "audio": false }),
    )
    .unwrap();
    let produced = spawner
        .spawn(
            SourceSpawn {
                source,
                store: multiview_cli::source_rails::empty_store("whip"),
            },
            &registry,
        )
        .expect("webrtc producer spawned");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !produced.handle.is_finished(),
        "the live-added webrtc loop waits for a publisher instead of exiting"
    );
    produced.stop.store(true, Ordering::Release);
    produced.handle.join().unwrap();
}
