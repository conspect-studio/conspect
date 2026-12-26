//! Item 6: `moq` sources are live. A source added at run time (with no
//! `moq` source at boot) is known to the ingest hub at once, so a phone can
//! publish before it is routed; its pictures reach the tile; stopping its
//! rail (unrouting) never ends the session and starting it again picks the
//! same session back up; removing it from the config ends the session with
//! `source_removed`.
#![cfg(feature = "moq-output")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stderr,
    clippy::cast_possible_truncation,
    clippy::as_conversions
)]

use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use multiview_cli::live_sources::SourceSpawn;
use multiview_cli::pipeline::Pipeline;
use multiview_config::MultiviewConfig;
use multiview_moq::ingest::{
    EndReason, Grants, IngestClaim, IngestHub, IngestUnit, LeaseRequest, Tracks, UnitKind,
    VideoTrack,
};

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

#[allow(dead_code)]
fn tool(name: &str) -> bool {
    Command::new(name)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ffmpeg_ok(args: &[&str]) -> bool {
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
#[allow(dead_code)]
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

fn white_h264(dir: &Path) -> Option<Vec<Vec<u8>>> {
    let h264 = dir.join("v.h264");
    let ok = ffmpeg_ok(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=white:s=320x240:r=25",
        "-frames:v",
        "200",
        "-pix_fmt",
        "yuv420p",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-x264-params",
        "aud=1:keyint=10:bframes=0:repeat-headers=1",
        "-f",
        "h264",
        h264.to_str().unwrap(),
    ]);
    ok.then(|| access_units(&std::fs::read(h264).unwrap()))
}

fn connect(hub: &IngestHub) -> IngestClaim {
    let lease = hub
        .issue(
            "phone",
            LeaseRequest {
                identity: "phone-installation".into(),
                grants: Grants {
                    camera: true,
                    mic: false,
                },
                expires_at: SystemTime::now() + Duration::from_secs(600),
                grant_id: None,
            },
        )
        .expect("a live-added moq source takes a lease before it is routed");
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
                coded: Some((320, 240)),
                quarter_turns: 0,
                flip: false,
            }),
            audio: None,
        },
    );
    claim
}

/// Feed `aus` in real time until a picture lands in `store` (or 8 s).
fn feed_until_picture(
    claim: &IngestClaim,
    aus: &[Vec<u8>],
    next: &mut usize,
    store: &multiview_framestore::TileStore<multiview_compositor::pipeline::Nv12Image>,
) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        let au = &aus[*next % aus.len()];
        let _ = claim.ring().try_push(IngestUnit {
            kind: UnitKind::Video,
            keyframe: multiview_moq::ingest::au_is_idr(au, true),
            data: bytes::Bytes::from(au.clone()),
            pts_us: *next as u64 * 40_000,
            discontinuity: *next == 0,
        });
        *next += 1;
        if store.slot().load().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    false
}

#[test]
fn a_moq_source_added_live_is_published_routed_unrouted_and_removed() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let config = MultiviewConfig::load_from_toml(CONFIG).expect("config");
    config.validate().expect("config validates");
    let pipeline = Pipeline::build(&config).expect("pipeline");
    let hub = pipeline.moq_ingest();
    assert!(!hub.has_sources(), "no moq source at boot");
    let spawner = pipeline.live_ingest_spawner();
    let registry = pipeline.stop_registry();
    let source: multiview_config::Source =
        serde_json::from_value(serde_json::json!({ "id": "phone", "kind": "moq", "audio": false }))
            .unwrap();
    let store = multiview_cli::source_rails::empty_store("phone");

    // Added live: the hub knows it at once (publish before routing).
    let first = spawner
        .spawn(
            SourceSpawn {
                source: source.clone(),
                store: std::sync::Arc::clone(&store),
            },
            &registry,
        )
        .expect("moq producer spawned");
    assert!(
        hub.policy("phone").is_some(),
        "the hub learnt the live source"
    );
    let claim = connect(&hub);

    let Some(aus) = white_h264(dir.path()) else {
        eprintln!("ffmpeg CLI with libx264 unavailable; skipping the picture leg");
        return;
    };
    let mut next = 0;
    assert!(
        feed_until_picture(&claim, &aus, &mut next, &store),
        "pictures of the live-added source reach its tile"
    );

    // Unrouted: the rail stops. The session is not ended.
    first.stop.store(true, Ordering::Release);
    first.handle.join().unwrap();
    assert_eq!(
        claim.fence().reason(),
        None,
        "unrouting never ends the session"
    );
    store.clear();

    // Routed again: the same session shows again, without a redial.
    let second = spawner
        .spawn(
            SourceSpawn {
                source: source.clone(),
                store: std::sync::Arc::clone(&store),
            },
            &registry,
        )
        .expect("moq producer respawned");
    assert!(
        feed_until_picture(&claim, &aus, &mut next, &store),
        "routing again picks the live session back up"
    );

    // Removed from the config: the session ends with its own reason.
    second.stop.store(true, Ordering::Release);
    second.handle.join().unwrap();
    spawner.source_removed("phone");
    assert_eq!(claim.fence().reason(), Some(EndReason::SourceRemoved));
    assert!(hub.policy("phone").is_none());
}
