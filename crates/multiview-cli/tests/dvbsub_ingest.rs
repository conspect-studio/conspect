//! End-to-end proof of **native in-pipeline DVB-sub (bitmap) caption ingest +
//! per-tile burn-in** (#36 Phase 2), features `ffmpeg` + `overlay`.
//!
//! It synthesizes a self-contained DVB-sub MPEG-TS (an in-tree `mpeg2video`
//! program + a `dvbsub` cue active from 1 s; the CLI cannot transcode text →
//! bitmap subtitle, so the fixture is built directly through libav by
//! `multiview_ffmpeg::test_fixtures`), wires it as a single-cell `file` source
//! with `captions = {mode="auto"}` + an HLS output, builds the [`Pipeline`],
//! drives a bounded run, and then **decodes frames from the produced
//! `program.ts`** and asserts the caption band is **bright (non-background)
//! inside the cue window** and **background before it** — i.e. the DVB-sub
//! bitmap is really burned into the tile, not merely surfaced as metadata.
//!
//! LGPL-clean: `mpeg2video` + in-tree `dvbsub`, never x264/x265.
#![cfg(all(feature = "ffmpeg", feature = "overlay"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::Path;
use std::process::Command;

use multiview_cli::pipeline::Pipeline;
use multiview_config::MultiviewConfig;

/// Only one pipeline at a time, so that they do not slow each other down.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A single-cell config over the DVB-sub fixture with `captions = auto` and an
/// HLS output (so `program.ts` is written). The canvas is half the size of the
/// fixture, which is quicker to encode.
fn config_text(id: &str, clip: &Path, playlist: &Path, captions: &str) -> String {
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
id = "{id}"
kind = "file"
path = "{clip}"
[sources.captions]
{captions}

[[cells]]
id = "cell_a"
area = "a"
[cells.source]
input_id = "{id}"

[[outputs]]
kind = "hls"
path = "{playlist}"
codec = "mpeg2video"
segment_ms = 1000
"##,
        clip = clip.display(),
        playlist = playlist.display(),
    )
}

#[tokio::test]
async fn dvbsub_cue_burns_into_the_tile_during_its_window() {
    // The caption starts after 1 s; the rest is for a slow machine.
    const TICKS: u64 = 250;

    let _turn = ONE_AT_A_TIME.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let clip = dir.path().join("dvbsub.ts");
    multiview_ffmpeg::test_fixtures::generate_dvbsub_ts(&clip).expect("generate dvbsub fixture");

    let out_dir = dir.path().join("out");
    let playlist = out_dir.join("index.m3u8");
    let toml = config_text("in_a", &clip, &playlist, "mode = \"auto\"");

    let config = MultiviewConfig::load_from_toml(&toml).expect("parse config");
    config.validate().expect("config validates");

    let mut pipeline = Pipeline::build(&config).expect("build real pipeline");
    assert_eq!(pipeline.source_count(), 1, "single source");

    let report = pipeline.run_for(TICKS).await.expect("bounded real run");
    assert_eq!(report.frames, TICKS, "N ticks → N frames (invariant #1)");
    assert!(!report.faltered, "output must never falter (invariant #1)");
    assert_eq!(
        multiview_cli::caption_status::reason("in_a"),
        None,
        "captions that decode are not reported as unavailable"
    );

    let program = out_dir.join("program.ts");
    assert!(program.exists(), "no program.ts written");

    assert_caption_follows_its_picture(&program);
}

/// #1025: captions the source is set to show but cannot decode are reported, and
/// the picture carries on. A teletext page over a DVB subtitle track fails the
/// same way on every `FFmpeg` build, so this needs no missing decoder.
#[tokio::test]
async fn captions_that_cannot_be_shown_are_reported_and_do_not_stop_the_picture() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let clip = dir.path().join("dvbsub.ts");
    multiview_ffmpeg::test_fixtures::generate_dvbsub_ts(&clip).expect("generate dvbsub fixture");
    let playlist = dir.path().join("out/index.m3u8");

    for (id, captions, expected) in [
        (
            "wrong_page",
            "mode = \"teletext_page\"\npage = 801",
            "the subtitle track is dvbsub, which this caption setting cannot show",
        ),
        (
            "wrong_field",
            "mode = \"embedded_cc\"\nfield = \"service:1\"",
            "the chosen caption field cannot be decoded; CEA-608 fields cc1 to cc4 can",
        ),
    ] {
        let toml = config_text(id, &clip, &playlist, captions);
        let config = MultiviewConfig::load_from_toml(&toml).expect("parse config");
        let mut pipeline = Pipeline::build(&config).expect("build real pipeline");
        let report = pipeline.run_for(10).await.expect("bounded real run");
        assert_eq!(report.frames, 10);
        assert_eq!(
            multiview_cli::caption_status::reason(id).as_deref(),
            Some(expected)
        );
    }
}

/// The part of the picture the caption is drawn in, as an `FFmpeg` crop filter.
const CAPTION_BAND: &str = "crop=180:40:70:165";

/// The average luma of the `crop` of every frame of `path`.
fn band_yavgs(path: &Path, crop: &str) -> Vec<f64> {
    let out = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "info", "-i"])
        .arg(path)
        .args(["-vf", &format!("{crop},signalstats,metadata=print")])
        .args(["-an", "-f", "null", "-"])
        .output()
        .expect("spawn ffmpeg signalstats");
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| l.split("YAVG=").nth(1)?.trim().parse().ok())
        .collect()
}

/// The caption is on the pictures it belongs to and not on those before it.
fn assert_caption_follows_its_picture(program: &Path) {
    // The output clock does not wait for a source, so which picture is on screen at
    // a given output frame depends on the load (#1101). Each picture tells its second.
    let seconds = band_yavgs(program, "crop=120:16:160:8");
    let captions = band_yavgs(program, CAPTION_BAND);
    assert_eq!(seconds.len(), captions.len());
    let shows = |second: i64| {
        let luma = f64::from(multiview_ffmpeg::test_fixtures::second_luma(second));
        let shown: Vec<f64> = seconds
            .iter()
            .zip(&captions)
            .filter(|(marker, _)| (*marker - luma).abs() < 12.0)
            .map(|(_, caption)| *caption)
            .collect();
        assert!(
            !shown.is_empty(),
            "second {second} not shown; the last picture has {:?}",
            seconds.last()
        );
        shown
    };
    // The caption starts just after second 1.
    let (before, inside) = (shows(0), shows(2));
    assert!(before.iter().all(|y| *y < 60.0), "too early: {before:?}");
    // At least 80 brighter than any picture before the caption.
    assert!(inside.iter().all(|y| *y > 140.0), "missing: {inside:?}");
}

/// Copy `clip` with every timestamp moved `seconds` later, as in a recording
/// that starts part-way through a broadcast.
fn shift_timestamps(clip: &Path, shifted: &Path, seconds: u32) {
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(clip)
        .args(["-map", "0", "-c", "copy", "-output_ts_offset"])
        .arg(seconds.to_string())
        .args(["-f", "mpegts"])
        .arg(shifted)
        .status()
        .expect("spawn ffmpeg remux");
    assert!(status.success());
}

/// Broadcast timestamps count from an arbitrary point, not from the start of the
/// recording. The caption must still appear with its picture.
#[tokio::test]
async fn dvbsub_cue_appears_when_the_recording_does_not_start_at_zero() {
    let _turn = ONE_AT_A_TIME.lock().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let clip = dir.path().join("dvbsub.ts");
    multiview_ffmpeg::test_fixtures::generate_dvbsub_ts(&clip).expect("generate dvbsub fixture");
    let shifted = dir.path().join("shifted.ts");
    shift_timestamps(&clip, &shifted, 5_000);

    let out_dir = dir.path().join("out");
    let playlist = out_dir.join("index.m3u8");
    let config = MultiviewConfig::load_from_toml(&config_text(
        "in_a",
        &shifted,
        &playlist,
        "mode = \"auto\"",
    ))
    .expect("parse config");
    let mut pipeline = Pipeline::build(&config).expect("build real pipeline");
    // Twice what it takes to reach the caption, for a slow machine.
    let report = pipeline.run_for(250).await.expect("bounded real run");
    assert_eq!(report.frames, 250);

    let program = out_dir.join("program.ts");
    assert_caption_follows_its_picture(&program);
}
